import { commandErrorForStatus } from '/scripts/util/command-error-utils.js';
import { characterAvatarFileNameFromStem } from '/tauri/main/services/characters/character-identity.js';
import { readChatRecords } from '../commands/chat.js';

function estimateTokens(text) {
    const value = String(text ?? '');
    return value.length === 0 ? 0 : Math.max(1, Math.ceil(value.length / 4));
}

function resolveCompileHistory(backend, dto) {
    if (Array.isArray(dto?.inlineMessages)) {
        return dto.inlineMessages;
    }
    let rawRecords = [];
    try {
        if (dto?.chatRef?.kind === 'character') {
            const payload = readChatRecords(backend, {
                avatar_url: characterAvatarFileNameFromStem(dto.chatRef.characterId),
                file_name: dto.chatRef.fileName,
            });
            if (Array.isArray(payload)) {
                rawRecords = payload.length > 0 && payload[0] && !Object.hasOwn(payload[0], 'mes')
                    ? payload.slice(1)
                    : payload;
            }
        } else if (dto?.chatRef?.kind === 'group') {
            const payload = backend.json('/api/chats/group/get', { id: dto.chatRef.chatId });
            if (Array.isArray(payload)) {
                rawRecords = payload.length > 0 && payload[0] && !Object.hasOwn(payload[0], 'mes')
                    ? payload.slice(1)
                    : payload;
            }
        }
    } catch {
        rawRecords = [];
    }
    if (Number.isInteger(dto?.upToMessageCount) && dto.upToMessageCount >= 0) {
        return rawRecords.slice(0, dto.upToMessageCount);
    }
    return rawRecords;
}

function extractInlinePresetToolDefinitions(dto) {
    const preset = dto?.inlinePreset;
    if (!preset || !Array.isArray(preset.prompts)) return [];
    const order = Array.isArray(preset.prompt_order)
        ? (preset.prompt_order.find(entry => Number(entry?.character_id) === 100001)?.order ?? preset.prompt_order[0]?.order ?? [])
        : [];
    const byId = new Map(preset.prompts.filter(Boolean).map(p => [p.identifier, p]));
    const definitions = [];
    for (const item of order) {
        if (!item?.enabled) continue;
        const entry = byId.get(item.identifier);
        if (!entry || entry.role !== 'tool_definition' || !entry.fields?.name) continue;
        const { name, ...rest } = entry.fields;
        definitions.push({
            type: 'function',
            function: {
                name,
                ...(entry.content ? { description: entry.content } : {}),
                ...rest,
            },
        });
    }
    return definitions;
}

function compileMockChatContext(backend, dto = {}) {
    const rawHistory = resolveCompileHistory(backend, dto);
    const messages = [];
    const pieces = [];
    let staticPrefixTokens = 0;
    let historyTokens = 0;
    let ephemeralTailTokens = 0;

    const mainContent = typeof dto?.chatMetadataOverrides?.systemPrompt === 'string' && dto.chatMetadataOverrides.systemPrompt.trim()
        ? dto.chatMetadataOverrides.systemPrompt
        : 'Write the next reply.';
    const mainTokens = estimateTokens(mainContent);
    messages.push({ role: 'system', content: mainContent });
    staticPrefixTokens += mainTokens;
    pieces.push({
        segment: 'static_prefix',
        sourceKind: 'preset',
        identifier: 'main',
        label: 'Main Prompt',
        tokens: mainTokens,
        cachePinned: true,
        messageIndex: 0,
    });
    const staticPrefixEndIndex = messages.length;

    rawHistory.forEach((record, index) => {
        if (!record || record.is_system) return;
        const role = record.role === 'tool'
            ? 'tool'
            : (record.is_user ? 'user' : (record.role || 'assistant'));
        const content = String(record.mes ?? record.content ?? '');
        const tokens = estimateTokens(content);
        messages.push({ role, content });
        historyTokens += tokens;
        pieces.push({
            segment: 'history',
            sourceKind: 'chat',
            identifier: `chat:${index}`,
            label: `Message #${index}`,
            tokens,
            cachePinned: true,
            messageIndex: index,
        });
    });
    const historyEndIndex = messages.length;

    const appendTail = (identifier, label, role, text) => {
        if (typeof text !== 'string' || !text.length) return;
        const tokens = estimateTokens(text);
        const messageIndex = messages.length;
        messages.push({ role, content: text });
        ephemeralTailTokens += tokens;
        pieces.push({
            segment: 'ephemeral_tail',
            sourceKind: 'preset',
            identifier,
            label,
            tokens,
            cachePinned: false,
            messageIndex,
        });
    };

    appendTail('impersonate', 'Impersonate Prompt', 'system', dto?.impersonatePrompt);
    appendTail('quietPrompt', 'Quiet Prompt', 'system', dto?.quietPrompt);
    appendTail('quietToolRequest', 'Literal Tail Prompt', 'user', dto?.literalTailPrompt);
    appendTail('bias', 'Prompt Bias', dto?.promptBiasIsUser ? 'user' : 'assistant', dto?.promptBias);

    const totalTokens = staticPrefixTokens + historyTokens + ephemeralTailTokens;
    return {
        messages,
        cacheScope: `mock:${dto?.stableChatId || 'inline'}`,
        staticPrefixEndIndex,
        historyEndIndex,
        provenance: {
            staticPrefixEndIndex,
            historyEndIndex,
            totalTokens,
            staticPrefixTokens,
            historyTokens,
            ephemeralTailTokens,
            pieces,
        },
        worldInfoActivation: [],
        effectiveStateId: null,
        stateChanged: false,
        nextVariables: {},
        nextGlobalVariables: null,
        settingsRevisionTransition: null,
        nextSceneWorkingSet: {},
        committedScopes: [],
        presetToolDefinitions: extractInlinePresetToolDefinitions(dto),
    };
}

