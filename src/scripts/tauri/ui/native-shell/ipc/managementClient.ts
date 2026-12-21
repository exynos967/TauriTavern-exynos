import { extractErrorText } from '../../../../util/command-error-utils.js';
import type {
    CharacterSummary, ManagementClientMethodNames, NativeManagementClient,
    NativeShellInvokeFn, NativeShellInvokeOptions, PreviewManagementCodecs,
    PreviewManagementState, QuickReplySetItem, RegexScriptScope, SecretSlotSummary,
    TavernChatContextRef,
} from '../clientTypes.ts';
import type { NativeSyncStatus } from '../types.ts';
import {
    asBool, asNum, asStr, asStrArr, decodeJsonPayload, isRecord, mapCharacter,
    mapLlmConnection, mapSyncStatus, rec, recArr, stripPng,
} from './mappers.ts';
import {
    buildV2CharacterCardJson, cloneJson, inferCharacterExtension, llmConfigToSummary,
    mapLanSyncDevices, mapLlmConnectionConfig, mapQuickReplyEntry, mapQuickReplySet,
    mapRegexScriptItem, mapSyncJobReport, mapTtSyncServers, normalizeSyncMode,
    secretKeyForChatCompletionSource, serializeQuickReplyEntry, serializeQuickReplySet,
    toRustLlmConnectionPayload, toRustRegexScope, toRustRegexScript, toUint8Array,
} from './managementMappers.ts';

export type {
    ManagementClientMethodNames, NativeManagementClient, NativeShellInvokeFn,
    NativeShellInvokeOptions, PreviewManagementCodecs, PreviewManagementState,
};
export {
    buildV2CharacterCardJson, llmConfigToSummary, mapLlmConnectionConfig, mapQuickReplyEntry,
    mapQuickReplySet, mapRegexScriptItem, secretKeyForChatCompletionSource,
    serializeQuickReplyEntry, serializeQuickReplySet, toRustLlmConnectionPayload,
};

const DEFAULT_FALLBACK_DATASETS = ['settings.core', 'character.cards', 'chat.character.history'];
const DEFAULT_UPLOAD_CHUNK_BYTES = 256 * 1024;
const formatErr = (reason: unknown): string => extractErrorText(reason) || 'Unknown error';

