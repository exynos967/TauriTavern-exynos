import { isScriptExecutable } from '../store/shellStore.ts';
import type {
    NativeScriptScopeKind, NativeScriptTarget, NativeShellCommandBus, NativeShellCommandDefinition,
    NativeShellCommandResult, NativeShellStore, NativeShellView, NativeVariableTargetOption,
    NativeWorldSearchMode, RightInspectorTab, ShellTheme,
} from '../types.ts';

export type NativeShellAssistantToolsApi = Omit<TauriTavernAgentToolsApi, 'unregister'> & {
    unregister?: (toolId: string) => Promise<boolean | void> | void;
};
export type RegisteredAssistantToolsHandle = { registeredIds: string[]; unregister: () => Promise<void> };

const TEMPLATE_ARG_KEY = 'template' as const;
const MAX_JSON_DEPTH = 8;
const MAX_AUDIT_STRING_LEN = 256;
const SENSITIVE_KEY_RE = /token|secret|password|api.?key/i;
const FORBIDDEN_KEYS = new Set(['__proto__', 'constructor', 'prototype']);
const VALID_VIEWS = new Set<NativeShellView>(['chat', 'worldinfo', 'presets', 'scripts', 'agent', 'settings']);
const VALID_THEMES = new Set<ShellTheme>(['dark', 'light']);
const VALID_TABS = new Set<RightInspectorTab>(['assistant', 'state', 'provenance']);
const VALID_SEND_MODES = new Set<'chat' | 'continue' | 'regenerate'>(['chat', 'continue', 'regenerate']);
const VALID_WI_MODES = new Set<NativeWorldSearchMode>(['keyword', 'fts', 'vector', 'graph']);
const VALID_SCRIPT_SCOPES = new Set<NativeScriptScopeKind>(['global', 'preset', 'character']);
const VALID_VAR_SCOPES = new Set<TauriTavernHelperVariableScope>(['global', 'preset', 'character', 'chat', 'message', 'script', 'extension']);

function isPlainRecord(value: unknown): value is Record<string, unknown> {
    if (typeof value !== 'object' || value === null || Array.isArray(value)) return false;
    const proto: unknown = Object.getPrototypeOf(value);
    return proto === Object.prototype || proto === null;
}

function assertSafeJsonValue(value: unknown, path: string, depth = 0, seen = new Set<object>()): void {
    if (depth > MAX_JSON_DEPTH) throw new Error(`Invalid argument "${path}": exceeds max nesting depth (${MAX_JSON_DEPTH})`);
    if (value === null || typeof value === 'boolean' || typeof value === 'string') return;
    if (typeof value === 'number') {
        if (!Number.isFinite(value)) throw new Error(`Invalid argument "${path}": non-finite number is not JSON-serializable`);
        return;
    }
    if (typeof value !== 'object') throw new Error(`Invalid argument "${path}": non-JSON value (${typeof value})`);
    if (seen.has(value)) throw new Error(`Invalid argument "${path}": circular reference is not JSON-serializable`);
    seen.add(value);
    try {
        if (Array.isArray(value)) {
            for (let i = 0; i < value.length; i += 1) assertSafeJsonValue(value[i], `${path}[${i}]`, depth + 1, seen);
            return;
        }
        if (!isPlainRecord(value)) throw new Error(`Invalid argument "${path}": expected plain JSON object`);
        for (const key of Object.getOwnPropertyNames(value)) {
            if (FORBIDDEN_KEYS.has(key)) throw new Error(`Invalid argument "${path}": forbidden key "${key}"`);
            const child = value[key];
            if (child === undefined) throw new Error(`Invalid argument "${path}.${key}": undefined is not JSON-serializable`);
            assertSafeJsonValue(child, `${path}.${key}`, depth + 1, seen);
        }
    } finally { seen.delete(value); }
}

function validateArgs(def: NativeShellCommandDefinition, rawArgs: unknown): Record<string, unknown> {
    if (!isPlainRecord(rawArgs)) throw new Error(`Invalid arguments for "${def.name}": expected plain JSON object`);
    const schemaProps = def.parametersSchema['properties'];
    const allowed = isPlainRecord(schemaProps) ? schemaProps : {};
    const clean = Object.create(null) as Record<string, unknown>;
    for (const key of Object.getOwnPropertyNames(rawArgs)) {
        if (FORBIDDEN_KEYS.has(key)) throw new Error(`Invalid argument "${key}": forbidden prototype key`);
        if (!Object.prototype.hasOwnProperty.call(allowed, key)) throw new Error(`Unknown argument "${key}" for command "${def.name}"`);
        const val = rawArgs[key];
        if (val !== undefined) { assertSafeJsonValue(val, key, 1); clean[key] = val; }
    }
    return clean;
}

