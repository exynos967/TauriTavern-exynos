// The frontend layer: runs the built Native Shell frontend in Playwright's pinned headless Chromium and counts
// the engine work, host traffic and JavaScript allocations each scenario step causes, and the host calls the
// backend layer replays.
import { createServer } from 'node:http';
import { readdir, readFile } from 'node:fs/promises';
import path from 'node:path';
import { chromium } from 'playwright';
import { CONTENT_TYPES, frontendFile, frontendRoot } from '../helpers/frontend-server.mjs';
import { pageData } from './dataset.mjs';

const NATIVE_SHELL_ENTRY = '<script type="module" src="/scripts/tauri/ui/native-shell/dist/native-shell.bundle.js"></script>';

function bootstrap() {
    const data = pageData();
    return `<script>
// Timers and clocks must not decide how DOM changes batch into frames, or which step does a piece of work:
// - a timeout shorter than a frame runs just before the next frame, so a chain of them lands in one frame;
// - during a step, a timeout up to 10 s, which covers debounces and a toast's lifetime, waits until the page is
//   quiet, when the harness runs every pending timeout in due order on a clock that only those runs advance; an
//   interval the step starts ticks once each time the page goes quiet. Timers from before the step wait until it
//   ends. performance.now() and Date.now() read that clock too, so work the page slices by elapsed time does
//   not split by machine speed. Outside steps timers and clocks keep real time, so scenarios prepare the page as
//   a user would.
// - frame and idle callbacks the page requests are pending work: the page is not quiet until they have run.
// A step leaves nothing it scheduled behind; the harness fails the run on anything left.
// Block scope keeps these names out of the global scope that classic scripts share.
{
    const pending = new Map(), intervals = new Map(), keptIntervals = new Map(), stepTimeouts = new Map();
    const callbacks = new Set(), afterStep = [];
    const {
        setTimeout: schedule, clearTimeout: cancel, setInterval: repeat, clearInterval: stopRepeating,
        requestAnimationFrame: nextFrame, cancelAnimationFrame: cancelFrame,
        requestIdleCallback: whenIdle, cancelIdleCallback: cancelIdle,
    } = globalThis;
    const realNow = performance.now.bind(performance), realDateNow = Date.now;
    let heldId = 0, frameRequested = false, holding = false, stepClock = 0, stepEpoch = 0, activity = 0;
    const now = () => holding ? stepClock : realNow();
    performance.now = now;
    Date.now = () => holding ? Math.floor(stepEpoch + stepClock) : realDateNow();
    const source = () => new Error().stack.split('\\n').slice(3, 5).map(line => line.trim()).join(' <- ');
    const run = (callback, args) => {
        activity++;
        return typeof callback === 'function' ? callback(...args) : globalThis.eval(callback);
    };
    function runPending(filter) {
        let runs = 0;
        for (let first; ; first = undefined) {
            for (const entry of pending) if (filter(entry[1]) && (!first || entry[1].due < first[1].due)) first = entry;
            if (!first) return runs;
            if (++runs > 1000) throw new Error('Timeouts keep scheduling each other');
            cancel(first[0]);
            if (holding) stepClock = Math.max(stepClock, first[1].due);
            first[1].run();
        }
    }
    function requestFrame() {
        if (frameRequested) return;
        frameRequested = true;
        nextFrame(() => {
            frameRequested = false;
            runPending(timeout => timeout.short);
        });
    }
    globalThis.setTimeout = (callback, delay = 0, ...args) => {
        if (delay > 10_000) {
            if (!holding) return schedule(() => holding ? afterStep.push(() => run(callback, args)) : run(callback, args), delay);
            const id = schedule(() => { stepTimeouts.delete(id); run(callback, args); }, delay);
            stepTimeouts.set(id, \`timeout of \${delay} ms from \${source()}\`);
            return id;
        }
        const timeout = {
            due: now() + delay,
            short: delay < 16,
            run: () => { pending.delete(id); return run(callback, args); },
        };
        // Held timeouts take ids below zero, which no real timer uses. A real one that comes due during a step waits
        // for the harness, which runs it when the page is quiet.
        const id = timeout.short || holding ? --heldId : schedule(() => holding || timeout.run(), delay);
        pending.set(id, timeout);
        if (timeout.short) requestFrame();
        return id;
    };
    globalThis.setInterval = (callback, delay = 0, ...args) => {
        if (!holding) return repeat(() => holding || run(callback, args), delay);
        const id = --heldId;
        intervals.set(id, { tick: () => run(callback, args), delay, from: source() });
        return id;
    };
    // Timeouts and intervals share one id space, so either function clears both.
    globalThis.clearTimeout = globalThis.clearInterval = id => {
        pending.delete(id);
        stepTimeouts.delete(id);
        intervals.delete(id);
        stopRepeating(keptIntervals.get(id));
        keptIntervals.delete(id);
        cancel(id);
        stopRepeating(id);
    };
    globalThis.requestAnimationFrame = callback => {
        const id = nextFrame(time => { callbacks.delete(\`frame \${id}\`); run(callback, [time]); });
        callbacks.add(\`frame \${id}\`);
        return id;
    };
    globalThis.cancelAnimationFrame = id => { callbacks.delete(\`frame \${id}\`); cancelFrame(id); };
    globalThis.requestIdleCallback = (callback, options) => {
        const id = whenIdle(deadline => { callbacks.delete(\`idle \${id}\`); run(callback, [deadline]); }, options);
        callbacks.add(\`idle \${id}\`);
        return id;
    };
    globalThis.cancelIdleCallback = id => { callbacks.delete(\`idle \${id}\`); cancelIdle(id); };
    globalThis.__perfPage = {
        startStep() {
            stepClock = realNow();
            stepEpoch = realDateNow() - stepClock;
            holding = true;
        },
        /** Ends the step and returns what it left scheduled. Intervals it left keep running in real time. */
        endStep() {
            holding = false;
            const left = [...stepTimeouts.values()];
            for (const [id, interval] of intervals) {
                left.push(\`interval of \${interval.delay} ms from \${interval.from}\`);
                keptIntervals.set(id, repeat(() => holding || interval.tick(), interval.delay));
            }
            intervals.clear();
            stepTimeouts.clear();
            for (const deferred of afterStep.splice(0)) schedule(deferred);
            return left;
        },
        runPendingTimeouts: () => runPending(() => true),
        /** Ticks each interval the step started once; true when a tick cleared one or scheduled a timeout. */
        tickIntervals() {
            const before = \`\${intervals.size}:\${pending.size}\`;
            for (const [id, interval] of [...intervals]) if (intervals.has(id)) interval.tick();
            return \`\${intervals.size}:\${pending.size}\` !== before;
        },
        hasPendingCallbacks: () => callbacks.size > 0,
        /** Counts timer, interval and callback runs, and the host calls the host wrapper reports. */
        activity: () => activity,
        noteActivity() { activity++; },
    };
}
</script>
<script type="application/json" id="perf-data">${JSON.stringify(data).replace(/</g, '\\u003c')}</script>
<script type="module">
const data = JSON.parse(document.getElementById('perf-data').textContent);
// Host traffic as the native host sees it: the UTF-8 JSON of every command's arguments and result, with binary
// data counted by its bytes. The trace records every call in order for the backend replay; strings the host
// issued (session ids, revisions) become references to the result that issued them, including results that are
// JSON documents in binary form. Resource ids are small numbers, so only an \`open_*\` command's result, or a
// result's \`readerId\`, issues one, and only an argument's \`rid\` refers to one.
globalThis.__perfHost = {
    bytes: 0, recording: true, step: 'app/startup', calls: [], issued: new Map(),
    keep: () => {},
};
const utf8 = new TextEncoder();
function hostBytes(value) {
    let binary = 0;
    const text = JSON.stringify(value, (key, item) => {
        if (item instanceof ArrayBuffer || ArrayBuffer.isView(item)) {
            binary += item.byteLength;
            return null;
        }
        return item;
    });
    return (text === undefined ? 0 : utf8.encode(text).length) + binary;
}
const bytesOf = value => value instanceof ArrayBuffer ? new Uint8Array(value) : new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
const ISO_TIMESTAMP = /^\\d{4}-\\d{2}-\\d{2}T\\d{2}:\\d{2}:\\d{2}(?:\\.\\d+)?(?:Z|[+-]\\d{2}:\\d{2})$/;
const issuedToken = value => typeof value === 'string' && value.length >= 16 && /[0-9]/.test(value) && /[a-z]/i.test(value) && !ISO_TIMESTAMP.test(value);
function base64(bytes) {
    let text = '';
    for (let i = 0; i < bytes.length; i += 0x8000) text += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
    return btoa(text);
}
function traced(value, issued) {
    if (value instanceof ArrayBuffer || ArrayBuffer.isView(value)) return { $bytes: base64(bytesOf(value)) };
    return JSON.parse(JSON.stringify(value ?? {}, (key, item) => {
        if (item instanceof ArrayBuffer || ArrayBuffer.isView(item)) return Array.from(bytesOf(item));
        if (typeof item === 'number' && key !== 'rid') return item;
        return issued.has(item) ? { $result: issued.get(item) } : item;
    }));
}
const utf8Text = new TextDecoder();
function parsedResult(value) {
    if (!(value instanceof ArrayBuffer || ArrayBuffer.isView(value))) return value;
    try {
        return JSON.parse(utf8Text.decode(bytesOf(value)));
    } catch {
        return undefined;
    }
}
function rememberIssued(issued, index, value, opensResource, at = []) {
    const resourceId = typeof value === 'number' && (at.at(-1) === 'readerId' || (opensResource && !at.length));
    if ((issuedToken(value) || resourceId) && !issued.has(value)) issued.set(value, [index, at]);
    else if (value && typeof value === 'object' && !ArrayBuffer.isView(value) && !(value instanceof ArrayBuffer)) {
        for (const [key, item] of Object.entries(value)) rememberIssued(issued, index, item, opensResource, [...at, key]);
    }
}
const agentRun = {
    runId: 'run_perf_4c1e9a7b2d6f3058', events: [], projection: { foregroundInvocationIds: [], invocations: [], delegationEdges: [] },
    waiting: [], resources: new Map(), lastRid: 1_000_000, ended: false,
};
const agentRunEnded = new Promise(resolve => { agentRun.end = resolve; });
globalThis.__perfAgent = {
    event(type, payload = {}) {
        const seq = agentRun.events.length + 1;
        agentRun.events.push({ seq, id: \`agent-event-\${seq}\`, runId: agentRun.runId, timestamp: '2026-01-01T00:00:00Z', level: 'info', type, payload });
        if (['run_completed', 'run_partial_success', 'run_cancelled', 'run_failed'].includes(type)) {
            agentRun.ended = true;
            agentRun.end();
        }
        for (const wake of agentRun.waiting.splice(0)) wake();
    },
    project(projection) { agentRun.projection = projection; },
    push: update => agentRun.resources.forEach(resource => resource.channel?.onmessage(update)),
    subscribers: () => [...agentRun.resources.values()].filter(resource => resource.channel).length,
};
function readAgentRunEvents(dto) {
    const after = dto.afterSeq ?? 0, before = dto.beforeSeq ?? Infinity;
    const page = () => {
        const events = agentRun.events.filter(event => event.seq > after && event.seq < before);
        return {
            events: dto.beforeSeq == null ? events.slice(0, dto.limit) : events.slice(-dto.limit),
            ...(dto.includeTimelineProjection ? { timelineProjection: agentRun.projection } : {}),
        };
    };
    if (agentRun.ended || dto.beforeSeq != null || agentRun.events.length !== after) return page();
    return new Promise(resolve => agentRun.waiting.push(() => resolve(page())));
}
const { session, messages, runs } = data.assistant;
const stripPng = value => String(value ?? '').replace(/\.png$/i, '');

function buildCharacters(rawData) {
    const specs = [
        ['Review.png', rawData.reviewCard, rawData.chat.length - 1, 1767268800000],
        ['Ledger.png', rawData.ledgerCard, rawData.ledgerChat.length - 1, 1767355200000],
        ['Atlas.png', rawData.atlasCard, rawData.atlasChat.length - 1, 1767528000000],
    ];
    return specs.map(([avatar, cardJson, chatCount, dateAdded]) => {
        const parsed = JSON.parse(cardJson);
        const inner = parsed.data ?? parsed;
        return {
            avatar,
            name: inner.name ?? parsed.name ?? stripPng(avatar),
            description: inner.description ?? parsed.description ?? '',
            personality: inner.personality ?? parsed.personality ?? '',
            scenario: inner.scenario ?? parsed.scenario ?? '',
            first_mes: inner.first_mes ?? parsed.first_mes ?? '',
            mes_example: inner.mes_example ?? parsed.mes_example ?? '',
            tags: Array.isArray(inner.tags) ? inner.tags : [],
            extensions: inner.extensions ?? parsed.extensions ?? {},
            chat: parsed.chat ?? \`\${stripPng(avatar).toLowerCase()}-chat\`,
            chat_count: chatCount > 0 ? 1 : 0,
            date_added: dateAdded,
            json_data: cardJson,
        };
    });
}

function buildChatBucket(characterId, fileName, records, workspaceKeys) {
    const [header = {}, ...rawMessages] = records;
    const stableChatId = header?.chat_metadata?.integrity || \`\${characterId}/\${fileName}\`;
    const workspaceKey = workspaceKeys[stableChatId] || \`chat_\${stableChatId}\`;
    const floors = rawMessages.map((rec, index) => {
        const content = typeof rec.mes === 'string' ? rec.mes : '';
        const swipes = Array.isArray(rec.swipes) && rec.swipes.length > 0 ? rec.swipes.slice() : [content];
        const swipeId = Math.min(Math.max(0, Number(rec.swipe_id ?? 0)), swipes.length - 1);
        const isSystem = Boolean(rec.is_system);
        const role = rec.role || (isSystem ? 'system' : (rec.is_user ? 'user' : 'assistant'));
        const reasoning = typeof rec?.extra?.reasoning === 'string' && rec.extra.reasoning.trim()
            ? rec.extra.reasoning.trim()
            : undefined;
        return {
            id: \`\${stableChatId}:floor-\${index}\`,
            messageId: index,
            role,
            name: rec.name || (role === 'user' ? 'User' : characterId),
            content,
            ...(reasoning ? { reasoning } : {}),
            swipes,
            swipeId,
            swipeStateIds: swipes.map(() => null),
            swipeReasonings: swipes.map((_, idx) => (idx === swipeId ? (reasoning ?? null) : null)),
            sendDate: rec.send_date || '2026-01-01T12:00:00Z',
            isSystem,
            stateId: null,
        };
    });
    return { characterId, fileName, stableChatId, workspaceKey, chatRevision: 1, floors, nextFloorSeq: floors.length };
}

const characters = buildCharacters(data);
const chatBuckets = new Map([
    ['Review/review-chat.jsonl', buildChatBucket('Review', 'review-chat.jsonl', data.chat, data.workspaceKeys)],
    ['Ledger/ledger-chat.jsonl', buildChatBucket('Ledger', 'ledger-chat.jsonl', data.ledgerChat, data.workspaceKeys)],
    ['Atlas/atlas-chat.jsonl', buildChatBucket('Atlas', 'atlas-chat.jsonl', data.atlasChat, data.workspaceKeys)],
]);
const normalizeFileName = name => (String(name || '').endsWith('.jsonl') ? String(name) : \`\${name}.jsonl\`);
const findBucket = (characterId, fileName) => {
    const stem = stripPng(characterId);
    const key = \`\${stem}/\${normalizeFileName(fileName)}\`;
    return chatBuckets.get(key) ?? null;
};
const findBucketFromContext = ctx => {
    if (ctx?.chatRef?.kind === 'character') {
        const hit = findBucket(ctx.chatRef.characterId, ctx.chatRef.fileName);
        if (hit) return hit;
    }
    if (ctx?.stableChatId) {
        for (const bucket of chatBuckets.values()) {
            if (bucket.stableChatId === ctx.stableChatId) return bucket;
        }
    }
    return null;
};

const worldBooks = new Map();
{
    const loreEntries = Object.values(data.lore.entries).map(entry => ({
        bookName: 'Review lore',
        entryKey: String(entry.uid),
        uid: entry.uid,
        displayOrder: entry.displayIndex ?? entry.uid,
        comment: entry.comment ?? '',
        content: entry.content ?? '',
        contentSha256: '',
        tokenCount: Math.max(1, Math.ceil((entry.content ?? '').length / 3.5)),
        l0Line: (entry.comment || entry.key?.[0] || String(entry.uid)).slice(0, 80),
        l1Card: (entry.content ?? '').slice(0, 140),
        l1Source: 'auto',
        l1ContentSha256: '',
        disabled: Boolean(entry.disable),
        constant: Boolean(entry.constant),
        vectorized: false,
        selective: Boolean(entry.selective),
        selectiveLogic: 'AndAny',
        keys: Array.isArray(entry.key) ? entry.key.slice() : [],
        keysText: Array.isArray(entry.key) ? entry.key.join(', ') : '',
        secondaryKeys: Array.isArray(entry.keysecondary) ? entry.keysecondary.slice() : [],
        position: entry.position ?? 0,
        depth: 4,
        role: 0,
        outletName: '',
        probability: entry.probability ?? 100,
        useProbability: entry.useProbability !== false,
        ignoreBudget: false,
        excludeRecursion: false,
        preventRecursion: false,
        delayUntilRecursion: 0,
        inclusionGroup: '',
        groupOverride: false,
        groupWeight: 100,
        triggers: [],
        decorators: [],
        matchSourcesMask: 0,
        extraRawJson: '{}',
        updatedAtMs: 1767225600000,
    }));
    worldBooks.set('Review lore', {
        name: 'Review lore',
        displayName: 'Review lore',
        revision: 1,
        updatedAtMs: 1767225600000,
        entries: loreEntries,
    });
}

const presetsByType = {
    openai: new Map(Object.entries(data.presets).map(([name, body]) => [name, structuredClone(body)])),
};
const branchStatesByWorkspace = new Map();
const globalVariables = {};
const scopeVariables = new Map();
const mcpServers = data.mcpServers.map(item => ({
    id: item.id,
    displayName: item.displayName,
    endpoint: item.endpoint,
    state: item.state,
    toolPermissions: {},
    discoveredToolCount: 0,
}));
const llmConnections = data.llmConnections.map(item => ({
    id: item.id,
    displayName: item.displayName,
    description: item.description ?? '',
    chatCompletionSource: item.provider?.chatCompletionSource ?? 'custom',
    customApiFormat: item.provider?.customApiFormat ?? null,
}));
const agentSessions = [{ ...structuredClone(session), messageCount: messages.length }];
const agentRuns = runs.map(({ run }) => ({
    runId: run.id,
    profileId: run.profileId,
    status: run.status,
    createdAt: run.createdAt,
    generationType: 'session',
    summary: \`session · \${run.status}\`,
}));
let tauritavernSettings = {
    perf_profile: 'auto',
    chat_virtualization_enabled: true,
    cold_swipes_enabled: true,
    codemirror_editor_enabled: true,
    generation_notifications_enabled: true,
    allow_keys_exposure: false,
};

const activeStreams = new Map();
globalThis.__perfReply = null;
function openPerfStream(streamId) {
    const stream = {
        streamId,
        events: [],
        seq: 0,
        ended: false,
        waiters: [],
        wake() {
            for (const resolve of this.waiters.splice(0)) resolve();
        },
        emitChunk(delta) {
            if (this.ended) return;
            this.seq += 1;
            this.events.push({ seq: this.seq, type: 'chunk', data: \`data: \${JSON.stringify({ choices: [{ delta }] })}\` });
            this.wake();
        },
        finish() {
            if (this.ended) return;
            this.ended = true;
            this.seq += 1;
            this.events.push({ seq: this.seq, type: 'done' });
            this.wake();
        },
    };
    activeStreams.set(streamId, stream);
    globalThis.__perfReply = {
        streamId,
        push: text => stream.emitChunk({ content: text }),
        think: text => stream.emitChunk({ reasoning_content: text }),
        end: () => stream.finish(),
    };
    return stream;
}

function resolveScopeKey(ctx, option) {
    const scope = option?.scope ?? 'chat';
    if (scope === 'global') return 'global';
    if (scope === 'preset') return \`preset:\${ctx?.presetName ?? ''}\`;
    if (scope === 'character') return \`character:\${stripPng(ctx?.characterId ?? ctx?.characterName ?? '')}\`;
    if (scope === 'chat') return \`chat:\${ctx?.stableChatId ?? ''}\`;
    if (scope === 'message') return \`message:\${ctx?.stableChatId ?? ''}:\${option?.messageId ?? ctx?.messageId ?? 0}:\${option?.swipeId ?? ctx?.swipeId ?? 0}\`;
    if (scope === 'script') return \`script:\${option?.scriptScopeKind ?? 'global'}:\${option?.scriptOwnerId ?? ''}:\${option?.scriptId ?? ''}\`;
    return \`extension:\${option?.extensionId ?? ''}\`;
}

function getVarBucket(ctx, option) {
    const scope = option?.scope ?? 'chat';
    const scopeKey = resolveScopeKey(ctx, option);
    if (scope === 'global') return { scope, scopeKey, revision: 1, variables: globalVariables, stateId: null };
    if (!scopeVariables.has(scopeKey)) {
        scopeVariables.set(scopeKey, { scope, scopeKey, revision: 0, variables: {}, stateId: null });
    }
    return scopeVariables.get(scopeKey);
}

function serializeSettingsPayload() {
    const names = [...presetsByType.openai.keys()];
    const values = names.map(name => JSON.stringify(presetsByType.openai.get(name)));
    return {
        ...data.settings,
        openai_setting_names: names,
        openai_settings: values,
    };
}

function buildProvenance(dto) {
    const bucket = findBucketFromContext(dto);
    const historyTokens = bucket ? bucket.floors.reduce((sum, floor) => sum + Math.max(1, Math.ceil(floor.content.length / 4)), 0) : 0;
    const pieces = [
        { label: \`Preset · \${dto?.presetName || 'Default'}\`, segment: 'static_prefix', sourceKind: 'preset', tokens: 240, preview: 'System prompt prefix' },
        { label: \`Character · \${dto?.activeCharacterName || dto?.characterId || 'Review'}\`, segment: 'static_prefix', sourceKind: 'character', tokens: 120, preview: 'Character definition' },
        { label: \`Chat History (\${bucket?.floors.length ?? 0} floors)\`, segment: 'history', sourceKind: 'chat', tokens: historyTokens, preview: 'Active conversation history' },
        { label: 'WorldInfo · Review lore', segment: 'ephemeral_tail', sourceKind: 'worldinfo_l1', tokens: 96, preview: 'Matched world info entries' },
    ];
    return { totalTokens: pieces.reduce((sum, item) => sum + item.tokens, 0), pieces };
}

const nativeHandlers = {
    wait_for_backend_ready: () => null,
    get_window_snapshot: () => null,
    set_window_backdrop: () => null,
    register_agent_extension_tool: () => null,
    unregister_agent_extension_tool: () => true,
    set_agent_extension_tool_enabled: () => null,
    resolve_agent_extension_tool_call: () => true,
    check_for_update: ({ channel }) => ({ has_update: false, current_version: '2.5.1', channel, release_token: null, latest_release: null }),
    count_openai_tokens_batch: ({ dto }) => ({ token_counts: dto.requests.map(request => Math.ceil(JSON.stringify(request.messages).length / 4)), fallback: false }),
    get_all_characters: () => characters,
    list_chat_summaries({ characterFilter }) {
        const stem = stripPng(characterFilter || '');
        const rows = [];
        for (const bucket of chatBuckets.values()) {
            if (stem && bucket.characterId !== stem) continue;
            const last = bucket.floors.at(-1);
            rows.push({
                file_name: bucket.fileName,
                chat_id: bucket.stableChatId,
                preview: (last?.content ?? '').slice(0, 120),
                message_count: bucket.floors.length,
                date: 1767268800000,
            });
        }
        return rows;
    },
    read_chat_tail_window({ target, maxLines = 200, allowNotFound = false }) {
        const bucket = findBucket(target?.characterId, target?.fileName);
        if (!bucket) {
            if (!allowNotFound) throw new Error(\`Chat not found: \${target?.characterId}/\${target?.fileName}\`);
            return {
                fileName: target?.fileName ?? '',
                stableChatId: \`\${target?.characterId ?? ''}/\${target?.fileName ?? ''}\`,
                workspaceKey: 'chat_empty_00000000',
                chatRevision: 0,
                totalMessages: 0,
                startIndex: 0,
                hasMoreBefore: false,
                activeStateId: null,
                messages: [],
            };
        }
        const totalMessages = bucket.floors.length;
        const startIndex = Math.max(0, totalMessages - maxLines);
        return {
            fileName: bucket.fileName,
            stableChatId: bucket.stableChatId,
            workspaceKey: bucket.workspaceKey,
            chatRevision: bucket.chatRevision,
            totalMessages,
            startIndex,
            hasMoreBefore: startIndex > 0,
            activeStateId: null,
            messages: bucket.floors.slice(startIndex),
        };
    },
    create_character_chat({ dto }) {
        const stem = stripPng(dto.characterId);
        const fileName = normalizeFileName(dto.fileName);
        const stableChatId = \`perf-chat-\${stem.toLowerCase()}-\${chatBuckets.size + 1}\`;
        const workspaceKey = \`chat_perf_\${String(chatBuckets.size + 1).padStart(10, '0')}\`;
        const floors = dto.firstMes ? [{
            id: \`\${stableChatId}:floor-0\`, messageId: 0, role: 'assistant', name: dto.characterName || stem,
            content: dto.firstMes, swipes: [dto.firstMes], swipeId: 0, swipeStateIds: [null], swipeReasonings: [null],
            sendDate: '2026-01-01 12:00', isSystem: false, stateId: null,
        }] : [];
        chatBuckets.set(\`\${stem}/\${fileName}\`, { characterId: stem, fileName, stableChatId, workspaceKey, chatRevision: 1, floors, nextFloorSeq: floors.length });
        return { fileName, stableChatId, workspaceKey, messageCount: floors.length };
    },
    fork_character_chat_branch({ dto }) {
        const source = findBucket(dto.characterId, dto.sourceFileName);
        if (!source) throw new Error(\`Source chat not found: \${dto.characterId}/\${dto.sourceFileName}\`);
        const fileName = normalizeFileName(dto.targetFileName);
        const stableChatId = \`perf-fork-\${chatBuckets.size + 1}\`;
        const workspaceKey = \`chat_fork_\${String(chatBuckets.size + 1).padStart(10, '0')}\`;
        const floors = structuredClone(source.floors.slice(0, dto.upToMessageIndex + 1));
        chatBuckets.set(\`\${source.characterId}/\${fileName}\`, { characterId: source.characterId, fileName, stableChatId, workspaceKey, chatRevision: 1, floors, nextFloorSeq: floors.length });
        return { fileName, stableChatId, workspaceKey, messageCount: floors.length, activeStateId: null, forkedStateCount: 0 };
    },
    start_compiled_chat_completion_stream({ streamId, dto }) {
        openPerfStream(streamId);
        return {
            streamId,
            effectiveStateId: null,
            nextVariables: {},
            committedScopes: [],
            provenance: buildProvenance(dto),
        };
    },
    read_generation_stream({ streamId, afterSeq = 0 }) {
        const stream = activeStreams.get(streamId);
        if (!stream) return { status: 'done', events: [] };
        const readPending = () => {
            const events = stream.events.filter(event => event.seq > afterSeq);
            return { status: stream.ended ? 'done' : 'running', events };
        };
        const immediate = readPending();
        if (immediate.events.length > 0 || stream.ended) return immediate;
        return new Promise(resolve => stream.waiters.push(() => resolve(readPending())));
    },
    close_generation_stream({ streamId }) {
        const stream = activeStreams.get(streamId);
        if (stream) {
            stream.ended = true;
            stream.wake();
            activeStreams.delete(streamId);
        }
        if (globalThis.__perfReply?.streamId === streamId) globalThis.__perfReply = null;
        return true;
    },
    cancel_generation({ requestId }) {
        const stream = activeStreams.get(requestId);
        if (stream) {
            stream.ended = true;
            stream.wake();
            activeStreams.delete(requestId);
        }
        return true;
    },
    commit_native_generation_message({ dto }) {
        const bucket = findBucket(dto.characterId, dto.fileName);
        if (!bucket) throw new Error(\`Chat not found for commit: \${dto.characterId}/\${dto.fileName}\`);
        const reasoning = typeof dto.reasoning === 'string' && dto.reasoning.trim() ? dto.reasoning.trim() : undefined;
        let messageId = bucket.floors.length;
        let swipeId = 0;
        if (dto.mode === 'chat') {
            bucket.floors.push({
                id: \`\${bucket.stableChatId}:floor-\${bucket.nextFloorSeq++}\`,
                messageId,
                role: 'assistant',
                name: dto.name || bucket.characterId,
                content: dto.content,
                ...(reasoning ? { reasoning } : {}),
                swipes: [dto.content],
                swipeId: 0,
                swipeStateIds: [dto.stateId ?? null],
                swipeReasonings: [reasoning ?? null],
                sendDate: dto.sendDate || '2026-01-01 12:00',
                isSystem: false,
                stateId: dto.stateId ?? null,
            });
        } else {
            messageId = dto.targetMessageId ?? (bucket.floors.length - 1);
            const floor = bucket.floors[messageId];
            if (!floor) throw new Error(\`Floor not found: \${messageId}\`);
            if (dto.mode === 'continue') {
                floor.content += dto.content;
                floor.swipes[floor.swipeId] = floor.content;
                swipeId = floor.swipeId;
            } else {
                floor.swipes.push(dto.content);
                swipeId = floor.swipes.length - 1;
                floor.swipeId = swipeId;
                floor.content = dto.content;
                floor.swipeStateIds.push(dto.stateId ?? null);
                floor.swipeReasonings.push(reasoning ?? null);
            }
            if (reasoning) floor.reasoning = reasoning;
        }
        bucket.chatRevision += 1;
        return { messageId, swipeId, stateId: dto.stateId ?? null, nextVariables: {}, committedScopes: [] };
    },
    chat_state_handle({ request }) {
        if (request?.action === 'list_states') return branchStatesByWorkspace.get(request.workspaceKey) ?? [];
        if (request?.action === 'commit_state') {
            const list = branchStatesByWorkspace.get(request.workspaceKey) ?? [];
            const node = {
                stateId: \`st_perf_\${list.length + 1}\`,
                parentStateId: request.parentStateId ?? null,
                runId: request.runId ?? null,
                createdAtMs: 1767225600000,
                variables: request.variables ?? {},
                sceneWorkingSet: request.sceneWorkingSet ?? {},
            };
            list.push(node);
            branchStatesByWorkspace.set(request.workspaceKey, list);
            return node;
        }
        if (request?.action === 'get_global_variables') return globalVariables;
        if (request?.action === 'set_global_variables') {
            for (const key of Object.keys(globalVariables)) delete globalVariables[key];
            Object.assign(globalVariables, request.variables ?? {});
            return globalVariables;
        }
        throw new Error(\`Unsupported perf chat_state_handle action: \${request?.action}\`);
    },
    tavern_helper_handle({ request }) {
        const action = request?.action;
        if (action === 'get_variables') return getVarBucket(request.context, request.option);
        if (action === 'replace_variables') {
            const bucket = getVarBucket(request.context, request.option);
            bucket.variables = structuredClone(request.variables ?? {});
            bucket.revision += 1;
            return bucket;
        }
        if (action === 'insert_or_assign_variables') {
            const bucket = getVarBucket(request.context, request.option);
            Object.assign(bucket.variables, structuredClone(request.variables ?? {}));
            bucket.revision += 1;
            return bucket;
        }
        if (action === 'delete_variable') {
            const bucket = getVarBucket(request.context, request.option);
            delete bucket.variables[request.path];
            bucket.revision += 1;
            return bucket;
        }
        if (action === 'list_active_scripts' || action === 'list_scope_scripts') return [];
        if (action === 'create_chat_messages') {
            const bucket = findBucketFromContext(request.context);
            if (!bucket) throw new Error('Chat not found for create_chat_messages');
            const created = [];
            for (const item of request.messages ?? []) {
                const messageId = bucket.floors.length;
                const role = item.role || 'user';
                const floor = {
                    id: \`\${bucket.stableChatId}:floor-\${bucket.nextFloorSeq++}\`,
                    messageId,
                    role,
                    name: item.name || (role === 'user' ? 'User' : bucket.characterId),
                    content: item.message ?? '',
                    swipes: [item.message ?? ''],
                    swipeId: 0,
                    swipeStateIds: [null],
                    swipeReasonings: [null],
                    sendDate: '2026-01-01 12:00',
                    isSystem: role === 'system',
                    stateId: null,
                };
                bucket.floors.push(floor);
                created.push({ messageId, role, name: floor.name, message: floor.content });
            }
            bucket.chatRevision += 1;
            return created;
        }
        if (action === 'set_chat_messages') {
            const bucket = findBucketFromContext(request.context);
            if (!bucket) throw new Error('Chat not found for set_chat_messages');
            const updated = [];
            for (const patch of request.messages ?? []) {
                const floor = bucket.floors[patch.messageId];
                if (!floor) continue;
                if (typeof patch.message === 'string') floor.content = patch.message;
                if (Array.isArray(patch.swipes)) floor.swipes = patch.swipes.slice();
                if (typeof patch.swipeId === 'number') floor.swipeId = patch.swipeId;
                updated.push({ messageId: floor.messageId, message: floor.content });
            }
            bucket.chatRevision += 1;
            return updated;
        }
        if (action === 'delete_chat_messages') {
            const bucket = findBucketFromContext(request.context);
            if (!bucket) return { deleted: 0 };
            const ids = new Set(request.ids ?? []);
            const before = bucket.floors.length;
            bucket.floors = bucket.floors.filter(f => !ids.has(f.messageId)).map((f, idx) => ({ ...f, messageId: idx }));
            bucket.chatRevision += 1;
            return { deleted: before - bucket.floors.length };
        }
        if (action === 'get_chat_messages') {
            const bucket = findBucketFromContext(request.context);
            return bucket ? bucket.floors.map(f => ({ messageId: f.messageId, role: f.role, name: f.name, message: f.content })) : [];
        }
        if (action === 'get_last_message_id') {
            const bucket = findBucketFromContext(request.context);
            return { lastMessageId: bucket ? bucket.floors.length - 1 : -1 };
        }
        if (action === 'get_tavern_regexes') return [];
        if (action === 'format_as_tavern_regexed_string') return { text: request.request?.text ?? '' };
        if (action === 'substitute_params') {
            const text = String(request.text ?? '')
                .replaceAll('{{char}}', request.context?.characterName ?? 'Review')
                .replaceAll('{{user}}', request.context?.userName ?? 'User');
            return { text };
        }
        if (action === 'trigger_slash') {
            return { pipe: String(request.command ?? ''), echoes: [String(request.command ?? '')], mutatedChat: false, mutatedVariables: false, mutatedWorldInfo: false, triggerRequested: false };
        }
        if (action === 'stop_generation_by_id' || action === 'stop_all_generation') return { stoppedIds: [] };
        throw new Error(\`Unsupported perf tavern_helper_handle action: \${action}\`);
    },
    world_info_engine_handle({ request }) {
        const action = request?.action;
        if (action === 'list_books') {
            return [...worldBooks.values()].map(book => ({
                name: book.name, displayName: book.displayName, entryCount: book.entries.length,
                revision: book.revision, updatedAtMs: book.updatedAtMs,
            }));
        }
        if (action === 'list_entries') return worldBooks.get(request.bookName)?.entries ?? [];
        if (action === 'get_entry') return worldBooks.get(request.bookName)?.entries.find(e => e.uid === request.uid) ?? null;
        if (action === 'upsert_entry') {
            const book = worldBooks.get(request.bookName);
            if (!book) throw new Error(\`World book not found: \${request.bookName}\`);
            const saved = structuredClone(request.entry);
            const idx = book.entries.findIndex(e => e.uid === saved.uid);
            if (idx >= 0) book.entries[idx] = saved;
            else book.entries.push(saved);
            book.revision += 1;
            return saved;
        }
        if (action === 'delete_entries') {
            const book = worldBooks.get(request.bookName);
            if (!book) return 0;
            const ids = new Set(request.uids ?? []);
            const before = book.entries.length;
            book.entries = book.entries.filter(e => !ids.has(e.uid));
            book.revision += 1;
            return before - book.entries.length;
        }
        if (action === 'search') {
            const needle = String(request.query ?? '').trim().toLowerCase();
            const targetBooks = Array.isArray(request.books) && request.books.length > 0 ? request.books : [...worldBooks.keys()];
            const hits = [];
            for (const bookName of targetBooks) {
                const book = worldBooks.get(bookName);
                if (!book) continue;
                for (const entry of book.entries) {
                    if (entry.disabled) continue;
                    const hay = \`\${entry.comment} \${entry.keys.join(' ')} \${entry.content}\`.toLowerCase();
                    if (!needle || hay.includes(needle)) {
                        hits.push({
                            ref: \`worldinfo:\${bookName}#\${entry.uid}\`,
                            book: bookName,
                            uid: entry.uid,
                            comment: entry.comment,
                            keys: entry.keys,
                            score: entry.comment.toLowerCase().includes(needle) ? 0.95 : 0.75,
                            sources: ['keyword', 'fts5'],
                            l1Card: entry.l1Card,
                            tokenCount: entry.tokenCount,
                        });
                    }
                }
            }
            return hits.slice(0, request.topK ?? 12);
        }
        if (action === 'sync_book_graph' || action === 'sync_book_vectors') return { synced: true };
        throw new Error(\`Unsupported perf world_info_engine_handle action: \${action}\`);
    },
    get_sillytavern_settings: () => serializeSettingsPayload(),
    save_preset({ dto }) {
        const parsed = typeof dto.preset_json === 'string' ? JSON.parse(dto.preset_json) : dto.preset_json;
        presetsByType.openai.set(dto.name, parsed);
        return { name: dto.name };
    },
    delete_preset({ dto }) {
        presetsByType.openai.delete(dto.name);
        return null;
    },
    prompt_template_handle({ request }) {
        if (request?.action === 'preview_template') {
            const tpl = String(request.request?.template ?? '');
            const charName = request.request?.characterName || 'Review';
            const rendered = tpl
                .replaceAll('{{char}}', charName)
                .replaceAll('{{user}}', 'User')
                .replace(/<%[=-]?[\s\S]*?%>/g, 'steady');
            return { rendered, durationMs: 1, errors: [], injects: [], mutations: [] };
        }
        throw new Error(\`Unsupported perf prompt_template_handle action: \${request?.action}\`);
    },
    compile_chat_context_preview({ dto }) {
        const provenance = buildProvenance(dto);
        return {
            requestReadable: provenance.pieces.map(p => \`[\${p.segment}] \${p.label} (\${p.tokens} tok)\`).join('\\n'),
            view: { request: { messages: [] } },
            provenance: { ...provenance, templateTrace: { errors: [], mutations: [] }, worldInfoTrace: { diagnostics: [] } },
        };
    },
    agent_session_handle({ request }) {
        if (request?.action === 'load_profile') return { profile: null };
        if (request?.action === 'list') return { sessions: agentSessions, activeRuns: [] };
        if (request?.action === 'create') {
            const created = { id: \`session_perf_new_\${agentSessions.length + 1}\`, createdAt: '2026-01-03T12:20:00Z', title: 'Perf Session', lastUsedAt: '2026-01-03T12:20:00Z', messageCount: 0 };
            agentSessions.unshift(created);
            return { session: created };
        }
        if (request?.action === 'read') {
            const dto = request.dto;
            const limit = dto.limit ?? 50;
            const page = messages.filter(message => message.seq < (dto.beforeSeq ?? Infinity)).slice(-limit - 1);
            const more = page.length > limit;
            return { session, messages: more ? page.slice(1) : page, lastSeq: messages.length, nextBeforeSeq: more ? page[1].seq : null, activeRun: null };
        }
        throw new Error(\`Unsupported perf agent_session_handle action: \${request?.action}\`);
    },
    agent_profile_handle({ request }) {
        if (request?.action === 'list_profiles') return { profiles: data.agentProfiles, issues: [] };
        if (request?.action === 'list_tools') return { tools: [], diagnostics: [] };
        if (request?.action === 'load_profile') return { profile: { id: request.dto.profileId } };
        throw new Error(\`Unsupported perf agent_profile_handle action: \${request?.action}\`);
    },
    agent_run_handle({ request }) {
        if (request?.action === 'list_runs') {
            const limit = request.dto?.limit ?? 25;
            return { runs: agentRuns.slice(0, limit) };
        }
        if (request?.action === 'read_events') {
            const dto = request.dto;
            if (dto.runId === agentRun.runId) return readAgentRunEvents(dto);
            const events = runs.find(({ run }) => run.id === dto.runId).events
                .filter(event => event.seq > (dto.afterSeq ?? 0) && event.seq < (dto.beforeSeq ?? Infinity));
            return { events: dto.beforeSeq == null ? events.slice(0, dto.limit) : events.slice(-dto.limit) };
        }
        if (request?.action === 'start_run') {
            const dto = request.dto;
            globalThis.__perfAgent.event('run_created');
            return { runId: agentRun.runId, workspaceId: 'workspace_perf', stableChatId: dto.stableChatId, generationType: dto.generationType, status: 'running' };
        }
        if (request?.action === 'finish_run_presentation') return null;
        throw new Error(\`Unsupported perf agent_run_handle action: \${request?.action}\`);
    },
    mcp_handle({ request }) {
        if (request?.action === 'list_servers') return { servers: mcpServers, issues: [] };
        if (request?.action === 'set_server_state') {
            const target = mcpServers.find(s => s.id === request.dto?.registrationId);
            if (!target) throw new Error(\`MCP server not found: \${request.dto?.registrationId}\`);
            target.state = request.dto.state;
            return target;
        }
        throw new Error(\`Unsupported perf mcp_handle action: \${request?.action}\`);
    },
    llm_connection_handle({ request }) {
        if (request?.action === 'list') return { connections: llmConnections };
        throw new Error(\`Unsupported perf llm_connection_handle action: \${request?.action}\`);
    },
    sync_handle({ request }) {
        if (request?.action === 'lan_get_status') {
            return { running: false, device_name: 'TauriTavern Perf', address: '127.0.0.1', port: 18443, sync_mode: 'manual' };
        }
        if (request?.action === 'lan_list_devices') return [];
        if (request?.action === 'tt_list_servers') return [];
        throw new Error(\`Unsupported perf sync_handle action: \${request?.action}\`);
    },
    get_tauritavern_settings: () => tauritavernSettings,
    update_tauritavern_settings({ dto }) {
        tauritavernSettings = { ...tauritavernSettings, ...dto };
        return tauritavernSettings;
    },
    open_agent_run_live_projection() {
        const rid = ++agentRun.lastRid;
        agentRun.resources.set(rid, { channel: null, close: null });
        return rid;
    },
    stream_agent_run_live_projection({ rid, channel }) {
        const resource = agentRun.resources.get(rid);
        channel.onmessage({ type: 'snapshot', calls: [], responses: [] });
        resource.channel = channel;
        return new Promise(resolve => {
            resource.close = resolve;
            agentRunEnded.then(resolve);
        }).then(() => {
            resource.channel = null;
            return null;
        });
    },
    'plugin:resources|close'(args) {
        const resource = agentRun.resources.get(args.rid);
        if (!resource) return null;
        agentRun.resources.delete(args.rid);
        resource.close?.();
        return null;
    },
};

class PerfChannel {
    constructor(onmessage) {
        this.onmessage = typeof onmessage === 'function' ? onmessage : () => {};
    }
    toJSON() {
        return { __perfChannel: true };
    }
}

const rawInvoke = async (command, args = {}) => {
    if (!Object.hasOwn(nativeHandlers, command)) {
        throw new Error(\`Unhandled perf host command: \${command}\`);
    }
    const result = await nativeHandlers[command](args);
    return result instanceof Uint8Array ? result.slice() : structuredClone(result);
};

const recordedInvoke = async (command, args, options) => {
    const host = globalThis.__perfHost;
    globalThis.__perfPage.noteActivity();
    if (!host.recording) return rawInvoke(command, args);
    host.bytes += hostBytes(args);
    const index = host.calls.length;
    host.calls.push({ step: host.step, command, args: traced(args, host.issued), headers: traced(options?.headers, host.issued) });
    let result;
    try {
        result = await rawInvoke(command, args);
    } catch (error) {
        host.calls[index].rejected = error instanceof Error ? error.message : JSON.stringify(error);
        throw error;
    }
    host.bytes += hostBytes(result);
    rememberIssued(host.issued, index, parsedResult(result), command.startsWith('open_'));
    return result;
};

let callbackSeq = 0;
window.__TAURI__ = {
    core: {
        invoke: recordedInvoke,
        Channel: PerfChannel,
        convertFileSrc: filePath => String(filePath ?? ''),
    },
    event: {
        listen: async () => () => {},
    },
    window: {
        getCurrentWindow: () => ({ label: 'main', listen: async () => () => {} }),
    },
};
window.__TAURI_INTERNALS__ = {
    invoke: recordedInvoke,
    transformCallback: () => ++callbackSeq,
    metadata: {
        currentWindow: { label: 'main' },
        currentWebview: { label: 'main', windowLabel: 'main' },
    },
};
window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener: () => {},
};
</script>`;
}