function compileMockTextCompletionContext(backend, dto = {}) {
    const rawHistory = resolveCompileHistory(backend, dto);
    const userName = dto?.userName || 'User';
    const charName = dto?.activeCharacterName || 'Character';
    const lines = [];
    const pieces = [];
    let historyTokens = 0;
    let historyMessageCount = 0;

    rawHistory.forEach((record, index) => {
        if (!record || record.is_system) return;
        const speaker = record.name || (record.is_user ? userName : charName);
        const content = String(record.mes ?? record.content ?? '');
        const line = `${speaker}: ${content}`;
        const tokens = estimateTokens(line);
        lines.push(line);
        historyTokens += tokens;
        historyMessageCount += 1;
        pieces.push({
            segment: 'history',
            sourceKind: 'chat',
            identifier: `chat:${index}`,
            label: `Message #${index}`,
            tokens,
            cachePinned: true,
            messageIndex: index,
        });
    });

    if (typeof dto?.quietPrompt === 'string' && dto.quietPrompt.length) {
        lines.push(dto.quietPrompt);
    }
    if (typeof dto?.promptBias === 'string' && dto.promptBias.trim().length) {
        lines.push(dto.promptBias);
    }

    const prompt = lines.join('\n');
    const promptTokens = estimateTokens(prompt);
    const stopStrings = [];
    if (dto?.storyStringConfig?.names_as_stop_strings !== false && userName) {
        stopStrings.push(`\n${userName}:`);
    }
    if (Array.isArray(dto?.customStoppingStrings)) {
        for (const item of dto.customStoppingStrings) {
            if (typeof item === 'string' && item.length && !stopStrings.includes(item)) {
                stopStrings.push(item);
            }
        }
    }

    return {
        prompt,
        stopStrings,
        negativePrompt: dto?.cfgConfig?.negative_prompt ?? null,
        positivePrompt: dto?.cfgConfig?.positive_prompt ?? null,
        cfgGuidanceScale: dto?.cfgConfig?.guidance_scale ?? null,
        promptTokens,
        historyMessageCount,
        provenance: {
            staticPrefixEndIndex: 0,
            historyEndIndex: historyMessageCount,
            totalTokens: promptTokens,
            staticPrefixTokens: 0,
            historyTokens,
            ephemeralTailTokens: Math.max(0, promptTokens - historyTokens),
            pieces,
        },
        worldInfoActivation: [],
        effectiveStateId: null,
        stateChanged: false,
        nextVariables: {},
        nextGlobalVariables: null,
        settingsRevisionTransition: null,
        nextSceneWorkingSet: {},
        committedScopes: [],
    };
}