function toJsonValue(value: unknown, depth = 0, seen = new Set<object>()): TauriTavernJsonValue {
    if (depth > MAX_JSON_DEPTH) return null;
    if (value === null || typeof value === 'boolean' || typeof value === 'string') return value;
    if (typeof value === 'number') return Number.isFinite(value) ? value : null;
    if (typeof value !== 'object' || seen.has(value)) return null;
    seen.add(value);
    try {
        if (Array.isArray(value)) return value.map((item) => toJsonValue(item, depth + 1, seen));
        const out = Object.create(null) as Record<string, TauriTavernJsonValue>;
        for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
            if (!FORBIDDEN_KEYS.has(k) && v !== undefined) out[k] = toJsonValue(v, depth + 1, seen);
        }
        return out;
    } finally { seen.delete(value); }
}

function sanitizeAuditValue(value: unknown, depth = 0, seen = new Set<object>()): unknown {
    if (depth > MAX_JSON_DEPTH) return '[MaxDepth]';
    if (typeof value === 'string') return value.length > MAX_AUDIT_STRING_LEN ? `${value.slice(0, MAX_AUDIT_STRING_LEN)}…` : value;
    if (value === null || typeof value === 'boolean' || typeof value === 'number') return value;
    if (typeof value !== 'object') return typeof value === 'bigint' || typeof value === 'symbol' ? value.toString() : `[${typeof value}]`;
    if (seen.has(value)) return '[Circular]';
    seen.add(value);
    try {
        if (Array.isArray(value)) return value.slice(0, 32).map((item) => sanitizeAuditValue(item, depth + 1, seen));
        const out = Object.create(null) as Record<string, unknown>;
        for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
            if (!FORBIDDEN_KEYS.has(k) && v !== undefined) out[k] = SENSITIVE_KEY_RE.test(k) ? '[REDACTED]' : sanitizeAuditValue(v, depth + 1, seen);
        }
        return out;
    } finally { seen.delete(value); }
}

const sanitizeAuditArgs = (command: string, rawArgs: unknown): Record<string, unknown> => {
    if (!isPlainRecord(rawArgs)) return {};
    const rawContentLen = command === 'chat.sendMessage' && typeof rawArgs['content'] === 'string'
        ? rawArgs['content'].length
        : null;
    const sanitized = sanitizeAuditValue(rawArgs, 0);
    if (!isPlainRecord(sanitized)) return {};
    if (command === 'chat.sendMessage' && 'content' in sanitized && typeof sanitized['content'] === 'string') {
        sanitized['content'] = `[${rawContentLen ?? sanitized['content'].length} chars]`;
    }
    if (typeof sanitized['key'] === 'string' && SENSITIVE_KEY_RE.test(sanitized['key']) && 'value' in sanitized) {
        sanitized['value'] = '[REDACTED]';
    }
    return sanitized;
};

const requireNonEmptyString = (args: Record<string, unknown>, key: string): string => {
    const val = args[key];
    if (typeof val !== 'string' || !val.trim()) throw new Error(`Invalid argument "${key}": expected non-empty string`);
    return val.trim();
};
const requireString = (args: Record<string, unknown>, key: string): string => {
    const val = args[key];
    if (typeof val !== 'string') throw new Error(`Invalid argument "${key}": expected string`);
    return val;
};
const requireSafeInt = (args: Record<string, unknown>, key: string, min = 0): number => {
    const val = args[key];
    if (typeof val !== 'number' || !Number.isSafeInteger(val) || val < min) throw new Error(`Invalid argument "${key}": expected integer >= ${min}`);
    return val;
};
const requireStringArray = (args: Record<string, unknown>, key: string): string[] => {
    const val = args[key];
    if (!Array.isArray(val) || val.some((item) => typeof item !== 'string')) throw new Error(`Invalid argument "${key}": expected string[]`);
    return val as string[];
};
const requireEnum = <T extends string>(args: Record<string, unknown>, key: string, allowed: Set<T>): T => {
    const val = requireNonEmptyString(args, key);
    if (!allowed.has(val as T)) throw new Error(`Invalid argument "${key}": expected one of ${Array.from(allowed).join(', ')}`);
    return val as T;
};
const requireScriptTarget = (args: Record<string, unknown>): NativeScriptTarget => ({
    scope: requireEnum(args, 'scope', VALID_SCRIPT_SCOPES),
    ownerId: requireString(args, 'ownerId'),
    id: requireNonEmptyString(args, 'id'),
});