// What the native host serves from the user's data directory; this dataset has none of it.
const USER_DATA = /^\/(?:thumbnail$|backgrounds\/|css\/user\.css$)/;
const EMPTY_PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=', 'base64');

async function serve() {
    const rawIndex = await readFile(path.join(frontendRoot, 'index.html'), 'utf8');
    const index = rawIndex.includes(NATIVE_SHELL_ENTRY)
        ? rawIndex.replace(NATIVE_SHELL_ENTRY, `${bootstrap()}\n${NATIVE_SHELL_ENTRY}`)
        : rawIndex.replace('</head>', `${bootstrap()}\n</head>`);
    async function resource(pathname) {
        if (pathname === '/') return { type: 'text/html', body: index };
        if (USER_DATA.test(pathname)) return pathname.endsWith('.css') ? { type: 'text/css', body: '' } : { type: 'image/png', body: EMPTY_PNG };
        const file = frontendFile(pathname);
        if (!file) throw new Error(`No frontend file at ${pathname}`);
        return { type: CONTENT_TYPES[path.extname(file)] ?? 'application/octet-stream', body: await readFile(file) };
    }
    const server = createServer(async (request, response) => {
        try {
            const { type, body } = await resource(new URL(request.url, 'http://localhost').pathname);
            response.writeHead(200, { 'content-type': type });
            response.end(body);
        } catch {
            response.writeHead(404);
            response.end();
        }
    });
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    return server;
}