export function createGenerationCommands(backend, settings) {
    const { json, request } = backend;
    const sessions = new Map();
    function get(id) {
        const value = sessions.get(id);
        if (!value) throw { NotFound: `Unknown generation stream: ${id}` };
        return value;
    }
    async function pull(session) {
        if (session.status !== 'running') return { events: [], status: session.status };
        try {
            const { value, done } = await session.reader.read();
            if (session.status === 'cancelled') return { events: [], status: 'cancelled' };
            const seq = ++session.seq;
            if (done || value.data === '[DONE]') {
                session.status = 'done';
                return { events: [{ type: 'done', seq }], status: 'done' };
            }
            return { events: [{ type: 'chunk', seq, data: value.data }], status: 'running' };
        } catch (error) {
            session.status = 'error';
            return { events: [{ type: 'error', seq: ++session.seq, message: String(error) }], status: 'error' };
        }
    }
    async function start(streamId, url, dto) {
        const { default: EventSourceStream } = await import('/scripts/sse-stream.js');
        if (sessions.has(streamId)) throw { Conflict: `Generation stream already exists: ${streamId}` };
        const { body } = request(url, JSON.stringify(dto));
        if (body === null || typeof body === 'string') throw new Error('Streaming generation requires a ReadableStream body');
        const reader = body.pipeThrough(new EventSourceStream()).getReader();
        sessions.set(streamId, { reader, seq: 0, cursor: -1, status: 'running', batch: undefined });
    }
    async function close(id) {
        const session = sessions.get(id);
        if (!session) return;
        sessions.delete(id);
        session.status = 'cancelled';
        await session.reader.cancel();
    }
    return {
        chat_history_generation_started: () => undefined,
        chat_history_generation_finished: () => undefined,
        get_generation_notification_state: async () => ({
            enabled: Boolean((await settings.get()).generation_notifications_enabled),
            backgroundShowsProgressUi: false,
        }),
        get_notification_permission_state: () => 'denied',
        compile_chat_context: ({ dto }) => compileMockChatContext(backend, dto),
        compile_chat_context_preview: ({ dto }) => {
            const compiled = compileMockChatContext(backend, dto);
            const model = dto?.modelId ?? 'gpt-4o';
            return {
                source: 'openai',
                model,
                endpoint: 'https://api.openai.com/v1/chat/completions',
                requestRaw: JSON.stringify({ model, messages: compiled.messages }),
                requestReadable: compiled.messages.map(m => `${String(m.role).toUpperCase()}: ${String(m.content ?? '')}`).join('\n'),
                view: {
                    request: {
                        kind: 'chat',
                        system: [],
                        messages: compiled.messages.map(m => ({
                            role: m.role,
                            parts: [{ type: 'text', text: String(m.content ?? ''), cacheBreakpoint: false }],
                        })),
                        tools: [],
                        parameters: [],
                    },
                },
                provenance: compiled.provenance,
            };
        },
        compile_text_completion_context: ({ dto }) => compileMockTextCompletionContext(backend, dto),
        get_chat_completions_status: ({ dto }) => json('/api/backends/chat-completions/status', dto),
        generate_chat_completion: ({ dto }) => json('/api/backends/chat-completions/generate', dto),
        start_chat_completion_stream: ({ streamId, dto }) => start(streamId, '/api/backends/chat-completions/generate', dto),
        get_text_completions_status: ({ dto }) => {
            const response = request('/api/backends/text-completions/status', JSON.stringify(dto));
            if (typeof response.body !== 'string') {
                throw new Error('POST /api/backends/text-completions/status: expected a JSON response');
            }
            const { result, data } = JSON.parse(response.body);
            const supports_tokenization = new Headers(response.headers).get('x-supports-tokenization') === 'true';
            return { result, data, supports_tokenization };
        },
        get_text_completions_props: ({ dto }) => json('/api/backends/text-completions/props', dto),
        generate_text_completion: ({ dto }) => {
            const completion = json('/api/backends/text-completions/generate', dto);
            if (completion?.error === true) {
                const message = typeof completion.response === 'string' ? completion.response.trim() : '';
                throw commandErrorForStatus(completion.status, message || 'Text completion generation failed');
            }
            return completion;
        },
        start_text_completion_stream: ({ streamId, dto }) => start(streamId, '/api/backends/text-completions/generate', dto),
        read_generation_stream: ({ streamId, afterSeq }) => {
            const session = get(streamId);
            if (afterSeq === session.cursor) return session.batch;
            if (afterSeq !== session.seq) throw { BadRequest: `Invalid generation cursor: ${afterSeq}` };
            session.cursor = afterSeq;
            return session.batch = pull(session);
        },
        close_generation_stream: ({ streamId }) => close(streamId),
        cancel_generation: () => undefined,
    };
}