const defineCommand = (
    name: string, description: string, properties: Record<string, TauriTavernJsonValue>,
    required?: string[], requiresHumanConfirmation?: boolean,
): NativeShellCommandDefinition => ({
    name, description, ...(requiresHumanConfirmation ? { requiresHumanConfirmation: true } : {}),
    parametersSchema: { type: 'object', properties, ...(required ? { required } : {}), additionalProperties: false },
});

const SCRIPT_SCOPE_SCHEMA: TauriTavernJsonValue = { type: 'string', enum: ['global', 'preset', 'character'] };
const COMMAND_DEFINITIONS: readonly NativeShellCommandDefinition[] = Object.freeze([
    defineCommand('shell.getSnapshot', 'Return a compact typed snapshot of the active Native Shell workspace state.', {}),
    defineCommand('shell.navigate', 'Switch the active Native Shell primary workspace view.', { view: { type: 'string', enum: ['chat', 'worldinfo', 'presets', 'scripts', 'agent', 'settings'] } }, ['view']),
    defineCommand('shell.setTheme', 'Switch the Native Shell color theme between dark and light.', { theme: { type: 'string', enum: ['dark', 'light'] } }, ['theme']),
    defineCommand('shell.setInspectorTab', 'Open and focus a tab inside the right inspector drawer.', { tab: { type: 'string', enum: ['assistant', 'state', 'provenance'] } }, ['tab']),
    defineCommand('chat.selectCharacter', 'Select an active character by avatar filename and load its chats.', { avatar: { type: 'string' } }, ['avatar']),
    defineCommand('chat.selectChat', 'Open a chat file belonging to the active character.', { fileName: { type: 'string' } }, ['fileName']),
    defineCommand('chat.sendMessage', 'Send a chat message, continue the last assistant reply, or regenerate a swipe.', { content: { type: 'string' }, mode: { type: 'string', enum: ['chat', 'continue', 'regenerate'] } }),
    defineCommand('chat.switchSwipe', 'Switch an existing chat message floor (by authoritative messageId) to a specific swipe index.', { messageId: { type: 'integer', minimum: 0 }, messageIndex: { type: 'integer', minimum: 0 }, swipeId: { type: 'integer', minimum: 0 } }, ['swipeId']),
    defineCommand('worldinfo.search', 'Run multi-modal WorldInfo retrieval (keyword/fts/vector/graph).', { query: { type: 'string' }, modes: { type: 'array', items: { type: 'string', enum: ['keyword', 'fts', 'vector', 'graph'] } } }, ['query']),
    defineCommand('worldinfo.upsertEntry', 'Create or update a WorldInfo entry inside a named lorebook.', { bookName: { type: 'string' }, uid: { type: 'integer', minimum: 0 }, comment: { type: 'string' }, keys: { type: 'array', items: { type: 'string' } }, content: { type: 'string' } }, ['bookName', 'uid', 'comment', 'keys', 'content']),
    defineCommand('preset.select', 'Select an active prompt preset by type and name.', { presetType: { type: 'string' }, name: { type: 'string' } }, ['presetType', 'name']),
    defineCommand('preset.previewEjs', 'Dry-run an EJS prompt snippet against the active chat variables.', { [TEMPLATE_ARG_KEY]: { type: 'string' } }, [TEMPLATE_ARG_KEY]),
    defineCommand('script.approve', 'Approve a TavernHelper script by composite key and verified SHA-256 digest (human confirmation required).', { scope: SCRIPT_SCOPE_SCHEMA, ownerId: { type: 'string' }, id: { type: 'string' }, expectedSha256: { type: 'string' } }, ['scope', 'ownerId', 'id', 'expectedSha256'], true),
    defineCommand('script.triggerButton', 'Trigger a declarative button on an approved TavernHelper script.', { scope: SCRIPT_SCOPE_SCHEMA, ownerId: { type: 'string' }, id: { type: 'string' }, buttonName: { type: 'string' } }, ['scope', 'ownerId', 'id', 'buttonName']),
    defineCommand('state.setVariable', 'Set a variable in the global, preset, character, chat, message, script, or extension scope.', {
        scope: { type: 'string', enum: ['global', 'preset', 'character', 'chat', 'message', 'script', 'extension'] },
        key: { type: 'string' }, value: {}, messageId: { type: 'integer', minimum: 0 }, swipeId: { type: 'integer', minimum: 0 },
        extensionId: { type: 'string' },
        scriptTarget: { type: 'object', properties: { scope: SCRIPT_SCOPE_SCHEMA, ownerId: { type: 'string' }, id: { type: 'string' } }, required: ['scope', 'ownerId', 'id'], additionalProperties: false },
    }, ['scope', 'key', 'value']),
]);