// The engine fires these on its own schedule, so their count follows scheduling rather than the page's work:
// slotchange is coalesced per microtask checkpoint; document and resource lifecycle events follow loading;
// content visibility and scroll end follow rendering updates; boundary and legacy focus events follow hit
// testing and focus fixup under a still pointer.
const SCHEDULED_EVENTS = new Set([
    'slotchange',
    'load', 'readystatechange', 'DOMContentLoaded', 'pageshow',
    'contentvisibilityautostatechange', 'scrollend',
    'mouseover', 'mouseout', 'mouseenter', 'mouseleave', 'pointerover', 'pointerout', 'pointerenter', 'pointerleave',
    'DOMFocusIn', 'DOMFocusOut',
]);

/** Engine work inside a trace, taken from the renderer's main thread. */
function countEngineWork(events) {
    const threads = new Map();
    for (const event of events) {
        if (event.ph === 'M' && event.name === 'thread_name' && event.args.name === 'CrRendererMain') threads.set(`${event.pid}:${event.tid}`, 0);
    }
    for (const event of events) {
        const thread = `${event.pid}:${event.tid}`;
        if (threads.has(thread)) threads.set(thread, threads.get(thread) + 1);
    }
    const main = [...threads].sort((a, b) => b[1] - a[1])[0][0];
    // Work shorter than a microsecond is recorded as an instant event, without a duration.
    const work = events.filter(event => (event.ph === 'X' || event.ph === 'I') && `${event.pid}:${event.tid}` === main)
        .sort((a, b) => a.ts - b.ts);
    const counters = {
        eventDispatches: 0, styleRecalcs: 0, forcedStyleRecalcs: 0, elementsRestyled: 0,
        layouts: 0, forcedLayouts: 0, layoutObjectsLaidOut: 0, frames: 0, compositorUpdates: 0,
    };
    // A frame counts when it renders style or layout work; idle repaints such as a blinking caret do not.
    let rendering = false, counted = false;
    for (const event of work) {
        const forced = Boolean(event.args?.beginData?.stackTrace);
        switch (event.name) {
            case 'EventDispatch':
                counters.eventDispatches += !SCHEDULED_EVENTS.has(event.args?.data?.type);
                break;
            case 'UpdateLayoutTree':
                counters.styleRecalcs++;
                counters.forcedStyleRecalcs += forced;
                counters.elementsRestyled += event.args?.elementCount ?? 0;
                rendering = true;
                break;
            case 'Layout':
                counters.layouts++;
                counters.forcedLayouts += forced;
                counters.layoutObjectsLaidOut += event.args?.beginData?.dirtyObjects ?? 0;
                rendering = true;
                break;
            case 'PrePaint':
                counted = rendering;
                rendering = false;
                counters.frames += counted;
                break;
            case 'Layerize':
                counters.compositorUpdates += counted;
                break;
        }
    }
    return counters;
}