export function createTauriManagementClient(deps: {
    call: NativeShellInvokeFn;
    handle: (cmd: string, action: string, fields?: Record<string, unknown>) => Promise<unknown>;
    locale: () => string;
}): NativeManagementClient {
    const { call, handle, locale } = deps;
    const resolveSyncOptions = async (datasetIds?: string[]): Promise<Record<string, unknown>> => {
        let policyVersion = 1;
        let ids = (datasetIds ?? []).map((id) => id.trim()).filter(Boolean);
        if (ids.length === 0) {
            try {
                const catalog = rec(await handle('sync_handle', 'get_dataset_catalog'));
                policyVersion = asNum(catalog['policy_version'], 1);
                ids = asStrArr(catalog['default_dataset_ids']);
            } catch { /* fallback */ }
        }
        return { selection: { policy_version: policyVersion, dataset_ids: ids.length > 0 ? ids : DEFAULT_FALLBACK_DATASETS.slice() }, overwrite_policy: 'exact', require_bundle_zstd: false };
    };

    return {
        async createCharacter(input) {
            const raw = await call('create_character', { dto: { card_json: buildV2CharacterCardJson(input), file_name: input.fileName?.trim() || null, primary_lorebook: input.primaryLorebook?.trim() || null } });
            return mapCharacter(raw);
        },
        async importCharacterBytes({ fileName, bytes }) {
            const begin = rec(await call('stage_file_begin', { dto: { kind: 'character-card', preferred_extension: inferCharacterExtension(fileName, bytes), size: bytes.byteLength } }));
            const stagedPath = asStr(begin['file_path']).trim();
            if (!stagedPath) throw new Error('stage_file_begin did not return a staged file_path');
            const rawChunkSize = asNum(begin['chunk_size'], DEFAULT_UPLOAD_CHUNK_BYTES);
            const chunkSize = rawChunkSize > 0 ? Math.floor(rawChunkSize) : DEFAULT_UPLOAD_CHUNK_BYTES;
            try {
                for (let offset = 0; offset < bytes.byteLength; offset += chunkSize) {
                    await call('stage_file_chunk', bytes.slice(offset, Math.min(offset + chunkSize, bytes.byteLength)), {
                        headers: { 'file-path': encodeURIComponent(stagedPath), offset: String(offset) },
                    });
                }
                await call('stage_file_finish', { filePath: stagedPath, expectedSize: bytes.byteLength });
                const imported = rec(await call('import_character', { dto: { file_path: stagedPath, preserve_file_name: null } }));
                return mapCharacter(isRecord(imported['character']) ? imported['character'] : imported);
            } catch (err) {
                await call('stage_file_discard', { filePath: stagedPath }).catch(() => {});
                throw err;
            }
        },
        async pickAndImportCharacters() {
            const files = recArr(await call('pick_import_files', { kind: 'character-card', multiple: true }));
            const imported: CharacterSummary[] = [];
            for (let i = 0; i < files.length; i += 1) {
                const file = files[i]; const filePath = file ? asStr(file['path']).trim() : '';
                if (!filePath) continue;
                try {
                    const res = rec(await call('import_character', { dto: { file_path: filePath, preserve_file_name: null } }));
                    imported.push(mapCharacter(isRecord(res['character']) ? res['character'] : res));
                } catch (err) {
                    for (let j = i; j < files.length; j += 1) {
                        const remPath = files[j] ? asStr(files[j]?.['path']).trim() : '';
                        if (remPath) await call('stage_file_discard', { filePath: remPath }).catch(() => {});
                    }
                    throw err;
                }
            }
            return imported;
        },
        exportCharacter: async ({ name, format }) => toUint8Array(await call('export_character_content', { dto: { name: stripPng(name), format } })),
        deleteCharacter: async (name, options) => { await call('delete_character', { dto: { name: stripPng(name), delete_chats: Boolean(options?.deleteChats) } }); },
        listLlmConnections: async () => recArr(rec(await handle('llm_connection_handle', 'list'))['connections']).map(mapLlmConnection),
        loadLlmConnection: async (connectionId) => mapLlmConnectionConfig(rec(await handle('llm_connection_handle', 'load', { dto: { connectionId } }))['connection']),
        saveLlmConnection: async (connection, options) => {
            await handle('llm_connection_handle', 'save', {
                dto: {
                    connection: toRustLlmConnectionPayload(connection),
                    ...(options?.createOnly ? { createOnly: true } : {}),
                    ...(options?.secret ? { secret: options.secret } : {}),
                },
            });
            return llmConfigToSummary(connection);
        },
        deleteLlmConnection: async (connectionId) => { await handle('llm_connection_handle', 'delete', { dto: { connectionId } }); },
        async readSecretState() {
            const raw = rec(await handle('secret_handle', 'read_state'));
            const out: Record<string, SecretSlotSummary[]> = {};
            for (const [key, value] of Object.entries(raw)) {
                if (Array.isArray(value)) out[key] = recArr(value).map((i) => ({ id: asStr(i['id']), value: asStr(i['value']), label: asStr(i['label']), active: asBool(i['active'], false) }));
            }
            return out;
        },
        async writeSecret({ key, value, label }) {
            const raw = await handle('secret_handle', 'write', { dto: { key, value, ...(label !== undefined ? { label } : {}) } });
            return { id: typeof raw === 'string' ? raw : asStr(rec(raw)['id']), key, ...(label !== undefined ? { label } : {}) };
        },
        async listRegexScripts(context: TavernChatContextRef, scope = 'all') {
            const raw = await handle('tavern_helper_handle', 'get_tavern_regexes', { context, ...(scope !== 'all' ? { query: { scope: toRustRegexScope(scope) } } : {}) });
            return recArr(raw).map((item) => mapRegexScriptItem(item, scope === 'all' ? undefined : scope));
        },
        async replaceRegexScripts(context, scope, regexes) {
            const raw = await handle('tavern_helper_handle', 'replace_tavern_regexes', { context, scope: toRustRegexScope(scope), regexes: regexes.map(toRustRegexScript) });
            return recArr(raw).map((item) => mapRegexScriptItem(item, scope));
        },
        async formatWithRegex(context, input) {
            const res = rec(await handle('tavern_helper_handle', 'format_as_tavern_regexed_string', {
                context, request: { text: input.text, placement: input.placement, isMarkdown: Boolean(input.isMarkdown), isPrompt: Boolean(input.isPrompt), ...(input.depth !== undefined ? { depth: input.depth } : {}) },
            }));
            return asStr(res['text'], input.text);
        },
        async listQuickReplySets() {
            const root = decodeJsonPayload(await call('get_sillytavern_settings'));
            return (Array.isArray(root['quickReplyPresets']) ? root['quickReplyPresets'] : []).map(mapQuickReplySet).filter((i): i is QuickReplySetItem => i !== null);
        },
        saveQuickReplySet: async (set) => { await call('save_quick_reply_set', { json: serializeQuickReplySet(set) }); },
        deleteQuickReplySet: async (name) => { await call('delete_quick_reply_set', { name }); },
        async getSyncStatus() {
            const [lanRes, devRes, ttRes] = await Promise.allSettled([
                handle('sync_handle', 'lan_get_status'), handle('sync_handle', 'lan_list_devices'), handle('sync_handle', 'tt_list_servers'),
            ]);
            const errs = [
                lanRes.status === 'rejected' ? `lan_get_status: ${formatErr(lanRes.reason)}` : '',
                devRes.status === 'rejected' ? `lan_list_devices: ${formatErr(devRes.reason)}` : '',
                ttRes.status === 'rejected' ? `tt_list_servers: ${formatErr(ttRes.reason)}` : '',
            ].filter(Boolean);
            const devVal = devRes.status === 'fulfilled' ? devRes.value : [];
            const ttVal = ttRes.status === 'fulfilled' ? ttRes.value : [];
            return {
                ...mapSyncStatus(lanRes.status === 'fulfilled' ? lanRes.value : {}, devVal, ttVal, errs.length > 0 ? errs.join('; ') : null),
                ttSyncServers: mapTtSyncServers(ttVal), lanDevices: mapLanSyncDevices(devVal),
            };
        },
        pairTtSyncServer: async (pairUri, loc) => { const r = rec(await handle('sync_pairing_handle', 'tt_pair', { pairUri, locale: loc ?? locale() })); return asStr(r['server_device_id'] ?? r['serverDeviceId'], asStr(r['server_device_name'])); },
        removeTtSyncServer: async (serverDeviceId) => { await handle('sync_handle', 'tt_remove_server', { serverDeviceId }); },
        runTtSync: async ({ direction, serverDeviceId, mode, datasetIds }) => mapSyncJobReport(await handle('sync_handle', direction === 'push' ? 'tt_push' : 'tt_pull', { serverDeviceId, mode: normalizeSyncMode(mode), options: await resolveSyncOptions(datasetIds) })),
        setLanSyncServerRunning: async (running) => { await handle('sync_handle', running ? 'lan_start_server' : 'lan_stop_server'); },
        pairLanSync: async (pairUri, loc) => { const r = rec(await handle('sync_pairing_handle', 'lan_request_pairing', { pairUri, locale: loc ?? locale() })); return asStr(r['device_id'] ?? r['deviceId'], asStr(r['device_name'])); },
        runLanSync: async ({ direction, deviceId, datasetIds }) => mapSyncJobReport(await handle('sync_handle', direction === 'push' ? 'lan_push_to_device' : 'lan_sync_from_device', { deviceId, options: await resolveSyncOptions(datasetIds) })),
        removeLanDevice: async (deviceId) => { await handle('sync_handle', 'lan_remove_device', { deviceId }); },
        async getWindowSnapshot() {
            const raw = await call('get_window_snapshot').catch(() => null);
            if (!isRecord(raw)) return null;
            const insets = rec(raw['insets']); const rawScale = asNum(raw['scale'], 1); const scale = rawScale > 0 ? rawScale : 1;
            const px = (v: unknown) => Math.round((asNum(v, 0) / scale) * 100) / 100;
            return { top: px(insets['top']), right: px(insets['right']), bottom: px(insets['bottom']), left: px(insets['left']), scale, width: asNum(raw['width'], 0), height: asNum(raw['height'], 0), revision: asNum(raw['revision'], 0) };
        },
    };
}