const DEFINITION_MAP = new Map<string, NativeShellCommandDefinition>(COMMAND_DEFINITIONS.map((def) => [def.name, def]));
type CommandHandler = (args: Record<string, unknown>) => Promise<{ summary: string; data?: unknown }>;

export function createNativeShellCommandBus(store: NativeShellStore): NativeShellCommandBus {
    let auditSeq = 0;

    const handlers: Record<string, CommandHandler> = {
        'shell.getSnapshot': () => {
            const snap = store.getSnapshot();
            return Promise.resolve({
                summary: `Snapshot: view=${snap.activeView}, char=${snap.selectedCharacterAvatar ?? 'none'}, msgs=${snap.messages.length}`,
                data: {
                    ready: snap.ready, bootstrapStatus: snap.bootstrapStatus, mode: snap.mode,
                    activeView: snap.activeView, rightTab: snap.rightTab, theme: snap.theme,
                    selectedCharacterAvatar: snap.selectedCharacterAvatar, selectedChatFile: snap.selectedChatFile,
                    messageCount: snap.messages.length, totalMessages: snap.totalMessages,
                    activeStateId: snap.activeStateId, selectedWorldBook: snap.selectedWorldBook,
                    selectedPresetType: snap.selectedPresetType, selectedPresetName: snap.selectedPresetName,
                    pendingScriptApprovals: snap.scriptRuntimeSnapshot.pendingApprovals.length,
                    visibleScriptButtons: snap.scriptRuntimeSnapshot.visibleButtons.length, chatVariables: snap.chatVariables,
                },
            });
        },
        'shell.navigate': (args) => { const view = requireEnum(args, 'view', VALID_VIEWS); store.setView(view); return Promise.resolve({ summary: `Navigated to view "${view}"`, data: { view } }); },
        'shell.setTheme': (args) => { const theme = requireEnum(args, 'theme', VALID_THEMES); store.setTheme(theme); return Promise.resolve({ summary: `Switched theme to "${theme}"`, data: { theme } }); },
        'shell.setInspectorTab': (args) => { const tab = requireEnum(args, 'tab', VALID_TABS); store.setRightTab(tab); return Promise.resolve({ summary: `Focused inspector tab "${tab}"`, data: { tab } }); },
        'chat.selectCharacter': async (args) => { const avatar = requireNonEmptyString(args, 'avatar'); await store.selectCharacter(avatar); return { summary: `Selected character "${avatar}"`, data: { avatar } }; },
        'chat.selectChat': async (args) => { const fileName = requireNonEmptyString(args, 'fileName'); await store.selectChat(fileName); return { summary: `Opened chat "${fileName}"`, data: { fileName, messageCount: store.getSnapshot().messages.length } }; },
        'chat.sendMessage': async (args) => {
            const mode = args['mode'] !== undefined ? requireEnum(args, 'mode', VALID_SEND_MODES) : 'chat';
            const content = mode === 'chat' ? requireNonEmptyString(args, 'content') : (args['content'] !== undefined ? requireString(args, 'content') : '');
            await store.sendMessage(content, { mode });
            return { summary: `Executed chat.sendMessage (${mode}, ${content.length} chars)`, data: { mode, messageCount: store.getSnapshot().messages.length } };
        },
        'chat.switchSwipe': async (args) => {
            const hasId = Object.prototype.hasOwnProperty.call(args, 'messageId');
            const hasIdx = Object.prototype.hasOwnProperty.call(args, 'messageIndex');
            if (!hasId && !hasIdx) throw new Error('Invalid argument "messageId": expected integer >= 0');
            const messageId = hasId ? requireSafeInt(args, 'messageId', 0) : requireSafeInt(args, 'messageIndex', 0);
            if (hasId && hasIdx && requireSafeInt(args, 'messageIndex', 0) !== messageId) throw new Error('Conflicting "messageId" and "messageIndex" arguments');
            const swipeId = requireSafeInt(args, 'swipeId', 0);
            await store.switchSwipe(messageId, { swipeId });
            return { summary: `Switched floor #${messageId} to swipe #${swipeId}`, data: { messageId, swipeId } };
        },
        'worldinfo.search': async (args) => {
            const query = requireString(args, 'query');
            const rawModes = args['modes'];
            let modes: NativeWorldSearchMode[] | undefined;
            if (rawModes !== undefined) {
                if (!Array.isArray(rawModes) || rawModes.some((m) => typeof m !== 'string' || !VALID_WI_MODES.has(m as NativeWorldSearchMode))) {
                    throw new Error('Invalid argument "modes": expected array of keyword, fts, vector, graph');
                }
                modes = rawModes as NativeWorldSearchMode[];
            }
            const hits = await store.searchWorldInfo(query, modes);
            return { summary: `WorldInfo search "${query}" returned ${hits.length} hit(s)`, data: { hits } };
        },
        'worldinfo.upsertEntry': async (args) => {
            const bookName = requireNonEmptyString(args, 'bookName');
            const saved = await store.upsertWorldEntry(bookName, {
                uid: requireSafeInt(args, 'uid', 0), comment: requireString(args, 'comment'),
                keys: requireStringArray(args, 'keys'), content: requireString(args, 'content'),
            });
            return { summary: `Upserted WorldInfo entry #${saved.uid} in "${bookName}"`, data: { entry: saved } };
        },
        'preset.select': (args) => {
            const presetType = requireNonEmptyString(args, 'presetType'); const name = requireNonEmptyString(args, 'name');
            store.selectPreset(presetType, name);
            return Promise.resolve({ summary: `Selected preset ${presetType}/${name}`, data: { presetType, name } });
        },
        'preset.previewEjs': async (args) => {
            const preview = await store.previewEjsTemplate(requireString(args, TEMPLATE_ARG_KEY));
            return { summary: `Previewed EJS snippet (${preview.renderedText.length} chars, ${preview.mutations.length} mutations)`, data: { preview } };
        },
        'script.approve': async (args) => {
            const target = requireScriptTarget(args);
            const expectedSha256 = requireNonEmptyString(args, 'expectedSha256');
            await store.approveScript({ ...target, expectedSha256 });
            return { summary: `Approved script ${target.scope}/${target.id} (${expectedSha256.slice(0, 12)})`, data: target };
        },
        'script.triggerButton': async (args) => {
            const target = requireScriptTarget(args);
            const buttonName = requireNonEmptyString(args, 'buttonName');
            const found = store.getSnapshot().scripts.find((s) => s.scopeKind === target.scope && s.ownerId === target.ownerId && s.id === target.id);
            if (!found) throw new Error(`Script not found: ${target.scope}/${target.ownerId}/${target.id}`);
            if (!isScriptExecutable(found)) throw new Error(`Script "${target.id}" is not approved and enabled for execution`);
            await store.triggerScriptButton(target, buttonName);
            return { summary: `Triggered button "${buttonName}" on script ${target.id}`, data: { ...target, buttonName } };
        },
        'state.setVariable': async (args) => {
            const scope = requireEnum(args, 'scope', VALID_VAR_SCOPES);
            const key = requireNonEmptyString(args, 'key');
            if (!Object.prototype.hasOwnProperty.call(args, 'value')) throw new Error('Invalid argument "value": value is required');
            const value = args['value'];
            const varOpt: Partial<NativeVariableTargetOption> = {};
            if (args['messageId'] !== undefined) varOpt.messageId = requireSafeInt(args, 'messageId', 0);
            if (args['swipeId'] !== undefined) varOpt.swipeId = requireSafeInt(args, 'swipeId', 0);
            if (args['extensionId'] !== undefined) varOpt.extensionId = requireNonEmptyString(args, 'extensionId');
            if (args['scriptTarget'] !== undefined) {
                if (!isPlainRecord(args['scriptTarget'])) throw new Error('Invalid argument "scriptTarget": expected object');
                varOpt.scriptTarget = requireScriptTarget(args['scriptTarget']);
            }
            await store.setVariable(scope, key, value, varOpt);
            return { summary: `Set ${scope} variable "${key}"`, data: { scope, key, value } };
        },
    };

    const fail = (command: string, rawArgs: unknown, error: string): NativeShellCommandResult => {
        auditSeq += 1;
        store.appendCommandAudit({ id: `cmd_${Date.now()}_${auditSeq}`, timestampMs: Date.now(), command, args: sanitizeAuditArgs(command, rawArgs), ok: false, summary: error });
        return { ok: false, command, summary: error, error };
    };

    return {
        listDefinitions: () => COMMAND_DEFINITIONS.map((def) => ({ ...def })),
        async execute(command: string, args: Record<string, unknown> = {}, options = {}): Promise<NativeShellCommandResult> {
            const def = DEFINITION_MAP.get(command);
            const handler = Object.prototype.hasOwnProperty.call(handlers, command) ? handlers[command] : undefined;
            if (!def || !handler) return fail(command, args, `Unknown native shell command: "${command}"`);
            const signal = options.signal;
            if (signal?.aborted) return fail(command, args, `Command "${command}" aborted before execution.`);
            if (def.requiresHumanConfirmation && options.caller === 'assistant') {
                return fail(command, args, `Command "${command}" requires explicit human confirmation and cannot be executed by an assistant.`);
            }
            const onAbort = signal && command === 'chat.sendMessage'
                ? () => { void store.stopGeneration().catch(() => {}); }
                : null;
            if (signal && onAbort) signal.addEventListener('abort', onAbort, { once: true });
            try {
                const validated = validateArgs(def, args);
                const out = await handler(validated);
                if (signal?.aborted) return fail(command, validated, `Command "${command}" aborted before returning result.`);
                auditSeq += 1;
                store.appendCommandAudit({ id: `cmd_${Date.now()}_${auditSeq}`, timestampMs: Date.now(), command, args: sanitizeAuditArgs(command, validated), ok: true, summary: out.summary });
                return { ok: true, command, summary: out.summary, ...(out.data !== undefined ? { data: out.data } : {}) };
            } catch (err) {
                return fail(command, args, err instanceof Error ? err.message : String(err));
            } finally {
                if (signal && onAbort) signal.removeEventListener('abort', onAbort);
            }
        },
    };
}