/**
 * Opens the frontend and returns the scenario API. `measure(name, ...inputs)` runs the inputs in order and
 * settles the page after each one, so the machine's speed never decides which work shares a frame. It
 * records the engine work and host traffic they caused plus the page's size afterwards. With `allocations`, it
 * records only the bytes JavaScript allocated: sampling every allocation slows the page and would change how
 * the engine work splits into frames. `frame()` lets one frame render between inputs.
 */
async function openFrontend({ allocations = false } = {}) {
    const quietWithinMs = allocations ? 30_000 : 5000;
    const server = await serve();
    // Animations, including smooth scrolling, would make frame counts follow elapsed time instead of work. The page
    // also asks for reduced motion, below.
    const args = ['--disable-smooth-scrolling'];
    // Background compilation would let machine speed decide which allocations optimized code removes.
    if (allocations) args.push('--js-flags=--single-threaded');
    // On Linux, headless Chromium hints web fonts in full by default and rounds their glyph advances to whole
    // pixels, so text wraps differently from macOS; without hinting the advances are the unrounded ones.
    if (process.platform === 'linux') args.push('--font-render-hinting=none');
    // On Linux the harness also issues every frame, which headless Chromium on macOS cannot do. Outside steps a
    // frame comes every 16 ms, as on the engine's own clock; during a step only once the page is quiet, so real
    // time never decides whether work lands before or after a frame.
    const harnessFrames = process.platform === 'linux';
    if (harnessFrames) args.push('--deterministic-mode');
    const executablePath = process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH || undefined;
    const browser = await chromium.launch({ executablePath, args });
    // The page takes its language and time zone from the machine otherwise, and the UI translates and formats
    // dates by them.
    const page = await browser.newPage({
        viewport: { width: 1280, height: 800 }, locale: 'en-US', timezoneId: 'UTC', reducedMotion: 'reduce',
    });
    const cdp = await page.context().newCDPSession(page);
    await cdp.send('Performance.enable');
    let frameQueue = Promise.resolve(), measuring = false, open = true;
    /** Issues one frame; resolves whether it drew anything. */
    const issueFrame = () => (frameQueue = frameQueue.then(async () =>
        (await cdp.send('HeadlessExperimental.beginFrame', { interval: 1000 / 60 })).hasDamage));
    const realTimeFrames = harnessFrames && (async () => {
        while (open) {
            if (!measuring) await issueFrame();
            await new Promise(resolve => setTimeout(resolve, 16));
        }
    })();
    async function close() {
        open = false;
        await realTimeFrames;
        await browser.close();
        server.close();
    }
    const problems = [];
    page.on('pageerror', error => problems.push(`Page error: ${error.message}`));
    let consoleMessages = 0;
    page.on('console', message => {
        consoleMessages++;
        if (message.type() === 'error') problems.push(`Console error: ${message.text()}`);
    });
    page.on('response', response => { if (response.status() >= 400) problems.push(`HTTP ${response.status()} ${new URL(response.url()).pathname}`); });
    const results = {};
    let requests = 0;
    page.on('request', () => requests++);
    // During a step, network responses are held like longer timeouts: settle() lets them through one at a time.
    let holding = false;
    const held = [];
    await page.route('**/*', route => holding ? held.push(route) : route.continue());
    async function startStep() {
        holding = true;
        await page.evaluate(() => globalThis.__perfPage.startStep());
    }
    async function endStep(name) {
        holding = false;
        const left = await page.evaluate(() => globalThis.__perfPage.endStep());
        if (left.length > 0) problems.push(`${name} left work scheduled after it ended: ${left.join('; ')}`);
    }

    // Waits until the main thread has idled for three frame intervals with no frame or idle callback pending; a
    // pending callback waits for a frame, which the harness issues when it issues frames. Idleness is read from
    // outside the page, so waiting adds no page work. Resolves whether the page worked while it waited.
    async function quiet() {
        const busy = async () => (await cdp.send('Performance.getMetrics')).metrics.find(metric => metric.name === 'TaskDuration').value;
        const deadline = Date.now() + quietWithinMs;
        let worked = false;
        for (let idle = 0, last = await busy(); idle < 50;) {
            if (Date.now() > deadline) throw new Error(`The page did not go quiet within ${quietWithinMs / 1000} s`);
            await new Promise(resolve => setTimeout(resolve, 10));
            const now = await busy();
            if (now - last >= 0.001) worked = true;
            idle = now - last < 0.001 ? idle + 10 : 0;
            last = now;
            if (idle >= 50 && await page.evaluate(() => globalThis.__perfPage.hasPendingCallbacks())) {
                idle = 0;
                if (harnessFrames) await issueFrame();
            }
        }
        return worked;
    }

    // Once the page is quiet, runs the held timeouts, ticks the step's intervals once, lets one held response
    // through, or issues a frame, and repeats until nothing is held and nothing has run since a frame that drew
    // nothing. Holding them means no work arrives after the page looks quiet; timers outside steps keep real time,
    // so their work can land while the page goes quiet and needs a frame of its own.
    async function settle() {
        for (let ticks = 0, frames = 0, drawn = true; ;) {
            const worked = await quiet();
            if (await page.evaluate(() => globalThis.__perfPage.runPendingTimeouts()) > 0) {
                drawn = true;
                continue;
            }
            if (await page.evaluate(() => globalThis.__perfPage.tickIntervals())) {
                if (++ticks > 1000) throw new Error('Intervals keep producing work');
                drawn = true;
                continue;
            }
            const route = held.shift();
            if (route) {
                await route.continue();
                await (await route.request().response())?.finished();
                drawn = true;
                continue;
            }
            if (!harnessFrames || !(drawn || worked)) return;
            if (++frames > 1000) throw new Error('Frames keep drawing');
            drawn = await issueFrame();
        }
    }

    /** One frame between inputs, as a typist's keys render one by one; harness frames come once the page is quiet. */
    async function frame() {
        if (!harnessFrames) return page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => setTimeout(resolve))));
        await quiet();
        await issueFrame();
    }

    async function trace(step) {
        const events = [];
        const collect = ({ value }) => events.push(...value);
        cdp.on('Tracing.dataCollected', collect);
        await cdp.send('Tracing.start', {
            transferMode: 'ReportEvents',
            traceConfig: { includedCategories: ['devtools.timeline', 'disabled-by-default-devtools.timeline', 'disabled-by-default-devtools.timeline.stack'] },
        });
        await step();
        const complete = new Promise(resolve => cdp.once('Tracing.tracingComplete', resolve));
        await cdp.send('Tracing.end');
        await complete;
        cdp.off('Tracing.dataCollected', collect);
        return countEngineWork(events);
    }

    // Measured after a forced layout and a collection, so the layout tree is complete and only retained
    // listeners and nodes count.
    async function pageSize() {
        const dom = await page.evaluate(() => {
            const rendered = [...document.querySelectorAll('*')].filter(element => element.getClientRects().length > 0);
            return {
                elements: document.getElementsByTagName('*').length,
                scrollContainers: rendered.filter(element => {
                    const style = getComputedStyle(element);
                    return /auto|scroll/.test(`${style.overflowX} ${style.overflowY}`);
                }).length,
            };
        });
        await cdp.send('HeapProfiler.collectGarbage');
        const { metrics } = await cdp.send('Performance.getMetrics');
        const metric = name => metrics.find(entry => entry.name === name).value;
        return { ...dom, liveNodes: metric('Nodes'), layoutObjects: metric('LayoutObjects'), eventListeners: metric('JSEventListeners') };
    }

    // Settling once more must find nothing: work arriving after the page looked quiet came through a path the
    // harness does not hold, and would land in this step or the next depending on timing.
    async function run(name, inputs) {
        for (const input of inputs) {
            await input();
            await settle();
        }
        const activity = () => page.evaluate(() => globalThis.__perfPage.activity());
        const before = await activity();
        await settle();
        const late = await activity() - before;
        if (late > 0) problems.push(`${name} kept working after the page looked quiet: ${late} more timer, callback or host call runs`);
    }

    // Every allocation in the step counts once, including objects already collected, except allocations whose
    // nearest script is the page's harness, the Web Host or its fixture: they stand in for the native host.
    async function allocatedBytes(step) {
        await cdp.send('HeapProfiler.startSampling', {
            samplingInterval: 1, includeObjectsCollectedByMajorGC: true, includeObjectsCollectedByMinorGC: true,
        });
        await step();
        const { profile } = await cdp.send('HeapProfiler.stopSampling');
        const parents = new Map(), frames = new Map();
        (function index(node, parent) {
            frames.set(node.id, node.callFrame);
            if (parent) parents.set(node.id, parent.id);
            for (const child of node.children) index(child, node);
        })(profile.head, null);
        const standIn = id => {
            for (; id !== undefined; id = parents.get(id)) {
                const { url } = frames.get(id);
                if (url) {
                    const { pathname } = new URL(url);
                    return pathname === '/' || pathname.startsWith('/__perf/');
                }
            }
            return false;
        };
        return profile.samples.reduce((sum, sample) => standIn(sample.nodeId) ? sum : sum + sample.size, 0);
    }

    const hostBytes = () => page.evaluate(() => globalThis.__perfHost.bytes);
    const traceStep = step => page.evaluate(value => { globalThis.__perfHost.step = value; }, step);

    async function measure(name, ...inputs) {
        if (name in results) throw new Error(`Duplicate perf step: ${name}`);
        measuring = true;
        try {
            await settle();
            if (allocations) {
                await startStep();
                results[name] = { jsAllocatedBytes: await allocatedBytes(() => run(name, inputs)) };
                await endStep(name);
                return;
            }
            const before = requests, messagesBefore = consoleMessages, hostBefore = await hostBytes();
            await traceStep(name);
            await startStep();
            const work = await trace(() => run(name, inputs));
            await endStep(name);
            await traceStep(null);
            results[name] = {
                ...work, requests: requests - before, consoleMessages: consoleMessages - messagesBefore,
                hostBytes: await hostBytes() - hostBefore, ...await pageSize(),
            };
        } finally {
            measuring = false;
        }
    }

    async function launch(load) {
        await load();
        await page.waitForFunction(() => {
            if (document.querySelector('.tt-ns-boot-splash') !== null) return false;
            if (document.querySelector('nav[aria-label="Primary Workspace Navigation"]') === null) return false;
            if (document.querySelector('[aria-label="Chat workspace"]') === null) return false;
            const sidebar = document.querySelector('aside[aria-label="Character and Chat Library"]');
            if (!sidebar || sidebar.querySelectorAll('button.tt-ns-list-item-btn').length === 0) return false;
            const stream = document.querySelector('[aria-label="Chat message stream"]');
            if (!stream || stream.querySelectorAll('[data-tt-floor-index]').length === 0) return false;
            if (document.querySelector('.tt-ns-error-bar, .tt-ns-warning-bar') !== null) return false;
            const modePill = [...document.querySelectorAll('.tt-ns-topbar-right .tt-ns-pill')]
                .find(el => el.textContent?.trim() === 'Native IPC');
            return Boolean(modePill);
        }, null, { polling: 100 });
        // The engine hit-tests a known pointer whenever layout changes, and some platforms start with one, so
        // the pointer starts at a fixed point.
        await page.mouse.move(1, 1);
        await settle();
    }

    // The measured launch is the user's second, which finds what the first left; the backend replays the first's
    // host calls before it. A launch's work depends on when resources finish loading, so startup records only the page.
    let previousLaunch;
    try {
        // index.html declares <base href="/">: with a query string, jQuery UI Tabs treats its tabs as remote and
        // loads the whole page into a tab panel.
        await launch(() => page.goto(`http://127.0.0.1:${server.address().port}/`));
        previousLaunch = await page.evaluate(() => {
            globalThis.__perfHost.keep();
            return globalThis.__perfHost.calls;
        });
        await launch(() => page.reload());
        if (allocations) {
            await page.evaluate(() => { globalThis.__perfHost.recording = false; });
            await cdp.send('HeapProfiler.enable');
        } else {
            await traceStep(null);
            results['app/startup'] = await pageSize();
        }
    } catch (error) {
        await close();
        throw error;
    }

    /** The center of a Playwright locator, resolved before a step so that clicking inside it adds no driver events. */
    async function centerOf(locator) {
        const box = await locator.boundingBox({ timeout: 5000 });
        if (!box) throw new Error(`Not visible: ${locator}`);
        return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
    }

    return {
        page,
        measure,
        frame,
        centerOf,
        results,
        problems,
        chromium: browser.version(),
        previousLaunch,
        /** The host calls since the measured launch began, in order, with the step each belongs to: `app/startup`, a
         * measured step or null. */
        hostCalls: () => page.evaluate(() => globalThis.__perfHost.calls),
        close,
    };
}