export function createPreviewManagementClient(st: PreviewManagementState, codecs: PreviewManagementCodecs): NativeManagementClient {
    const syncProjection = (): NativeSyncStatus => ({
        ...cloneJson(st.syncStatus),
        pairedDevices: st.lanDevices.length,
        ttSyncConfigured: st.ttSyncServers.length > 0,
        ttSyncServers: cloneJson(st.ttSyncServers),
        lanDevices: cloneJson(st.lanDevices),
    });

    const writeSecretEntry = (key: string, value: string, label: string): { id: string; key: string; label: string } => {
        const id = `sec_preview_${Date.now()}_${st.seq++}`;
        const masked = value.length <= 10 ? '**********' : `*******${value.slice(-3)}`;
        const list = st.secrets[key] ?? [];
        for (const item of list) item.active = false;
        list.push({ id, value: masked, label, active: true });
        st.secrets[key] = list;
        return { id, key, label };
    };

    return {
        createCharacter: (input) => {
            const name = input.name.trim();
            if (!name) return Promise.reject(new Error('Character name is required'));
            const cardJson = buildV2CharacterCardJson(input);
            const summary: CharacterSummary = {
                avatar: codecs.slugifyAvatar(input.fileName?.trim() || name, st.characters), name,
                description: input.description ?? '', firstMes: input.firstMes ?? '',
                tags: input.tags ? input.tags.filter((t) => t.trim()) : [],
                worldBook: input.primaryLorebook?.trim() || null, chatCount: 0, dateAdded: Date.now(),
            };
            st.characters.push(summary); st.characterCards.set(summary.avatar, cardJson);
            return Promise.resolve(cloneJson(summary));
        },
        importCharacterBytes: ({ fileName, bytes }) => {
            const { summary, cardJson } = codecs.parseCharacterBytes(fileName, bytes, st.characters);
            st.characters.push(summary); st.characterCards.set(summary.avatar, cardJson);
            return Promise.resolve(cloneJson(summary));
        },
        pickAndImportCharacters: () => Promise.resolve([]),
        exportCharacter: ({ name, format }) => {
            const stem = stripPng(name);
            const hit = st.characters.find((c) => stripPng(c.avatar) === stem || c.name === name);
            if (!hit) return Promise.reject(new Error(`Character not found: ${name}`));
            const cardJson = st.characterCards.get(hit.avatar) ?? buildV2CharacterCardJson({ name: hit.name, description: hit.description, firstMes: hit.firstMes, tags: hit.tags });
            return Promise.resolve(format === 'png' ? codecs.encodePngWithCard(cardJson) : new TextEncoder().encode(cardJson));
        },
        deleteCharacter: (name, options) => {
            const stem = stripPng(name);
            const idx = st.characters.findIndex((c) => stripPng(c.avatar) === stem || c.name === name);
            if (idx < 0) return Promise.reject(new Error(`Character not found: ${name}`));
            const [removed] = st.characters.splice(idx, 1);
            if (removed) {
                st.characterCards.delete(removed.avatar);
                if (options?.deleteChats) for (const [k, b] of Array.from(st.chats.entries())) if (b.summary.characterAvatar === removed.avatar) st.chats.delete(k);
            }
            return Promise.resolve();
        },
        listLlmConnections: () => Promise.resolve(cloneJson(st.llmConnections)),
        loadLlmConnection: (id) => { const found = st.llmConnectionConfigs.get(id); return Promise.resolve(found ? cloneJson(found) : null); },
        saveLlmConnection: (conn, options) => {
            const id = conn.id.trim();
            const displayName = conn.displayName.trim();
            if (!id || !displayName) return Promise.reject(new Error('Connection id and displayName are required'));
            const existing = st.llmConnectionConfigs.has(id) || st.llmConnections.some((c) => c.id === id);
            if (options?.createOnly && existing) {
                return Promise.reject(new Error(`Conflict: LLM connection \`${id}\` already exists`));
            }
            let validatedSecret: { key: string; value: string; label: string } | null = null;
            if (options?.secret) {
                const secretKey = options.secret.key.trim();
                const secretValue = options.secret.value.trim();
                if (!secretValue) return Promise.reject(new Error('llm_connection.secret_value_required: secret.value cannot be empty'));
                if (!secretKey) return Promise.reject(new Error('llm_connection.secret_key_required: secret.key cannot be empty'));
                const label = options.secret.label?.trim() || displayName;
                validatedSecret = { key: secretKey, value: secretValue, label };
            }
            const stored = mapLlmConnectionConfig(toRustLlmConnectionPayload(conn))
                ?? cloneJson({ ...conn, schemaVersion: conn.schemaVersion ?? 1, kind: conn.kind ?? 'tauritavern.llmConnection', id });
            if (validatedSecret) {
                const written = writeSecretEntry(validatedSecret.key, validatedSecret.value, validatedSecret.label);
                stored.auth = { secretRef: { key: written.key, id: written.id, labelSnapshot: written.label } };
            }
            const summary = llmConfigToSummary(stored);
            st.llmConnectionConfigs.set(id, cloneJson(stored));
            const idx = st.llmConnections.findIndex((c) => c.id === id);
            if (idx >= 0) st.llmConnections[idx] = summary; else st.llmConnections.push(summary);
            return Promise.resolve(cloneJson(summary));
        },
        deleteLlmConnection: (id) => {
            st.llmConnectionConfigs.delete(id);
            const idx = st.llmConnections.findIndex((c) => c.id === id);
            if (idx >= 0) st.llmConnections.splice(idx, 1);
            return Promise.resolve();
        },
        readSecretState: () => Promise.resolve(cloneJson(st.secrets)),
        writeSecret: ({ key, value, label }) => {
            const written = writeSecretEntry(key, value, label ?? 'Unlabeled');
            return Promise.resolve({ id: written.id, key, ...(label !== undefined ? { label } : {}) });
        },
        listRegexScripts: (_ctx, scope = 'all') => {
            const scopes: RegexScriptScope[] = scope === 'all' ? ['global', 'preset', 'character'] : [scope];
            return Promise.resolve(scopes.flatMap((s) => (st.regexStore[toRustRegexScope(s)] ?? []).map((r) => mapRegexScriptItem(r, s))));
        },
        replaceRegexScripts: (_ctx, scope, regexes) => {
            const rustScope = toRustRegexScope(scope);
            st.regexStore[rustScope] = regexes.map((r) => ({ ...toRustRegexScript(r), scope: rustScope }));
            return Promise.resolve(st.regexStore[rustScope].map((r) => mapRegexScriptItem(r, scope)));
        },
        formatWithRegex: (_ctx, input) => Promise.resolve(codecs.applyRegexRules([...(st.regexStore['global'] ?? []), ...(st.regexStore['preset'] ?? []), ...(st.regexStore['scoped'] ?? [])], input)),
        listQuickReplySets: () => Promise.resolve(cloneJson(st.quickReplySets)),
        saveQuickReplySet: (set) => {
            const name = set.name.trim();
            if (!name) return Promise.reject(new Error('Quick Reply set name is required'));
            const next = mapQuickReplySet(serializeQuickReplySet({ ...set, name })) ?? cloneJson({ ...set, name });
            const idx = st.quickReplySets.findIndex((s) => s.name === name);
            if (idx >= 0) st.quickReplySets[idx] = next; else st.quickReplySets.push(next);
            return Promise.resolve();
        },
        deleteQuickReplySet: (name) => { const idx = st.quickReplySets.findIndex((s) => s.name === name); if (idx >= 0) st.quickReplySets.splice(idx, 1); return Promise.resolve(); },
        getSyncStatus: () => Promise.resolve(syncProjection()),
        pairTtSyncServer: (pairUri) => {
            if (!pairUri.trim()) return Promise.reject(new Error('TT-Sync pair URI is required'));
            const id = `tt-srv-${Date.now()}-${st.seq++}`;
            st.ttSyncServers.push({ serverDeviceId: id, serverDeviceName: `TT-Sync Server (${st.ttSyncServers.length + 1})`, baseUrl: pairUri.trim(), pairedAtMs: Date.now(), lastSyncMs: null });
            st.syncStatus.ttSyncConfigured = true;
            return Promise.resolve(id);
        },
        removeTtSyncServer: (serverDeviceId) => {
            const idx = st.ttSyncServers.findIndex((s) => s.serverDeviceId === serverDeviceId);
            if (idx >= 0) st.ttSyncServers.splice(idx, 1);
            st.syncStatus.ttSyncConfigured = st.ttSyncServers.length > 0;
            return Promise.resolve();
        },
        runTtSync: ({ direction, serverDeviceId }) => {
            const srv = st.ttSyncServers.find((s) => s.serverDeviceId === serverDeviceId);
            if (!srv) return Promise.reject(new Error(`TT-Sync server not found: ${serverDeviceId}`));
            const now = Date.now(); srv.lastSyncMs = now; st.syncStatus.lastSyncAtMs = now;
            return Promise.resolve({ status: 'completed', jobId: `tt_${direction}_${now}_${st.seq++}`, filesTotal: 3, bytesTotal: 4096, filesDeleted: 0, message: null });
        },
        setLanSyncServerRunning: (running) => { st.syncStatus.lanRunning = running; st.syncStatus.address = running ? (st.syncStatus.address ?? '192.168.1.42') : null; st.syncStatus.port = running ? (st.syncStatus.port ?? 18443) : null; return Promise.resolve(); },
        pairLanSync: (pairUri) => {
            if (!pairUri.trim()) return Promise.reject(new Error('LAN pair URI is required'));
            const id = `lan-dev-${Date.now()}-${st.seq++}`;
            st.lanDevices.push({ deviceId: id, deviceName: `LAN Peer (${st.lanDevices.length + 1})`, lastKnownAddress: pairUri.trim(), pairedAtMs: Date.now(), lastSyncMs: null });
            st.syncStatus.pairedDevices = st.lanDevices.length;
            return Promise.resolve(id);
        },
        runLanSync: ({ direction, deviceId }) => {
            const dev = st.lanDevices.find((d) => d.deviceId === deviceId);
            if (!dev) return Promise.reject(new Error(`LAN device not found: ${deviceId}`));
            const now = Date.now(); dev.lastSyncMs = now; st.syncStatus.lastSyncAtMs = now;
            return Promise.resolve({ status: 'completed', jobId: `lan_${direction}_${now}_${st.seq++}`, filesTotal: 2, bytesTotal: 2048, filesDeleted: 0, message: null });
        },
        removeLanDevice: (deviceId) => {
            const idx = st.lanDevices.findIndex((d) => d.deviceId === deviceId);
            if (idx >= 0) st.lanDevices.splice(idx, 1);
            st.syncStatus.pairedDevices = st.lanDevices.length;
            return Promise.resolve();
        },
        getWindowSnapshot: () => Promise.resolve(st.windowSnapshot ? cloneJson(st.windowSnapshot) : null),
    };
}