export async function registerNativeShellAssistantTools(
    toolsApi: NativeShellAssistantToolsApi,
    commandBus: NativeShellCommandBus,
    options: { extensionId?: string } = {},
): Promise<RegisteredAssistantToolsHandle> {
    const extensionId = options.extensionId?.trim() || 'native-shell';
    const registeredIds: string[] = [];
    let unregisterPromise: Promise<void> | null = null;

    const cleanupIds = async (ids: string[]) => {
        for (let i = ids.length - 1; i >= 0; i -= 1) {
            const toolId = ids[i];
            if (!toolId) continue;
            try {
                if (typeof toolsApi.unregister === 'function') await toolsApi.unregister(toolId);
                else if (typeof toolsApi.setEnabled === 'function') await toolsApi.setEnabled(toolId, false);
            } catch { /* best-effort rollback */ }
        }
    };

    try {
        for (const def of commandBus.listDefinitions().filter((d) => !d.requiresHumanConfirmation)) {
            await toolsApi.register(
                { extensionId, name: def.name, description: def.description, inputSchema: def.parametersSchema, contexts: ['session', 'chat'], enabled: true },
                async (args, context) => {
                    if (context.signal.aborted) throw new Error(`Command "${def.name}" cancelled before execution.`);
                    const result = await commandBus.execute(def.name, args, { signal: context.signal, caller: 'assistant' });
                    if (context.signal.aborted) throw new Error(`Command "${def.name}" cancelled.`);
                    if (!result.ok) throw new Error(result.error ?? result.summary);
                    return toJsonValue({ ok: result.ok, command: result.command, summary: result.summary, ...(result.data !== undefined ? { data: result.data } : {}) });
                },
            );
            registeredIds.push(`extension/${extensionId}:${def.name}`);
        }
    } catch (err) {
        await cleanupIds(registeredIds);
        throw err;
    }

    return {
        registeredIds: registeredIds.slice(),
        unregister() {
            if (!unregisterPromise) unregisterPromise = cleanupIds(registeredIds);
            return unregisterPromise;
        },
    };
}