// Scenarios share one page and its data, and run in this order. Each restores the view it changed; one that leaves
// data the others read, as the Agent run leaves its chat and Agent mode settings, runs after them.
const SCENARIOS = ['assistant', 'character', 'chat', 'frontend-card', 'prompt-manager', 'world-info', 'agent'];

async function runScenarios(options) {
    const directory = new URL('./', import.meta.url);
    const files = (await readdir(directory)).filter(name => name.endsWith('.perf.mjs')).sort();
    const listed = SCENARIOS.map(name => `${name}.perf.mjs`).sort();
    if (files.join() !== listed.join()) {
        throw new Error(`tests/perf scenarios are ${files.join(', ')}, but SCENARIOS lists ${listed.join(', ')}`);
    }
    const app = await openFrontend(options);
    try {
        for (const name of SCENARIOS) {
            const { default: scenario } = await import(new URL(`${name}.perf.mjs`, directory));
            await scenario(app);
        }
        app.calls = await app.hostCalls();
        // The page went on down a path the native host would not have sent it.
        for (const call of [...app.previousLaunch, ...app.calls]) {
            if (call.rejected) app.problems.push(`The host rejected ${call.command}: ${call.rejected}`);
        }
    } finally {
        await app.close();
    }
    if (app.problems.length > 0) {
        throw new Error(`The frontend reported problems, so its counters are not comparable:\n${app.problems.join('\n')}`);
    }
    return app;
}

/**
 * Runs every *.perf.mjs scenario in two sessions, one for engine work and host traffic and one for JavaScript
 * allocations. Returns each step's counters, the browser version, and the first session's host calls: the previous
 * launch's and those from the measured launch on.
 */
export async function measureFrontend() {
    const engine = await runScenarios();
    const allocations = (await runScenarios({ allocations: true })).results;
    for (const step of Object.keys(engine.results)) {
        if (step === 'app/startup') continue;
        if (!allocations[step]) throw new Error(`The allocation session did not measure ${step}`);
        Object.assign(engine.results[step], allocations[step]);
    }
    return { chromium: engine.chromium, steps: engine.results, previousLaunch: engine.previousLaunch, calls: engine.calls };
}
