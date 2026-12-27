import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';
import { createByteCommitHandlers } from '../helpers/ipc-commit-stub.mjs';

// Commit frames are UTF-8 bytes; a character may span two frames.
const decodeFrames = frames => {
    const decoder = new TextDecoder();
    return frames.map(frame => decoder.decode(frame, { stream: true })).join('') + decoder.decode();
};

function chatPayload(fileName) {
    return [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity: crypto.randomUUID() } },
        { name: 'User', is_user: true, is_system: false, mes: fileName, send_date: '2026-01-01T12:00:00Z', extra: {} },
    ].map(entry => JSON.stringify(entry)).join('\n');
}

const { window, load, startHost, initializeChatRendering, close, waitUntilComplete } = await createFrontend();
const errors = [];
window.toastr.error = (...args) => errors.push(args);
window.toastr.warning = () => {};
const payloads = new Map();
const payloadRevisions = new Map();
const handles = new Map();
const coldPayloads = new Map();
const swipeSources = new Map();
const swipeReads = [];
let swipeReadError;
let swipeReadGate;
let chatLoadGate;
let readBytesHook;
let onChatCommitted;
let onPrune;
const loads = [];
const closedResources = [];
const readCountsByRid = new Map();
const readerIdsByFile = new Map();
const sourceIdsByFile = new Map();
const writes = [];
const commitBegins = [];
const granularCalls = [];
const changed = [];
const stateCopies = [];
const sessions = new Map();
let nextHandle = 1;
let listReads = 0;
let storedChat;
let entityKind;
let fullSaveError;
let integrityFailures = 0;
let revisionConflicts = 0;

function readHeader(fileName) {
    return JSON.parse(payloads.get(fileName).split('\n')[0]);
}

function checkIntegrity(fileName, metadata, force = false) {
    const existing = payloads.has(fileName) && readHeader(fileName).chat_metadata?.integrity;
    if (!force && existing && existing !== metadata?.integrity) {
        integrityFailures += 1;
        throw { BadRequest: 'integrity' };
    }
}

const settingsCommitHandlers = createByteCommitHandlers('settings', () => ({
    tauritavern_settings_revision: { token: 'saved' },
}));
const hostInvoke = window.__TAURI_INTERNALS__.invoke;
window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
    switch (command) {
        case 'get_sillytavern_settings':
            return new window.TextEncoder().encode(JSON.stringify({ result: 'file not find' }));
        case 'commit_settings_sections':
            return { tauritavern_settings_revision: { token: 'saved' } };
        case 'get_character_chats_by_id':
            listReads += 1;
            return [...payloads.keys()].map(file_name => ({
                file_name,
                chat_items: 1,
                last_message_date: '2026-01-01T12:00:00Z',
            }));
        case 'list_chat_summaries':
        case 'search_chats':
        case 'list_group_chat_summaries':
        case 'search_group_chats':
            listReads += 1;
            return [...payloads.keys()].map(file_name => ({
                file_name,
                date: Date.parse('2026-01-01T12:00:00Z'),
            }));
        case 'list_recent_chat_summaries':
            return entityKind === 'character' ? [{
                character_name: 'Review',
                file_name: 'target-chat.jsonl',
                file_size: 128,
                message_count: 1,
                preview: 'Target chat',
                date: Date.parse('2026-01-01T12:00:00Z'),
            }] : [];
        case 'list_recent_group_chat_summaries':
            return entityKind === 'group' ? [{
                file_name: 'target-chat.jsonl',
                file_size: 128,
                message_count: 1,
                preview: 'Target chat',
                date: Date.parse('2026-01-01T12:00:00Z'),
            }] : [];
        case 'merge_character_card_data': {
            const update = JSON.parse(args.dto.update_json);
            storedChat = update.chat;
            writes.push(storedChat);
            return { ok: true };
        }
        case 'group_handle': {
            const action = args?.request?.action;
            if (action === 'get_all') {
                return entityKind === 'group' ? [{
                    id: 'review-group',
                    name: 'Review Group',
                    chat_id: storedChat,
                    chats: [...payloads.keys()],
                    members: [],
                    disabled_members: [],
                }] : [];
            }
            if (action === 'get') {
                return entityKind === 'group' ? {
                    id: 'review-group',
                    name: 'Review Group',
                    chat_id: storedChat,
                    chats: [...payloads.keys()],
                    members: [],
                    disabled_members: [],
                } : null;
            }
            if (action === 'update') {
                storedChat = args.request.dto.chat_id;
                writes.push(storedChat);
                return { ok: true };
            }
            return hostInvoke(command, args, options);
        }
        case 'delete_chat':
        case 'delete_group_chat':
            throw { InternalServerError: 'Test deletion failure' };
        case 'open_cold_chat': {
            const fileName = args.target.fileName ?? args.target.chatId;
            loads.push({ fileName, allowNotFound: args.allowNotFound });
            if (chatLoadGate) {
                chatLoadGate.entered.resolve(fileName);
                await chatLoadGate.release.promise;
            }
            if (!payloads.has(fileName)) {
                if (args.allowNotFound) return null;
                throw new Error(`Chat not found: ${fileName}`);
            }
            const original = payloads.get(fileName).split('\n').map(line => JSON.parse(line));
            const sourceId = nextHandle++;
            swipeSources.set(sourceId, original);
            const projected = structuredClone(coldPayloads.get(fileName) ?? original);
            for (const message of projected) {
                if (message.tt_swipe_cold) message.tt_swipe_cold.sourceId = sourceId;
            }
            const readerId = nextHandle++;
            handles.set(readerId, new window.TextEncoder().encode(projected.map(message => JSON.stringify(message)).join('\n')));
            (readerIdsByFile.get(fileName) ?? readerIdsByFile.set(fileName, []).get(fileName)).push(readerId);
            (sourceIdsByFile.get(fileName) ?? sourceIdsByFile.set(fileName, []).get(fileName)).push(sourceId);
            return payloadRevisions.has(fileName)
                ? { sourceId, readerId, revision: payloadRevisions.get(fileName) }
                : { sourceId, readerId };
        }
        case 'open_cold_swipe_record': {
            if (swipeReadError) throw swipeReadError;
            const record = swipeSources.get(args.sourceId)[args.record];
            swipeReads.push(args.record);
            if (swipeReadGate) {
                swipeReadGate.entered.resolve();
                await swipeReadGate.release.promise;
            }
            const rid = nextHandle++;
            handles.set(rid, new window.TextEncoder().encode(JSON.stringify(record)));
            return rid;
        }
        case 'open_chat_payload_jsonl': {
            const fileName = args.target.fileName ?? args.target.chatId;
            loads.push({ fileName, allowNotFound: args.allowNotFound });
            if (chatLoadGate) {
                chatLoadGate.entered.resolve(fileName);
                await chatLoadGate.release.promise;
            }
            if (!payloads.has(fileName)) {
                if (args.allowNotFound) return null;
                throw new Error(`Chat not found: ${fileName}`);
            }
            const payload = payloads.get(fileName);
            const rid = nextHandle++;
            handles.set(rid, payload instanceof Error ? payload : new window.TextEncoder().encode(payload));
            (readerIdsByFile.get(fileName) ?? readerIdsByFile.set(fileName, []).get(fileName)).push(rid);
            if (payloadRevisions.has(fileName)) {
                return { readerId: rid, revision: payloadRevisions.get(fileName) };
            }
            return rid;
        }
        case 'open_chat_payload_json': {
            const fileName = args.target.fileName ?? args.target.chatId;
            const rid = nextHandle++;
            const payload = payloads.get(fileName);
            handles.set(rid, payload instanceof Error ? payload
                : new window.TextEncoder().encode(`[${payload.split('\n').filter(Boolean).join(',')}]`));
            return payloadRevisions.has(fileName) ? { readerId: rid, revision: payloadRevisions.get(fileName) } : rid;
        }
        case 'read_bytes': {
            readCountsByRid.set(args.rid, (readCountsByRid.get(args.rid) ?? 0) + 1);
            if (readBytesHook) {
                await readBytesHook(args.rid);
            }
            const content = handles.get(args.rid);
            if (content instanceof Error) throw content;
            if (!content) return new window.Uint8Array(0);
            const chunk = content.subarray(0, 64);
            handles.set(args.rid, content.subarray(chunk.length));
            return new window.Uint8Array(chunk);
        }
        case 'chat_api_handle':
            if (args?.request?.action === 'get_character_integrity') {
                return readHeader(args.request.fileName).chat_metadata?.integrity ?? null;
            }
            return hostInvoke(command, args, options);
        case 'chat_state_handle':
            if (args?.request?.action === 'prune_persisted_chat_states') {
                onPrune?.(args.request);
                return [];
            }
            return hostInvoke(command, args, options);
        case 'agent_run_handle':
            if (args?.request?.action === 'prune_chat_persistent_states') {
                onPrune?.(args.request.dto);
                return;
            }
            if (args?.request?.action === 'copy_chat_persistent_states') {
                stateCopies.push(args.request.dto);
                return;
            }
            return hostInvoke(command, args, options);
        case 'begin_chunked_commit': {
            const req = args?.request ?? {};
            if (req.domain === 'settings') return settingsCommitHandlers.begin_chunked_commit(args, options);
            if (req.domain !== 'chat') return hostInvoke(command, args, options);
            const sessionId = String(nextHandle++);
            commitBegins.push({
                fileName: req.target.fileName ?? req.target.chatId,
                kind: req.operation.kind,
                force: Boolean(req.operation.force),
                expectedRevision: req.expectedRevision,
            });
            sessions.set(sessionId, { ...req, source: swipeSources.get(req.operation.coldSourceId), frames: [] });
            return { sessionId, maxFrameBytes: 1024 * 1024 };
        }
        case 'append_chunked_commit_chunk': {
            const domain = options?.headers?.['commit-domain'];
            if (domain === 'settings') return settingsCommitHandlers.append_chunked_commit_chunk(args, options);
            if (domain !== 'chat') return hostInvoke(command, args, options);
            const session = sessions.get(options.headers['session-id']);
            session.frames.push(new Uint8Array(args));
            return session.frames.reduce((sum, frame) => sum + frame.length, 0);
        }
        case 'finish_chunked_commit': {
            const req = args?.request ?? {};
            if (req.domain === 'settings') return settingsCommitHandlers.finish_chunked_commit(args, options);
            if (req.domain !== 'chat') return hostInvoke(command, args, options);
            const session = sessions.get(req.sessionId);
            const fileName = session.target.fileName ?? session.target.chatId;
            let jsonl = decodeFrames(session.frames);
            sessions.delete(req.sessionId);
            if (session.operation.kind === 'metadata') {
                if (!payloads.has(fileName)) throw { NotFound: 'Chat missing' };
                if (payloadRevisions.has(fileName)) {
                    const currentRev = payloadRevisions.get(fileName);
                    if (session.expectedRevision !== undefined && session.expectedRevision !== currentRev) {
                        revisionConflicts += 1;
                        throw { Conflict: `Chat revision conflict: expected ${session.expectedRevision}, current ${currentRev}` };
                    }
                }
                const metadata = JSON.parse(jsonl);
                checkIntegrity(fileName, metadata);
                const header = readHeader(fileName);
                header.chat_metadata = metadata;
                const original = payloads.get(fileName);
                const newline = original.indexOf('\n');
                jsonl = JSON.stringify(header) + '\n' + (newline < 0 ? '' : original.slice(newline + 1));
                payloads.set(fileName, jsonl);
                if (payloadRevisions.has(fileName)) {
                    const nextRev = payloadRevisions.get(fileName) + 1;
                    payloadRevisions.set(fileName, nextRev);
                    return { revision: nextRev };
                }
                return;
            }
            if (fullSaveError) throw fullSaveError;

            if (payloadRevisions.has(fileName)) {
                const currentRev = payloadRevisions.get(fileName);
                if (!session.operation.force && session.expectedRevision !== undefined && session.expectedRevision !== currentRev) {
                    revisionConflicts += 1;
                    throw { Conflict: `Chat revision conflict: expected ${session.expectedRevision}, current ${currentRev}` };
                }
            }

            if (session.source) {
                jsonl = jsonl.split('\n').filter(Boolean).map(line => {
                    const message = JSON.parse(line);
                    if (message.tt_swipe_cold) {
                        const original = session.source[message.tt_swipe_cold.record];
                        for (const key of ['swipes', 'swipe_info']) {
                            message[key] = message[key].map((value, i) => value ?? original[key][i]);
                        }
                        delete message.tt_swipe_cold;
                    }
                    return JSON.stringify(message);
                }).join('\n');
            }
            checkIntegrity(fileName, JSON.parse(jsonl.split('\n')[0]).chat_metadata, session.operation.force);
            payloads.set(fileName, jsonl);
            if (payloadRevisions.has(fileName)) {
                const nextRev = payloadRevisions.get(fileName) + 1;
                payloadRevisions.set(fileName, nextRev);
                if (onChatCommitted) await onChatCommitted();
                return { revision: nextRev };
            }
            return;
        }
        case 'abort_chunked_commit': {
            const req = args?.request ?? {};
            if (req.domain === 'settings') return settingsCommitHandlers.abort_chunked_commit(args, options);
            if (req.domain !== 'chat') return hostInvoke(command, args, options);
            sessions.delete(req.sessionId);
            return;
        }
        case 'update_chat_metadata': {
            const fileName = args.target.fileName ?? args.target.chatId;
            granularCalls.push({ command, fileName, expectedRevision: args.expectedRevision, namespace: args.namespace });
            commitBegins.push({ fileName, kind: 'metadata', force: false, expectedRevision: args.expectedRevision });
            if (!Number.isSafeInteger(args.expectedRevision) || args.expectedRevision < 1) {
                throw { BadRequest: 'update_chat_metadata requires expectedRevision (>= 1)' };
            }
            if (!payloads.has(fileName)) throw { NotFound: 'Chat missing' };
            if (payloadRevisions.has(fileName)) {
                const currentRev = payloadRevisions.get(fileName);
                if (args.expectedRevision !== currentRev) {
                    throw { Conflict: `Chat revision conflict: expected ${args.expectedRevision}, current ${currentRev}` };
                }
            }
            const metadata = JSON.parse(args.metadataJson);
            const header = readHeader(fileName);
            if (args.namespace != null) {
                const extensions = (header.chat_metadata ??= {}).extensions ??= {};
                if (metadata === null) delete extensions[args.namespace];
                else extensions[args.namespace] = metadata;
            } else {
                checkIntegrity(fileName, metadata);
                header.chat_metadata = metadata;
            }
            const original = payloads.get(fileName);
            const newline = original.indexOf('\n');
            payloads.set(fileName, JSON.stringify(header) + '\n' + (newline < 0 ? '' : original.slice(newline + 1)));
            if (payloadRevisions.has(fileName)) {
                const nextRev = payloadRevisions.get(fileName) + 1;
                payloadRevisions.set(fileName, nextRev);
                return { revision: nextRev };
            }
            return;
        }
        case 'append_chat_message': {
            const fileName = args.target.fileName ?? args.target.chatId;
            granularCalls.push({ command, fileName, expectedRevision: args.expectedRevision });
            if (!Number.isSafeInteger(args.expectedRevision) || args.expectedRevision < 1) {
                throw { BadRequest: 'append_chat_message requires expectedRevision (>= 1)' };
            }
            if (!payloads.has(fileName)) throw { NotFound: 'Chat missing' };
            if (payloadRevisions.has(fileName)) {
                const currentRev = payloadRevisions.get(fileName);
                if (args.expectedRevision !== currentRev) {
                    throw { Conflict: `Chat revision conflict: expected ${args.expectedRevision}, current ${currentRev}` };
                }
            }
            const lines = payloads.get(fileName).split('\n').filter(Boolean);
            if (args.metadataJson != null) {
                const metadata = JSON.parse(args.metadataJson);
                checkIntegrity(fileName, metadata);
                const header = JSON.parse(lines[0]);
                header.chat_metadata = metadata;
                lines[0] = JSON.stringify(header);
            }
            lines.push(JSON.stringify(JSON.parse(args.messageJson)));
            payloads.set(fileName, lines.join('\n'));
            if (payloadRevisions.has(fileName)) {
                const nextRev = payloadRevisions.get(fileName) + 1;
                payloadRevisions.set(fileName, nextRev);
                return { revision: nextRev };
            }
            return;
        }
        case 'update_chat_message': {
            const fileName = args.target.fileName ?? args.target.chatId;
            granularCalls.push({ command, fileName, msgIdx: args.msgIdx, expectedRevision: args.expectedRevision });
            if (!Number.isSafeInteger(args.expectedRevision) || args.expectedRevision < 1) {
                throw { BadRequest: 'update_chat_message requires expectedRevision (>= 1)' };
            }
            if (!payloads.has(fileName)) throw { NotFound: 'Chat missing' };
            if (payloadRevisions.has(fileName)) {
                const currentRev = payloadRevisions.get(fileName);
                if (args.expectedRevision !== currentRev) {
                    throw { Conflict: `Chat revision conflict: expected ${args.expectedRevision}, current ${currentRev}` };
                }
            }
            const lines = payloads.get(fileName).split('\n').filter(Boolean);
            if (args.metadataJson != null) {
                const metadata = JSON.parse(args.metadataJson);
                checkIntegrity(fileName, metadata);
                const header = JSON.parse(lines[0]);
                header.chat_metadata = metadata;
                lines[0] = JSON.stringify(header);
            }
            lines[1 + args.msgIdx] = JSON.stringify(JSON.parse(args.messageJson));
            payloads.set(fileName, lines.join('\n'));
            if (payloadRevisions.has(fileName)) {
                const nextRev = payloadRevisions.get(fileName) + 1;
                payloadRevisions.set(fileName, nextRev);
                return { revision: nextRev };
            }
            return;
        }
        case 'delete_chat_messages': {
            const fileName = args.target.fileName ?? args.target.chatId;
            granularCalls.push({ command, fileName, msgIndices: args.msgIndices, expectedRevision: args.expectedRevision });
            if (!Number.isSafeInteger(args.expectedRevision) || args.expectedRevision < 1) {
                throw { BadRequest: 'delete_chat_messages requires expectedRevision (>= 1)' };
            }
            if (!payloads.has(fileName)) throw { NotFound: 'Chat missing' };
            if (payloadRevisions.has(fileName)) {
                const currentRev = payloadRevisions.get(fileName);
                if (args.expectedRevision !== currentRev) {
                    throw { Conflict: `Chat revision conflict: expected ${args.expectedRevision}, current ${currentRev}` };
                }
            }
            const deleteSet = new Set(args.msgIndices);
            const lines = payloads.get(fileName).split('\n').filter(Boolean);
            if (args.metadataJson != null) {
                const metadata = JSON.parse(args.metadataJson);
                checkIntegrity(fileName, metadata);
                const header = JSON.parse(lines[0]);
                header.chat_metadata = metadata;
                lines[0] = JSON.stringify(header);
            }
            const nextLines = [lines[0], ...lines.slice(1).filter((_, idx) => !deleteSet.has(idx))];
            payloads.set(fileName, nextLines.join('\n'));
            if (payloadRevisions.has(fileName)) {
                const nextRev = payloadRevisions.get(fileName) + 1;
                payloadRevisions.set(fileName, nextRev);
                return { revision: nextRev };
            }
            return;
        }
        case 'switch_chat_swipe': {
            const fileName = args.target.fileName ?? args.target.chatId;
            granularCalls.push({ command, fileName, msgIdx: args.msgIdx, swipeId: args.swipeId, expectedRevision: args.expectedRevision });
            if (!Number.isSafeInteger(args.expectedRevision) || args.expectedRevision < 1) {
                throw { BadRequest: 'switch_chat_swipe requires expectedRevision (>= 1)' };
            }
            if (!payloads.has(fileName)) throw { NotFound: 'Chat missing' };
            if (payloadRevisions.has(fileName)) {
                const currentRev = payloadRevisions.get(fileName);
                if (args.expectedRevision !== currentRev) {
                    throw { Conflict: `Chat revision conflict: expected ${args.expectedRevision}, current ${currentRev}` };
                }
            }
            const lines = payloads.get(fileName).split('\n').filter(Boolean);
            if (args.metadataJson != null) {
                const metadata = JSON.parse(args.metadataJson);
                checkIntegrity(fileName, metadata);
                const header = JSON.parse(lines[0]);
                header.chat_metadata = metadata;
                lines[0] = JSON.stringify(header);
            }
            const msg = JSON.parse(lines[1 + args.msgIdx]);
            msg.swipe_id = args.swipeId;
            msg.mes = msg.swipes[args.swipeId];
            const info = Array.isArray(msg.swipe_info) ? msg.swipe_info[args.swipeId] : null;
            if (info && typeof info === 'object' && !Array.isArray(info)) {
                if (info.send_date != null) msg.send_date = info.send_date;
                else delete msg.send_date;
                if (info.gen_started != null) msg.gen_started = info.gen_started;
                else delete msg.gen_started;
                if (info.gen_finished != null) msg.gen_finished = info.gen_finished;
                else delete msg.gen_finished;
                msg.extra = info.extra && typeof info.extra === 'object' && !Array.isArray(info.extra)
                    ? structuredClone(info.extra)
                    : {};
            } else {
                delete msg.send_date;
                delete msg.gen_started;
                delete msg.gen_finished;
                msg.extra = {};
            }
            lines[1 + args.msgIdx] = JSON.stringify(msg);
            payloads.set(fileName, lines.join('\n'));
            if (payloadRevisions.has(fileName)) {
                const nextRev = payloadRevisions.get(fileName) + 1;
                payloadRevisions.set(fileName, nextRev);
                return { revision: nextRev };
            }
            return;
        }
        case 'plugin:resources|close':
            closedResources.push(args.rid);
            swipeSources.delete(args.rid);
            handles.delete(args.rid);
            return;
        default: return hostInvoke(command, args, options);
    }
};

await startHost();
test('direct chat reads work through IPC and release handles on stream errors', async () => {
    const { getCharacterChats } = await load('scripts/tauri/ipc/character-ipc.js');
    const { loadCharacterChatPayload, loadGroupChatPayload } = await load('scripts/tauri/chat/transport.js');
    payloads.set('legacy-chat', chatPayload('legacy-chat'));

    const chats = await getCharacterChats({ avatar_url: 'Review.png' });
    expect(chats[0].file_name).toBe('legacy-chat.jsonl');

    const characterChat = await loadCharacterChatPayload({ avatarUrl: 'Review.png', fileName: 'legacy-chat' });
    expect(characterChat.at(-1).mes).toBe('legacy-chat');

    const groupChat = await loadGroupChatPayload({ id: 'legacy-chat' });
    expect(groupChat.at(-1).mes).toBe('legacy-chat');

    await expect(loadCharacterChatPayload({})).rejects.toThrow(/Invalid character chat target/);

    payloads.set('broken', new Error('Invalid JSONL at line 2'));
    await expect(loadCharacterChatPayload({ avatarUrl: 'Review.png', fileName: 'broken' }))
        .rejects.toThrow(/Invalid JSONL at line 2/);
    payloads.delete('broken');
    expect(handles.size).toBe(0);
});
const main = await initializeChatRendering();
const groupChats = (await load('scripts/group-chats.js'));
const welcome = (await load('scripts/welcome-screen.js'));
const coldSwipes = (await load('scripts/tauri/chat/cold-swipes.js'));
main.eventSource.on(main.event_types.CHAT_CHANGED, id => changed.push(id));

window.__TAURITAVERN__?.invoke?.invalidateAll?.('get_sillytavern_settings');
await main.getSettings();
// These chat fixtures skip settings bootstrap; establish its save revision and list thumbnails.
(await load('scripts/tauri/setting/settings-persistence.js')).captureSettingsSaveState({}, { token: 'loaded' });
(await load('scripts/tauri/list-thumbnails.js')).initializeListThumbnails({ avatar_persona_original_images_enabled: false });
main.setAnimationDuration(0);

async function reset(kind) {
    coldSwipes.initializeColdSwipes({ cold_swipes_enabled:false });
    coldPayloads.clear();
    swipeReads.length = 0;
    swipeReadError = swipeReadGate = readBytesHook = onChatCommitted = onPrune = undefined;
    closedResources.length = 0;
    readCountsByRid.clear();
    readerIdsByFile.clear();
    sourceIdsByFile.clear();
    await main.clearChat({ clearData: true });
    main.setCharacterId(undefined);
    groupChats.resetSelectedGroup();
    main.setActiveCharacter();
    main.setActiveGroup();
    entityKind = kind;
    storedChat = 'default-chat';
    payloads.clear();
    payloadRevisions.clear();
    for (const fileName of ['default-chat', 'target-chat', 'later-chat']) {
        payloads.set(fileName, chatPayload(fileName));
    }
    main.characters.splice(0, main.characters.length, {
        name: 'Review', avatar: 'Review.png', chat: storedChat, shallow: false,
        description: '', personality: '', first_mes: '', scenario: '', mes_example: '', creatorcomment: '',
        create_date: '2026-01-01T12:00:00Z', json_data: '',
        data: { extensions: {}, tags: [], creator_notes: '', creator: '' },
    });
    groupChats.applyGroupsSnapshot(kind === 'group' ? [{
        id: 'review-group', name: 'Review Group', chat_id: storedChat,
        chats: [...payloads.keys()], members: [], disabled_members: [],
    }] : []);
    loads.length = writes.length = commitBegins.length = granularCalls.length = changed.length = errors.length = 0;
    stateCopies.length = 0;
    fullSaveError = undefined;
    integrityFailures = 0;
    revisionConflicts = 0;
    listReads = 0;
}

test('sync reload blocks settings commits and superseded chat conflicts stay silent', async () => {
    await reset('character');
    await openExplicit('default-chat');
    const syncState = await load('scripts/tauri/setting/setting-panel/sync-reload-state.js');
    const popup = (await load('scripts/popup.js')).Popup;
    const originalConfirm = popup.show.confirm;
    const originalInput = popup.show.input;
    const originalInvoke = window.__TAURI_INTERNALS__.invoke;
    const popupCalls = [];
    const settingsCommitCalls = [];
    popup.show.confirm = (...args) => { popupCalls.push(['confirm', ...args]); return Promise.resolve(false); };
    popup.show.input = (...args) => { popupCalls.push(['input', ...args]); return Promise.resolve(''); };
    const extensionModule = await load('scripts/extensions.js');
    extensionModule.extension_settings.syncTestMarker = 'dirty-settings-after-sync';
    (await load('scripts/tauri/setting/settings-persistence.js')).captureSettingsSaveState({}, {
        token: 'loaded',
        section_hashes: { appearance: 'a', presets: 'p', layout: 'l', persona_state: 's', core: 'c' },
    });
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'commit_settings_sections'
            || (command === 'begin_chunked_commit' && args?.request?.domain === 'settings')) {
            settingsCommitCalls.push(command);
        }
        return originalInvoke(command, args, options);
    };
    try {
        syncState.setRemoteSyncReloadPending(true);
        expect(await main.saveSettings()).toBe(false);
        expect(settingsCommitCalls).toHaveLength(0);
        syncState.setRemoteSyncReloadPending(false);
        expect(await main.saveSettings()).toBeTruthy();
        expect(settingsCommitCalls).toHaveLength(1);

        payloadRevisions.set('default-chat', 1);
        await openExplicit('default-chat');
        const transport = await load('scripts/chat-payload-transport.js');
        const originalPayload = payloads.get('default-chat');
        const diskLines = originalPayload.split('\n');
        const diskHeader = JSON.parse(diskLines[0]);
        diskHeader.chat_metadata.integrity = 'remote-integrity';
        payloads.set('default-chat', [JSON.stringify(diskHeader), ...diskLines.slice(1)].join('\n'));
        const externallyUpdatedPayload = payloads.get('default-chat');
        transport.markActiveChatRevisionSupersededBySync();
        const integrityBefore = integrityFailures;
        const integrityCommitsBefore = commitBegins.length;
        await expect(main.saveChat()).resolves.toBeNull();
        await expect(main.saveMetadata()).resolves.toBeNull();
        expect(integrityFailures).toBe(integrityBefore + 2);
        expect(commitBegins.length).toBeGreaterThan(integrityCommitsBefore);
        expect(payloads.get('default-chat')).toBe(externallyUpdatedPayload);
        expect(payloadRevisions.get('default-chat')).toBe(1);

        payloadRevisions.set('default-chat', 5);
        const conflictsBefore = revisionConflicts;
        const conflictCommitsBefore = commitBegins.length;
        await expect(main.saveChat()).resolves.toBeNull();
        expect(revisionConflicts).toBe(conflictsBefore + 1);
        expect(commitBegins.length).toBeGreaterThan(conflictCommitsBefore);
        expect(payloads.get('default-chat')).toBe(externallyUpdatedPayload);
        expect(payloadRevisions.get('default-chat')).toBe(5);
        expect(popupCalls).toEqual([]);
    } finally {
        syncState.resetSyncReloadStateForTests();
        window.__TAURI_INTERNALS__.invoke = originalInvoke;
        delete extensionModule.extension_settings.syncTestMarker;
        popup.show.confirm = originalConfirm;
        popup.show.input = originalInput;
    }
});

test('cold chat loading blocks writes and cancels delayed writes after load; explicit branch saves remain valid', async () => {
    await reset('character');
    await openExplicit('default-chat');
    coldSwipes.initializeColdSwipes({ cold_swipes_enabled: true });
    const popup = (await load('scripts/popup.js')).Popup;
    const originalInput = popup.show.input;
    const originalSetTimeout = window.setTimeout;
    const originalClearTimeout = window.clearTimeout;
    const popupCalls = [];
    const scheduledTimers = [];
    const clearedTimers = [];
    popup.show.input = (...args) => { popupCalls.push(args); return Promise.resolve('OVERWRITE'); };
    const gate = { entered: Promise.withResolvers(), release: Promise.withResolvers() };
    chatLoadGate = gate;
    try {
        const pendingLoad = main.reloadCurrentChat();
        await gate.entered.promise;
        const before = commitBegins.length;
        await expect(main.saveChat()).resolves.toBeUndefined();
        await expect(main.saveMetadata()).resolves.toBeUndefined();
        window.setTimeout = (...args) => {
            const id = originalSetTimeout.apply(window, args);
            scheduledTimers.push(id);
            return id;
        };
        window.clearTimeout = (id) => {
            clearedTimers.push(id);
            return originalClearTimeout.call(window, id);
        };
        const extensionsModule = await load('scripts/extensions.js');
        main.saveChatDebounced();
        extensionsModule.saveMetadataDebounced();
        expect(scheduledTimers).toHaveLength(2);
        const [chatTimerId, metadataTimerId] = scheduledTimers;
        gate.release.resolve();
        await pendingLoad;
        expect(clearedTimers).toContain(chatTimerId);
        expect(clearedTimers).toContain(metadataTimerId);
        const flushedChatSave = main.flushDebouncedChatSave();
        expect(flushedChatSave).toBeNull();
        await flushedChatSave;
        await extensionsModule.flushPendingMetadataSave();
        expect(commitBegins).toHaveLength(before);
        expect(popupCalls).toEqual([]);

        await main.saveChat({ chatName: 'branch-chat', withMetadata: { integrity: 'branch-id' }, chatData: [{ name: 'User', is_user: true, mes: 'branch', extra: {} }] });
        expect(commitBegins.at(-1)?.fileName).toBe('branch-chat');
        expect(payloads.has('branch-chat')).toBe(true);
        expect(popupCalls).toEqual([]);
    } finally {
        gate.release.resolve();
        chatLoadGate = undefined;
        window.setTimeout = originalSetTimeout;
        window.clearTimeout = originalClearTimeout;
        coldSwipes.initializeColdSwipes({ cold_swipes_enabled: false });
        popup.show.input = originalInput;
    }
});

async function openExplicit(fileName) {
    if (entityKind === 'character') {
        await main.selectCharacterById(0, { chatFile: fileName });
    } else {
        await groupChats.openGroupById('review-group', { chatId: fileName });
    }
}

for (const kind of ['character', 'group']) {
    for (const mode of ['navigation', 'reload']) {
        test(`${kind} saves are blocked while ${mode} payload loading is pending`, async () => {
            await reset(kind);
            await openExplicit('default-chat');
            const loadingFileName = mode === 'navigation' ? 'target-chat' : 'default-chat';
            const originalPayload = payloads.get(loadingFileName);
            const popupCalls = [];
            const { Popup } = await load('scripts/popup.js');
            const originalInput = Popup.show.input;
            Popup.show.input = (...args) => {
                popupCalls.push(args);
                return Promise.resolve('OVERWRITE');
            };
            const gate = {
                entered: Promise.withResolvers(),
                release: Promise.withResolvers(),
            };
            chatLoadGate = gate;
            try {
                const pendingLoad = mode === 'navigation'
                    ? openExplicit('target-chat')
                    : main.reloadCurrentChat();
                await gate.entered.promise;

                const beforeCommits = commitBegins.length;
                const saves = kind === 'character'
                    ? [main.saveChat(), main.saveChat({ chatName: null }), main.saveMetadata()]
                    : [groupChats.saveGroupChat('review-group', false), main.saveMetadata()];
                if (kind === 'group') {
                    const groupMetadataSave = groupChats.saveGroupMetadata('review-group');
                    expect(typeof groupMetadataSave?.then).toBe('function');
                    saves.push(groupMetadataSave);
                }
                await Promise.allSettled(saves);
                expect(commitBegins.length).toBe(beforeCommits);
                expect(popupCalls).toEqual([]);
                expect(payloads.get(loadingFileName)).toBe(originalPayload);

                gate.release.resolve();
                await pendingLoad;
                if (mode === 'navigation') {
                    main.chat[0].mes = 'loaded-and-edited';
                    if (kind === 'character') await main.saveChat();
                    else await groupChats.saveGroupChat('review-group', false);
                    expect(commitBegins.length).toBe(beforeCommits + 1);
                }
                expect(popupCalls).toEqual([]);
            } finally {
                gate.release.resolve();
                chatLoadGate = undefined;
                Popup.show.input = originalInput;
            }
        });
    }
}

async function clickRecent() {
    await welcome.openWelcomeScreen();
    const recent = window.document.querySelector('.recentChat[data-file="target-chat"]');
    expect(recent, 'Welcome must render the persisted target').toBeTruthy();
    recent.click();
    await waitUntilComplete();
    expect(handles.size, 'Chat reads must close their file handles').toBe(0);
}

test('an out-of-range timestamp cannot hide the rest of the chat history', async () => {
    await reset('character');
    await openExplicit('default-chat');
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => (
        command === 'list_chat_summaries' || command === 'search_chats'
            ? [
                { file_name: 'valid', date: Date.parse('2026-01-01T12:00:00Z') },
                { file_name: 'out-of-range', date: 8640000000000001 },
            ]
            : invoke(command, args, options)
    );
    try {
        await main.setChatHistoryOpen(true);
        const list = window.document.getElementById('select_chat_div');
        expect([...list.children].map(row => row.dataset.file)).toEqual(['valid', 'out-of-range']);
        expect(errors).toEqual([]);
    } finally {
        await main.setChatHistoryOpen(false);
        window.__TAURI_INTERNALS__.invoke = invoke;
    }
});

test('closing history releases both lists and old searches cannot replace a reopened panel', async () => {
    await reset('character');
    await openExplicit('default-chat');
    const invoke = window.__TAURI_INTERNALS__.invoke;
    const search = window.document.getElementById('select_chat_search');
    const list = window.document.getElementById('select_chat_div');
    const gate = Promise.withResolvers();
    const lateBackup = Promise.withResolvers();
    let queries = 0;
    let catalogs = 0;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'list_chat_summaries' || command === 'search_chats') {
            if (++queries === 2) await gate.promise;
            return [
                { file_name: 'legacy', date: Date.parse('2023-07-12T01:31:37.000Z') },
                { file_name: args?.query || 'current', date: 1700000000000 },
                { file_name: 'iso', date: Date.parse('2023-10-12T01:31:37.000Z') },
            ];
        }
        if (command === 'list_chat_backup_catalog') {
            const id = ++catalogs;
            if (id === 2) await lateBackup.promise;
            return [{ file_name: 'backup-' + id, backup_date: 1700000000000 }];
        }
        return invoke(command, args, options);
    };
    try {
        const opener = window.document.getElementById('send_textarea');
        opener.focus();
        await main.setChatHistoryOpen(true);
        window.document.querySelector('#select_chat_popup .fa-box-open').closest('button').click();
        await waitUntilComplete();
        const backups = window.document.querySelector('.chatBackupsList');
        expect(backups.childElementCount).toBe(1);
        search.value = 'old';
        const pending = main.displayPastChats();
        await main.setChatHistoryOpen(false);
        expect(list.childElementCount).toBe(0);
        expect(backups.childElementCount).toBe(0);
        expect(window.document.activeElement).toBe(opener);
        await main.setChatHistoryOpen(true);
        gate.resolve();
        lateBackup.resolve();
        await pending;
        await waitUntilComplete();
        expect([...list.children].map(row => row.dataset.file)).toEqual(['current', 'iso', 'legacy']);
        expect(backups.childElementCount).toBe(1);
        expect(backups.querySelector('.chatBackupsListItemName').textContent).toBe('backup-3.jsonl');
        search.value = 'cancelled';
        window.jQuery(search).trigger('input');
        await main.setChatHistoryOpen(false);
        await waitUntilComplete();
        expect(queries).toBe(3);
    } finally {
        gate.resolve();
        lateBackup.resolve();
        await main.setChatHistoryOpen(false);
        window.__TAURI_INTERNALS__.invoke = invoke;
    }
});

test('debounced group failures report once while immediate saves reject', async () => {
    await reset('group');
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'group_handle' && args?.request?.action === 'update') {
            throw { InternalServerError: '503 Group store unavailable' };
        }
        return invoke(command, args, options);
    };
    try {
        await expect(groupChats.editGroup('review-group', true, false)).rejects.toThrow();
        expect(errors).toEqual([]);
        await groupChats.editGroup('review-group', false, false);
        await waitUntilComplete();
        expect(errors.length).toBe(1);
        expect(errors[0][0].includes('503')).toBeTruthy();
    } finally {
        window.__TAURI_INTERNALS__.invoke = invoke;
    }
});

test('character branching preserves the source identity and assigns a new identity', async () => {
    await reset('character');
    const sourceIntegrity = ' legacy/chat\n ';
    const source = payloads.get('target-chat').split('\n').map(line => JSON.parse(line));
    source[0].chat_metadata.integrity = sourceIntegrity;
    payloads.set('target-chat', source.map(record => JSON.stringify(record)).join('\n'));
    await openExplicit('target-chat');
    expect(await window.__TAURITAVERN__.api.chat.current.handle().stableId()).toBe(sourceIntegrity);
    const branchName = await (await load('scripts/bookmarks.js')).createBranch(0);
    const targetIntegrity = readHeader(branchName).chat_metadata.integrity;
    expect(targetIntegrity).not.toBe(sourceIntegrity);
    expect(stateCopies.length).toBe(1);
    expect(stateCopies[0].sourceStableChatId).toBe(sourceIntegrity);
    expect(stateCopies[0].targetStableChatId).toBe(targetIntegrity);
});

test('saving during current-chat deletion preserves the replacement and original character ownership', async () => {
    await reset('character');
    await openExplicit('target-chat');
    payloads.delete('default-chat');
    const replacementIntegrity = readHeader('later-chat').chat_metadata.integrity;
    const { Popup } = (await load('scripts/popup.js'));
    const originalInput = Popup.show.input;
    Popup.show.input = () => { throw new Error('The replacement save must not conflict'); };
    const invoke = window.__TAURI_INTERNALS__.invoke;
    let savedAvatar;
    let saving;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'delete_chat') {
            payloads.delete('target-chat');
            return;
        }
        if (command === 'get_character_chats_by_id') {
            main.characters.unshift({ ...main.characters[0], avatar: 'Other.png', chat: 'untouched' });
            main.setCharacterId(1);
        }
        if (command === 'merge_character_card_data') {
            savedAvatar = JSON.parse(args.dto.update_json).avatar;
            saving = main.saveChatConditional();
            await saving;
        }
        return invoke(command, args, options);
    };
    try {
        await main.deleteCharacterChat('Review.png', 'target-chat');
        expect(savedAvatar).toBe('Review.png');
        expect(main.characters[0].chat).toBe('untouched');
        await saving;
        expect(readHeader('later-chat').chat_metadata.integrity).toBe(replacementIntegrity);
        const messages = payloads.get('later-chat').split('\n').slice(1).filter(Boolean).map(JSON.parse);
        expect(messages.map(message => message.mes)).toEqual(['later-chat']);
    } finally {
        window.__TAURI_INTERNALS__.invoke = invoke;
        Popup.show.input = originalInput;
    }
});

test('deleting the open group chat drains pending saves before removing its file', async () => {
    await reset('group');
    await openExplicit('target-chat');
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'finish_chunked_commit'
            && args?.request?.domain === 'chat'
            && sessions.get(args.request.sessionId)?.target.chatId === 'target-chat') {
            entered.resolve();
            await release.promise;
        }
        if (command === 'delete_group_chat') {
            payloads.delete('target-chat');
            return;
        }
        return invoke(command, args, options);
    };
    const saving = main.saveChatConditional();
    let deletion;
    try {
        await entered.promise;
        deletion = groupChats.deleteGroupChat('review-group', 'target-chat');
        release.resolve();
        await Promise.all([saving, deletion]);
        expect(payloads.has('target-chat')).toBe(false);
    } finally {
        release.resolve();
        await Promise.all([saving, deletion]);
        await waitUntilComplete();
        window.__TAURI_INTERNALS__.invoke = invoke;
    }
});

for (const simple of [true, false]) {
    test(`a delayed character list (simple=${simple}) does not reclaim a chat opened meanwhile`, async () => {
        await reset('character');
        main.characters[0].chat = 'missing-chat';
        const entered = Promise.withResolvers();
        const release = Promise.withResolvers();
        const invoke = window.__TAURI_INTERNALS__.invoke;
        window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
            if (command === 'get_character_chats_by_id' && args?.dto?.simple === simple) {
                entered.resolve();
                await release.promise;
            }
            return invoke(command, args, options);
        };
        let opening;
        try {
            opening = main.selectCharacterById(0);
            await entered.promise;
            await openExplicit('later-chat');
            main.chat[0].mes = 'local edit';
            release.resolve();
            await opening;
            expect(writes).toEqual(['later-chat']);
            expect(storedChat).toBe('later-chat');
            expect(main.getCurrentChatId()).toBe('later-chat');
            expect(Array.from(main.chat, message => message.mes)).toEqual(['local edit']);
            expect(errors).toEqual([]);
        } finally {
            release.resolve();
            await opening;
            window.__TAURI_INTERNALS__.invoke = invoke;
        }
    });
}

test('a delayed reload cleanup cannot erase edits in the next chat', async () => {
    await reset('character');
    await openExplicit('default-chat');
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    const holdCleanup = async () => {
        main.eventSource.removeListener(main.event_types.ITEMIZED_PROMPTS_SAVED, holdCleanup);
        entered.resolve();
        await release.promise;
    };
    main.eventSource.on(main.event_types.ITEMIZED_PROMPTS_SAVED, holdCleanup);
    const reload = main.reloadCurrentChat();
    try {
        await entered.promise;
        await openExplicit('later-chat');
        main.chat[0].mes = 'unsaved local edit';
    } finally {
        release.resolve();
        await reload;
    }
    expect(main.getCurrentChatId()).toBe('later-chat');
    expect(main.chat[0].mes).toBe('unsaved local edit');
});

for (const kind of ['character', 'group']) {
    test(`${kind}: failed recent deletion reports failure and preserves chat state`, async () => {
        await reset(kind);
        await welcome.openWelcomeScreen();
        const { Popup } = (await load('scripts/popup.js'));
        const confirm = Popup.show.confirm;
        let deleted = 0;
        const onDeleted = () => deleted++;
        const event = kind === 'character' ? main.event_types.CHAT_DELETED : main.event_types.GROUP_CHAT_DELETED;
        Popup.show.confirm = async () => true;
        main.eventSource.on(event, onDeleted);
        try {
            window.document.querySelector('.recentChat[data-file="target-chat"] .deleteChat').click();
            await waitUntilComplete();
            expect(errors.length).toBe(1);
            expect(deleted).toBe(0);
            if (kind === 'group') expect(groupChats.groups[0].chats.includes('target-chat')).toBeTruthy();
            expect(window.document.querySelector('.recentChat[data-file="target-chat"]')).toBeTruthy();
        } finally {
            Popup.show.confirm = confirm;
            main.eventSource.removeListener(event, onDeleted);
        }
    });

    test(`${kind}: persisted empty chats and field-free headers load without a message`, async () => {
        await reset(kind);
        for (const text of ['', ' \n\uFEFF\n\t', '{}']) {
            await openExplicit('later-chat');
            expect(main.chat.length).toBe(1);
            payloads.set('target-chat', text);
            await openExplicit('target-chat');
            expect(main.chat.length).toBe(0);
            expect(storedChat).toBe('target-chat');
            expect(errors).toEqual([]);
        }
    });

    test(`${kind}: recent opens only its target and supports a subsequent same-entity switch`, async () => {
        await reset(kind);
        await clickRecent();
        expect(loads).toEqual([{ fileName: 'target-chat', allowNotFound: false }]);
        expect(listReads).toBe(0);
        expect(changed).toEqual(['target-chat']);
        expect(Array.from(main.chat, message => message.mes)).toEqual(['target-chat']);
        expect(storedChat).toBe('target-chat');
        expect(errors).toEqual([]);

        await openExplicit('later-chat');
        expect(loads.map(entry => entry.fileName)).toEqual(['target-chat', 'later-chat']);
        expect(changed).toEqual(['target-chat', 'later-chat']);
        expect(storedChat).toBe('later-chat');
        expect(Array.from(main.chat, message => message.mes)).toEqual(['later-chat']);
    });

    test(`${kind}: failed recent preserves the remembered chat and can be retried`, async () => {
        await reset(kind);
        payloads.set('target-chat', '{invalid-jsonl');
        if (kind === 'group') {
            groupChats.groups[0].members.push('Missing.png');
        }
        await clickRecent();
        expect(storedChat).toBe('default-chat');
        expect(writes).toEqual([]);
        expect(changed).toEqual([]);
        expect(errors.length > 0).toBeTruthy();

        payloads.set('target-chat', chatPayload('target-chat'));
        await openExplicit('target-chat');
        expect(loads.map(entry => entry.fileName)).toEqual(['target-chat', 'target-chat']);
        expect(changed).toEqual(['target-chat']);
        expect(storedChat).toBe('target-chat');
        expect(Array.from(main.chat, message => message.mes)).toEqual(['target-chat']);
    });

    test(`${kind}: recent does not reclaim a later selection from CHAT_CHANGED`, async () => {
        await reset(kind);
        const loaded = [];
        const onLoaded = () => loaded.push(main.getCurrentChatId());
        const redirect = async (chatId) => {
            if (chatId === 'target-chat') {
                if (kind === 'group') {
                    await groupChats.openGroupChat('review-group', 'later-chat');
                } else {
                    await openExplicit('later-chat');
                }
            }
        };
        main.eventSource.on(main.event_types.CHAT_CHANGED, redirect);
        main.eventSource.on(main.event_types.CHAT_LOADED, onLoaded);
        try {
            await clickRecent();
            expect(loads.map(entry => entry.fileName)).toEqual(['target-chat', 'later-chat']);
            expect(changed).toEqual(['target-chat', 'later-chat']);
            if (kind === 'character') expect(loaded).toEqual(['later-chat']);
            expect(writes).toEqual(['later-chat']);
            expect(main.getCurrentChatId()).toBe('later-chat');
            expect(storedChat).toBe('later-chat');
            expect(Array.from(main.chat, message => message.mes)).toEqual(['later-chat']);
            expect(errors).toEqual([]);
        } finally {
            main.eventSource.removeListener(main.event_types.CHAT_CHANGED, redirect);
            main.eventSource.removeListener(main.event_types.CHAT_LOADED, onLoaded);
        }
    });

    test(`${kind}: cold deletion stays synchronous and appended swipes save on demand`, async () => {
        await reset(kind);
        const original = [
            { chat_metadata: { integrity: ' cold identity\n ' } },
            { name:'Review', mes:'active', swipe_id:1, swipes:['older','active'], swipe_info:[{extra:{}},{extra:{}}], variables:[{score:0},{score:1}], extra:{} },
            { name:'User', mes:'tail', is_user:true, extra:{} },
        ];
        const projected = structuredClone(original);
        projected[1].swipes = [null,'active'];
        projected[1].swipe_info[0] = null;
        projected[1].tt_swipe_cold = { sourceId:0,record:1 };
        payloads.set('target-chat', original.map(message => JSON.stringify(message)).join('\n'));
        coldPayloads.set('target-chat', projected);
        coldSwipes.initializeColdSwipes({ cold_swipes_enabled:true });
        await openExplicit('target-chat');
        const message = main.chat[0];
        expect(main.ensureSwipes(message)).toBe(false);
        expect(message.swipes[0]).toBeNull();
        expect(message.variables[message.swipe_id].score).toBe(1);
        message.variables[message.swipe_id].score = 9;

        swipeReadError = new Error('source read failed');
        const deletion = main.deleteMessage(1);
        expect(main.chat.length).toBe(1);
        await deletion;
        message.swipes.push('appended');
        message.swipe_info.push({extra:{}});
        message.swipe_id = 2;
        await main.flushDebouncedChatSave();
        expect(swipeReads).toEqual([]);
        expect(Array.from(message.swipes)).toEqual([null,'active','appended']);
        expect(message.tt_swipe_cold).toBeTruthy();
        const saved = JSON.parse(payloads.get('target-chat').split('\n')[1]);
        expect(saved.swipes).toEqual(['older','active','appended']);
        expect(saved.swipe_id).toBe(2);
        expect(saved.variables[1].score).toBe(9);
        expect(saved.tt_swipe_cold).toBeUndefined();
        expect(errors).toEqual([]);

        // Slot deletion needs a read; failure leaves the message intact and retryable.
        await expect(main.deleteSwipe(2, 0)).rejects.toThrow(/source read failed/);
        expect(message.swipes.length).toBe(3);
        swipeReadError = undefined;
        errors.length = 0;
        await main.deleteSwipe(2, 0);
        expect(Array.from(message.swipes)).toEqual(['older','active']);
        expect(message.tt_swipe_cold).toBeUndefined();
        expect(swipeReads).toEqual([1]);

        if (kind === 'character') {
            // Ancillary cleanup can outlive deletion and navigation, but must retain its original target.
            original[1].swipe_info[0].extra = {tauritavern:{agent:{persistStateId:'cold-state'}}};
            payloads.set('target-chat', original.map(message => JSON.stringify(message)).join('\n'));
            await main.reloadCurrentChat();
            swipeReadGate = {entered:Promise.withResolvers(),release:Promise.withResolvers()};
            const pruned = Promise.withResolvers();
            let pruneCalls = 0;
            onPrune = (request) => {
                pruneCalls += 1;
                pruned.resolve(request);
            };
            const deleted = main.deleteMessage(0);
            expect(main.chat.length).toBe(1);
            await swipeReadGate.entered.promise;
            await deleted;
            await openExplicit('later-chat');
            expect(pruneCalls).toBe(0);
            swipeReadGate.release.resolve();
            const request = await pruned.promise;
            expect(request.action).toBe('prune_persisted_chat_states');
            expect(request.chatRef).toEqual({ kind: 'character', characterId: 'Review', fileName: 'target-chat' });
            expect(request.stableChatId).toBe(original[0].chat_metadata.integrity);
            expect(swipeReads).toEqual([1, 1]);
            expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('tail');
            swipeReadGate = undefined;
        }

        payloads.set('target-chat', original.map(message => JSON.stringify(message)).join('\n'));
        await openExplicit('target-chat');
        swipeReadGate = {entered:Promise.withResolvers(),release:Promise.withResolvers()};
        const pending = main.deleteSwipe(0, 0);
        await swipeReadGate.entered.promise;
        await openExplicit('later-chat');
        swipeReadGate.release.reject(new Error('source read failed after navigation'));
        await pending;
        expect(main.getCurrentChatId()).toBe('later-chat');
        expect(main.chat.length).toBe(1);
        expect(main.chat[0].mes).toBe('later-chat');
        expect(errors).toEqual([]);
        expect(swipeSources.size).toBe(0);
        expect(handles.size).toBe(0);
    });

    test(`${kind}: metadata saves preserve the body and pending message deletion`, async () => {
        await reset(kind);
        await openExplicit('target-chat');
        const original = payloads.get('target-chat');
        const entityWrites = writes.length;
        main.chat_metadata.variables = { score: '1' };
        main.chat_metadata.lastInContextMessageId = 42;
        main.chat[0].mes = 'not saved by metadata';
        await main.saveMetadata();
        const updated = payloads.get('target-chat');
        expect(updated.slice(updated.indexOf('\n'))).toBe(original.slice(original.indexOf('\n')));
        expect(readHeader('target-chat').chat_metadata.variables.score).toBe('1');
        expect(readHeader('target-chat').chat_metadata.lastInContextMessageId).toBeUndefined();
        expect(main.chat_metadata.lastInContextMessageId).toBe(42);
        expect(writes.length).toBe(entityWrites);

        await main.deleteMessage(0);
        main.chat_metadata.variables.score = '2';
        await main.saveMetadata();
        expect(payloads.get('target-chat').split('\n').length).toBe(2);
        const pending = main.flushDebouncedChatSave();
        expect(pending, 'metadata must not cancel the pending full save').toBeTruthy();
        await pending;
        expect(payloads.get('target-chat').split('\n').length).toBe(1);
        expect(readHeader('target-chat').chat_metadata.variables.score).toBe('2');
        expect(errors).toEqual([]);
    });

    test(`${kind}: metadata conflict recovery owns the save queue until complete`, async () => {
        await reset(kind);
        await openExplicit('target-chat');
        payloads.set('target-chat', chatPayload('external'));
        main.chat[0].mes = 'local body';
        const { Popup } = (await load('scripts/popup.js'));
        const originalInput = Popup.show.input;
        const entered = Promise.withResolvers();
        const answer = Promise.withResolvers();
        Popup.show.input = () => { entered.resolve(); return answer.promise; };
        try {
            const pending = main.saveMetadata();
            await entered.promise;
            expect(main.isChatSaving).toBe(true);
            let nextEntered = false;
            const next = main.enqueueChatSave(async () => { nextEntered = true; });
            await Promise.resolve();
            expect(nextEntered).toBe(false);
            answer.resolve('OVERWRITE');
            await Promise.all([pending, next]);
            expect(main.isChatSaving).toBe(false);
            expect(nextEntered).toBe(true);
            expect(readHeader('target-chat').chat_metadata.integrity).toBe(main.chat_metadata.integrity);
            expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('local body');
        } finally {
            Popup.show.input = originalInput;
        }
    });

    test(`${kind}: declining a metadata overwrite reloads and failures stay failures`, async () => {
        await reset(kind);
        await openExplicit('target-chat');
        const external = chatPayload('external');
        payloads.set('target-chat', external);
        const { Popup } = (await load('scripts/popup.js'));
        const originalInput = Popup.show.input;
        let reloads = 0;
        const reloaded = Promise.withResolvers();
        // location.reload cannot be replaced; intercept the navigation. WebKit dispatches it after the save
        // returns, Chromium during it.
        const countReload = event => {
            if (event.navigationType !== 'reload') return;
            reloads += 1;
            event.preventDefault();
            reloaded.resolve();
        };
        window.navigation.addEventListener('navigate', countReload);
        Popup.show.input = async () => '';
        try {
            await main.saveMetadata();
            await reloaded.promise;
            expect(reloads).toBe(1);
            expect(payloads.get('target-chat')).toBe(external);

            Popup.show.input = async () => 'OVERWRITE';
            fullSaveError = { InternalServerError: 'publish failed' };
            await expect(() => main.saveMetadata()).rejects.toSatisfy(error => error.cause === fullSaveError && error.code === undefined);
            expect(payloads.get('target-chat')).toBe(external);
            expect(main.isChatSaving).toBe(false);

            payloads.delete('target-chat');
            Popup.show.input = () => { throw new Error('NotFound must not prompt for overwrite'); };
            await expect(() => main.saveMetadata()).rejects.toSatisfy(error => error.cause.NotFound === 'Chat missing' && error.code === undefined);
            expect(payloads.has('target-chat')).toBe(false);
        } finally {
            Popup.show.input = originalInput;
            window.navigation.removeEventListener('navigate', countReload);
        }
    });
}

for (const greeting of ['', 'Hello']) {
    test(`new group establishes metadata before greeting hooks (${greeting || 'empty'})`, async () => {
        await reset('group');
        payloads.clear();
        groupChats.groups[0].members = ['Review.png'];
        main.characters[0].first_mes = greeting;
        const onGreeting = async () => {
            const identity = main.chat_metadata.integrity;
            expect(identity).toBeTruthy();
            expect(readHeader('default-chat').chat_metadata.integrity).toBe(identity);
            main.chat_metadata.variables = { fromGreeting: 'saved' };
            await main.saveMetadata();
        };
        main.eventSource.on(main.event_types.CHARACTER_FIRST_MESSAGE_SELECTED, onGreeting);
        try {
            await groupChats.openGroupById('review-group');
            expect(readHeader('default-chat').chat_metadata.variables.fromGreeting).toBe('saved');
            expect(main.chat_metadata.variables.fromGreeting).toBe('saved');
            expect(payloads.get('default-chat').split('\n').length).toBe(greeting ? 2 : 1);
            expect(errors).toEqual([]);
        } finally {
            main.eventSource.removeListener(main.event_types.CHARACTER_FIRST_MESSAGE_SELECTED, onGreeting);
        }
    });
}

test('409 revision conflict offers reload or explicit force overwrite and never silently swallows cancel', async () => {
    await reset('character');
    payloadRevisions.set('target-chat', 2);
    await openExplicit('target-chat');
    const integrity = readHeader('target-chat').chat_metadata.integrity;
    const makeServerPayload = text => [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity } },
        { name: 'User', is_user: true, is_system: false, mes: text, send_date: '2026-01-01T12:00:00Z', extra: {} },
    ].map(entry => JSON.stringify(entry)).join('\n');

    const { Popup, POPUP_RESULT } = (await load('scripts/popup.js'));
    const originalConfirm = Popup.show.confirm;
    try {
        // External write advances disk revision to 5.
        payloads.set('target-chat', makeServerPayload('server-v5'));
        payloadRevisions.set('target-chat', 5);
        main.chat[0].mes = 'local-stale';

        // 1. Cancel must not swallow the conflict and must leave server payload intact.
        Popup.show.confirm = async () => POPUP_RESULT.NEGATIVE;
        await expect(() => main.saveChat()).rejects.toSatisfy(error => error?.code === 'conflict' && error?.status === 409);
        expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('server-v5');

        // 2. Reload Latest Chat discards conflicting write and re-establishes revision 5 baseline.
        Popup.show.confirm = async () => POPUP_RESULT.AFFIRMATIVE;
        await main.saveChat();
        await waitUntilComplete();
        expect(main.chat[0].mes).toBe('server-v5');
        // Subsequent normal save succeeds against revision 5 -> 6.
        main.chat[0].mes = 'local-on-v5';
        await main.saveChat();
        expect(payloadRevisions.get('target-chat')).toBe(6);
        expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('local-on-v5');

        // 3. Explicit Overwrite Server Version forces write and advances baseline.
        payloads.set('target-chat', makeServerPayload('server-v8'));
        payloadRevisions.set('target-chat', 8);
        main.chat[0].mes = 'forced-local-v9';
        Popup.show.confirm = async () => POPUP_RESULT.CUSTOM1;
        await main.saveChat();
        expect(payloadRevisions.get('target-chat')).toBe(9);
        expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('forced-local-v9');
    } finally {
        Popup.show.confirm = originalConfirm;
    }
});

for (const kind of ['character', 'group']) {
    test(`R3-03 (${kind}): queued saves keep originating session revision across reload to S2 and switch to another chat`, async () => {
        await reset(kind);
        payloadRevisions.set('target-chat', 1);
        payloadRevisions.set('later-chat', 10);
        await openExplicit('target-chat');

        const transport = await load('scripts/chat-payload-transport.js');
        const targetA = kind === 'character'
            ? transport.buildCharacterChatTarget({ characterName: 'Review', avatarUrl: 'Review.png', fileName: 'target-chat' })
            : transport.buildGroupChatTarget('target-chat');
        const targetB = kind === 'character'
            ? transport.buildCharacterChatTarget({ characterName: 'Review', avatarUrl: 'Review.png', fileName: 'later-chat' })
            : transport.buildGroupChatTarget('later-chat');
        expect(transport.getActiveChatRevision(targetA)).toBe(1);

        const integrityA = readHeader('target-chat').chat_metadata.integrity;
        const makePayloadA = text => [
            { user_name: 'User', character_name: 'Review', chat_metadata: { integrity: integrityA } },
            { name: 'User', is_user: true, is_system: false, mes: text, send_date: '2026-01-01T12:00:00Z', extra: {} },
        ].map(entry => JSON.stringify(entry)).join('\n');

        const { Popup } = await load('scripts/popup.js');
        const originalConfirm = Popup.show.confirm;
        Popup.show.confirm = () => { throw new Error('Superseded session 409 must not prompt active session'); };

        const queueGate1 = Promise.withResolvers();
        const queueGate2 = Promise.withResolvers();
        try {
            // Part 1: Block queue, enqueue S1 (A@1) payload + metadata saves, reload same chat as S2 (A@2), then release.
            const blocker1 = main.enqueueChatSave(() => queueGate1.promise, { trackFailure: false });
            main.chat[0].mes = 'stale-s1-body';
            const stalePayloadSave = kind === 'character'
                ? main.saveChat()
                : groupChats.saveGroupChat('review-group', false);
            main.chat_metadata.variables = { staleS1: '1' };
            const staleMetaSave = main.saveMetadata();

            payloads.set('target-chat', makePayloadA('server-s2-v2'));
            payloadRevisions.set('target-chat', 2);
            await main.reloadCurrentChat();
            expect(main.chat[0].mes).toBe('server-s2-v2');
            expect(transport.getActiveChatRevision(targetA)).toBe(2);

            queueGate1.resolve();
            await blocker1;
            await expect(stalePayloadSave).rejects.toSatisfy(error => error?.code === 'conflict' && error?.status === 409);
            await expect(staleMetaSave).rejects.toSatisfy(error => error?.code === 'conflict' && error?.status === 409);

            // Both stale S1 saves MUST carry S1's expectedRevision=1 (never S2's 2, never undefined).
            const staleCommits = commitBegins.filter(entry => entry.fileName === 'target-chat');
            expect(staleCommits).toEqual([
                { fileName: 'target-chat', kind: 'payload', force: false, expectedRevision: 1 },
                { fileName: 'target-chat', kind: 'metadata', force: false, expectedRevision: 1 },
            ]);
            // S2 data and revision baseline must remain completely untouched.
            expect(payloadRevisions.get('target-chat')).toBe(2);
            expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('server-s2-v2');
            expect(transport.getActiveChatRevision(targetA)).toBe(2);

            // Subsequent S2 save commits cleanly with expectedRevision=2 -> 3.
            main.chat[0].mes = 's2-valid-v3';
            if (kind === 'character') {
                await main.saveChat();
            } else {
                await groupChats.saveGroupChat('review-group', false);
            }
            expect(commitBegins.at(-1)).toEqual({
                fileName: 'target-chat',
                kind: 'payload',
                force: false,
                expectedRevision: 2,
            });
            expect(payloadRevisions.get('target-chat')).toBe(3);
            expect(transport.getActiveChatRevision(targetA)).toBe(3);

            // Part 2: Enqueue S2 (A@3) saves while queue is blocked, switch to chat B (later-chat@10), then release.
            const blocker2 = main.enqueueChatSave(() => queueGate2.promise, { trackFailure: false });
            main.chat[0].mes = 's2-before-switch';
            const saveBeforeSwitch = kind === 'character'
                ? main.saveChat()
                : groupChats.saveGroupChat('review-group', false);
            main.chat_metadata.variables = { fromS2BeforeSwitch: 'ok' };
            const metaBeforeSwitch = main.saveMetadata();

            if (kind === 'character') {
                main.characters[0].chat = 'later-chat';
                await main.getChat();
            } else {
                groupChats.groups[0].chat_id = 'later-chat';
                await groupChats.getGroupChat('review-group', false);
            }
            expect(main.chat[0].mes).toBe('later-chat');
            expect(transport.getActiveChatRevision(targetB)).toBe(10);
            expect(transport.getActiveChatRevision(targetA)).toBeUndefined();

            queueGate2.resolve();
            await blocker2;
            await saveBeforeSwitch;
            await metaBeforeSwitch;

            // Queued S2 saves must chain S2's own revisions (3 -> 4 -> 5), never downgrade to undefined, and never pollute B.
            expect(commitBegins.slice(-2)).toEqual([
                { fileName: 'target-chat', kind: 'payload', force: false, expectedRevision: 3 },
                { fileName: 'target-chat', kind: 'metadata', force: false, expectedRevision: 4 },
            ]);
            expect(payloadRevisions.get('target-chat')).toBe(5);
            expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('s2-before-switch');
            expect(readHeader('target-chat').chat_metadata.variables.fromS2BeforeSwitch).toBe('ok');

            // Chat B must remain completely untouched at revision 10 and save cleanly against 10 -> 11.
            expect(payloadRevisions.get('later-chat')).toBe(10);
            expect(JSON.parse(payloads.get('later-chat').split('\n')[1]).mes).toBe('later-chat');
            expect(transport.getActiveChatRevision(targetB)).toBe(10);
            expect(transport.getActiveChatRevision(targetA)).toBeUndefined();

            main.chat[0].mes = 'later-chat-v11';
            if (kind === 'character') {
                await main.saveChat();
            } else {
                await groupChats.saveGroupChat('review-group', false);
            }
            expect(commitBegins.at(-1)).toEqual({
                fileName: 'later-chat',
                kind: 'payload',
                force: false,
                expectedRevision: 10,
            });
            expect(payloadRevisions.get('later-chat')).toBe(11);
            expect(transport.getActiveChatRevision(targetB)).toBe(11);
        } finally {
            queueGate1.resolve();
            queueGate2.resolve();
            Popup.show.confirm = originalConfirm;
        }
    });
}

test('integrity overwrite prompt aborts recovery if the active chat session changed while waiting', async () => {
    await reset('character');
    payloadRevisions.set('target-chat', 1);
    payloadRevisions.set('later-chat', 2);
    await openExplicit('target-chat');

    // Simulate an external replacement changing the disk integrity token of target-chat.
    const serverReplaced = [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity: 'server-other-integrity' } },
        { name: 'User', is_user: true, is_system: false, mes: 'server-intact', send_date: '2026-01-01T12:00:00Z', extra: {} },
    ].map(entry => JSON.stringify(entry)).join('\n');
    payloads.set('target-chat', serverReplaced);

    const { Popup } = await load('scripts/popup.js');
    const originalInput = Popup.show.input;
    const promptEntered = Promise.withResolvers();
    const releasePrompt = Promise.withResolvers();
    Popup.show.input = async () => {
        promptEntered.resolve();
        return await releasePrompt.promise;
    };

    try {
        main.chat[0].mes = 'stale-overwrite-attempt';
        const savePromise = main.saveChat();
        await promptEntered.promise;

        // Switch to another chat while the integrity confirmation dialog is still open.
        main.characters[0].chat = 'later-chat';
        await main.getChat();
        expect(main.chat[0].mes).toBe('later-chat');

        // Confirming the stale dialog must abort without calling force recover() against target-chat.
        releasePrompt.resolve('OVERWRITE');
        await expect(savePromise).rejects.toSatisfy(error => error?.code === 'integrity');

        expect(commitBegins.filter(entry => entry.fileName === 'target-chat' && entry.force)).toEqual([]);
        expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('server-intact');
        expect(payloadRevisions.get('target-chat')).toBe(1);
    } finally {
        releasePrompt.resolve(null);
        Popup.show.input = originalInput;
    }
});

test('C2: saveMetadata skips eager full-chat structuredClone and message edit / append / swipe / delete invoke granular chat IPC', async () => {
    await reset('character');
    const integrity = crypto.randomUUID();
    const initialRecords = [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity } },
        { name: 'User', is_user: true, is_system: false, mes: 'hello', send_date: '2026-01-01T12:00:00Z', extra: {} },
        {
            name: 'Review',
            is_user: false,
            is_system: false,
            mes: 'reply-0',
            send_date: '2026-01-01T12:00:01Z',
            swipe_id: 0,
            swipes: ['reply-0', 'reply-1'],
            swipe_info: [
                { send_date: '2026-01-01T12:00:01Z', extra: {} },
                { send_date: '2026-01-01T12:00:02Z', extra: {} },
            ],
            extra: {},
        },
    ];
    payloads.set('target-chat', initialRecords.map(r => JSON.stringify(r)).join('\n'));
    payloadRevisions.set('target-chat', 1);
    await openExplicit('target-chat');

    const transport = await load('scripts/chat-payload-transport.js');
    const target = transport.buildCharacterChatTarget({ characterName: 'Review', avatarUrl: 'Review.png', fileName: 'target-chat' });
    expect(transport.getActiveChatRevision(target)).toBe(1);

    // 1. saveMetadata uses update_chat_metadata directly with ZERO full-chat structuredClone on messages.
    const originalStructuredClone = window.structuredClone;
    let messageCloneCount = 0;
    window.structuredClone = (value, options) => {
        if (value && typeof value === 'object' && ('mes' in value || 'swipes' in value)) {
            messageCloneCount += 1;
        }
        return originalStructuredClone.call(window, value, options);
    };
    try {
        main.chat_metadata.variables = { phase: 'c2' };
        await main.saveMetadata();
    } finally {
        window.structuredClone = originalStructuredClone;
    }
    expect(messageCloneCount).toBe(0);
    expect(commitBegins.filter(e => e.kind === 'payload')).toEqual([]);
    expect(granularCalls.at(-1)).toEqual({
        command: 'update_chat_metadata',
        fileName: 'target-chat',
        expectedRevision: 1,
        namespace: undefined,
    });
    expect(payloadRevisions.get('target-chat')).toBe(2);
    expect(transport.getActiveChatRevision(target)).toBe(2);
    expect(readHeader('target-chat').chat_metadata.variables.phase).toBe('c2');

    // 2. Single-message edit invokes update_chat_message with expectedRevision=2 -> 3.
    main.chat[0].mes = 'edited-via-c2';
    await main.saveChatMessageUpdate(0);
    expect(granularCalls.at(-1)).toEqual({
        command: 'update_chat_message',
        fileName: 'target-chat',
        msgIdx: 0,
        expectedRevision: 2,
    });
    expect(payloadRevisions.get('target-chat')).toBe(3);
    expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('edited-via-c2');

    // 3. Existing-swipe switch (swipe right on msg 1 from 0 -> 1) invokes switch_chat_swipe with expectedRevision=3 -> 4.
    await main.swipe(null, 'right', { forceMesId: 1, forceDuration: 0 });
    const pendingSwipe = main.flushDebouncedChatSave();
    expect(pendingSwipe).toBeTruthy();
    await pendingSwipe;
    expect(granularCalls.at(-1)).toEqual({
        command: 'switch_chat_swipe',
        fileName: 'target-chat',
        msgIdx: 1,
        swipeId: 1,
        expectedRevision: 3,
    });
    expect(payloadRevisions.get('target-chat')).toBe(4);
    const persistedSwiped = JSON.parse(payloads.get('target-chat').split('\n')[2]);
    expect(persistedSwiped.swipe_id).toBe(1);
    expect(persistedSwiped.mes).toBe('reply-1');

    // 4. Appending a single user message invokes append_chat_message with expectedRevision=4 -> 5.
    await main.sendMessageAsUser('appended-via-c2', '');
    expect(granularCalls.at(-1)).toEqual({
        command: 'append_chat_message',
        fileName: 'target-chat',
        expectedRevision: 4,
    });
    expect(payloadRevisions.get('target-chat')).toBe(5);
    expect(payloads.get('target-chat').split('\n').length).toBe(4);
    expect(JSON.parse(payloads.get('target-chat').split('\n')[3]).mes).toBe('appended-via-c2');

    // 5. Deleting a single message invokes delete_chat_messages with expectedRevision=5 -> 6.
    await main.deleteMessage(2);
    const pendingDelete = main.flushDebouncedChatSave();
    expect(pendingDelete).toBeTruthy();
    await pendingDelete;
    expect(granularCalls.at(-1)).toEqual({
        command: 'delete_chat_messages',
        fileName: 'target-chat',
        msgIndices: [2],
        expectedRevision: 5,
    });
    expect(payloadRevisions.get('target-chat')).toBe(6);
    expect(payloads.get('target-chat').split('\n').length).toBe(3);
    expect(commitBegins.filter(e => e.kind === 'payload')).toEqual([]);

    // 6. Unsupported granular command falls back cleanly to full payload commit.
    const prevInvoke = window.__TAURI_INTERNALS__.invoke;
    let unsupportedAttempts = 0;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'update_chat_message') {
            unsupportedAttempts += 1;
            throw { Unsupported: 'Legacy stub without update_chat_message' };
        }
        return prevInvoke(command, args, options);
    };
    try {
        main.chat[0].mes = 'fallback-after-unsupported';
        await main.saveChatMessageUpdate(0);
        expect(unsupportedAttempts).toBe(1);
        expect(commitBegins.filter(e => e.kind === 'payload').length).toBe(1);
        expect(payloadRevisions.get('target-chat')).toBe(7);
        expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('fallback-after-unsupported');
    } finally {
        window.__TAURI_INTERNALS__.invoke = prevInvoke;
    }

    // 7. 409 Conflict on a granular op is NEVER swallowed or silently downgraded to full commit.
    payloadRevisions.set('target-chat', 99);
    const { Popup, POPUP_RESULT } = await load('scripts/popup.js');
    const originalConfirm = Popup.show.confirm;
    Popup.show.confirm = async () => POPUP_RESULT.NEGATIVE;
    try {
        main.chat[0].mes = 'stale-granular-edit';
        await expect(() => main.saveChatMessageUpdate(0)).rejects.toSatisfy(error => error?.code === 'conflict' && error?.status === 409);
        expect(commitBegins.filter(e => e.kind === 'payload').length).toBe(1);
        expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('fallback-after-unsupported');
    } finally {
        Popup.show.confirm = originalConfirm;
    }
});

test('C2: mock-tauri-host supports incremental chat, commit_settings_sections, and world_info_engine_handle CAS', async () => {
    // 1. Settings sections: get_sillytavern_settings returns 5 section_hashes; disjoint commit succeeds and stale hash conflicts.
    const decoder = new TextDecoder();
    const initialBytes = await hostInvoke('get_sillytavern_settings');
    const initialSettingsResp = JSON.parse(decoder.decode(initialBytes));
    const rev0 = initialSettingsResp.tauritavern_settings_revision;
    expect(Object.keys(rev0.section_hashes).sort()).toEqual(['appearance', 'core', 'layout', 'persona_state', 'presets']);

    const appCommit = await hostInvoke('commit_settings_sections', {
        request: {
            sections: { appearance: { power_user: { theme: 'MockDark' } } },
            expectedSectionHashes: { appearance: rev0.section_hashes.appearance },
        },
    });
    const rev1 = appCommit.tauritavern_settings_revision;
    expect(rev1.section_hashes.appearance).not.toBe(rev0.section_hashes.appearance);
    expect(rev1.section_hashes.layout).toBe(rev0.section_hashes.layout);

    await expect(hostInvoke('commit_settings_sections', {
        request: {
            sections: { appearance: { power_user: { theme: 'Stale' } } },
            expectedSectionHashes: { appearance: rev0.section_hashes.appearance },
        },
    })).rejects.toMatchObject({ Conflict: expect.stringMatching(/appearance/) });

    // 2. World info engine incremental upsert_raw_entries & delete_entries enforce expectedRevision and bump revision.
    const openedWi = await hostInvoke('open_world_info_json', { dto: { name: 'Review lore' } });
    expect(openedWi.revision).toBe(1);
    await hostInvoke('plugin:resources|close', { rid: openedWi.readerId });

    const upserted = await hostInvoke('world_info_engine_handle', {
        request: {
            action: 'upsert_raw_entries',
            bookName: 'Review lore',
            expectedRevision: 1,
            entries: [{ entryKey: '1', rawEntry: { uid: 1, key: ['C2'], content: 'Incremental lore' } }],
        },
    });
    expect(upserted.revision).toBe(2);
    expect(upserted.entries).toHaveLength(1);

    await expect(hostInvoke('world_info_engine_handle', {
        request: {
            action: 'delete_entries',
            bookName: 'Review lore',
            uids: [1],
            expectedRevision: 1,
        },
    })).rejects.toMatchObject({ Conflict: expect.stringMatching(/revision conflict/i) });

    const deletedWi = await hostInvoke('world_info_engine_handle', {
        request: {
            action: 'delete_entries',
            bookName: 'Review lore',
            uids: [1],
            expectedRevision: 2,
        },
    });
    expect(deletedWi).toEqual({ deleted: 1, revision: 3 });

    // 3. Chat incremental ops on mock-tauri-host enforce expectedRevision and advance monotonic revision.
    const chatTarget = { kind: 'character', characterId: 'Review', fileName: 'review-chat' };
    const openedChat = await hostInvoke('open_chat_payload_jsonl', { target: chatTarget, allowNotFound: false });
    expect(openedChat.revision).toBe(1);
    await hostInvoke('plugin:resources|close', { rid: openedChat.readerId });

    const appended = await hostInvoke('append_chat_message', {
        target: chatTarget,
        messageJson: JSON.stringify({
            name: 'Review',
            is_user: false,
            mes: 'v0',
            swipe_id: 0,
            swipes: ['v0', 'v1'],
            swipe_info: [{ extra: {} }, { extra: { swiped: true } }],
            extra: {},
        }),
        expectedRevision: 1,
    });
    expect(appended.revision).toBe(2);

    const switched = await hostInvoke('switch_chat_swipe', {
        target: chatTarget,
        msgIdx: 1,
        swipeId: 1,
        expectedRevision: 2,
    });
    expect(switched.revision).toBe(3);

    const updated = await hostInvoke('update_chat_message', {
        target: chatTarget,
        msgIdx: 1,
        messageJson: JSON.stringify({ name: 'Review', is_user: false, mes: 'v1-edited', extra: {} }),
        expectedRevision: 3,
    });
    expect(updated.revision).toBe(4);

    const metaUpdated = await hostInvoke('update_chat_metadata', {
        target: chatTarget,
        metadataJson: JSON.stringify({ integrity: 'review-integrity', variables: { ok: true } }),
        expectedRevision: 4,
    });
    expect(metaUpdated.revision).toBe(5);

    await expect(hostInvoke('delete_chat_messages', {
        target: chatTarget,
        msgIndices: [1],
        expectedRevision: 4,
    })).rejects.toMatchObject({ Conflict: expect.stringMatching(/revision conflict/i) });

    const deletedChatMsg = await hostInvoke('delete_chat_messages', {
        target: chatTarget,
        msgIndices: [1],
        expectedRevision: 5,
    });
    expect(deletedChatMsg.revision).toBe(6);

    // 4. C2-R1-02 (mock-tauri-host): all 5 granular chat commands reject missing, null, 0, and -1 expectedRevision with zero mutation.
    const beforeInvalidOpen = await hostInvoke('open_chat_payload_jsonl', { target: chatTarget, allowNotFound: false });
    expect(beforeInvalidOpen.revision).toBe(6);
    await hostInvoke('plugin:resources|close', { rid: beforeInvalidOpen.readerId });
    for (const badRev of [undefined, null, 0, -1]) {
        const revField = badRev === undefined ? {} : { expectedRevision: badRev };
        await expect(hostInvoke('append_chat_message', {
            target: chatTarget,
            messageJson: JSON.stringify({ name: 'Review', is_user: false, mes: 'clobber' }),
            ...revField,
        })).rejects.toMatchObject({ BadRequest: expect.stringMatching(/expectedRevision/i) });
        await expect(hostInvoke('update_chat_message', {
            target: chatTarget,
            msgIdx: 0,
            messageJson: JSON.stringify({ name: 'Review', is_user: false, mes: 'clobber' }),
            ...revField,
        })).rejects.toMatchObject({ BadRequest: expect.stringMatching(/expectedRevision/i) });
        await expect(hostInvoke('delete_chat_messages', {
            target: chatTarget,
            msgIndices: [0],
            ...revField,
        })).rejects.toMatchObject({ BadRequest: expect.stringMatching(/expectedRevision/i) });
        await expect(hostInvoke('switch_chat_swipe', {
            target: chatTarget,
            msgIdx: 0,
            swipeId: 0,
            ...revField,
        })).rejects.toMatchObject({ BadRequest: expect.stringMatching(/expectedRevision/i) });
        await expect(hostInvoke('update_chat_metadata', {
            target: chatTarget,
            metadataJson: JSON.stringify({ integrity: 'review-integrity', clobber: true }),
            ...revField,
        })).rejects.toMatchObject({ BadRequest: expect.stringMatching(/expectedRevision/i) });
    }
    const afterInvalidOpen = await hostInvoke('open_chat_payload_jsonl', { target: chatTarget, allowNotFound: false });
    expect(afterInvalidOpen.revision).toBe(6);
    await hostInvoke('plugin:resources|close', { rid: afterInvalidOpen.readerId });
});

test('C2-R1-03 & C2-R1-04: in-place chat_metadata mutations persist atomically via granular IPC and pure message saves preserve metadata failure state', async () => {
    await reset('character');
    const integrity = crypto.randomUUID();
    const initialRecords = [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity } },
        { name: 'User', is_user: true, is_system: false, mes: 'msg-0', send_date: '2026-01-01T12:00:00Z', extra: {} },
        { name: 'Review', is_user: false, is_system: false, mes: 'msg-1', send_date: '2026-01-01T12:00:01Z', extra: {} },
    ];
    payloads.set('meta-track-chat', initialRecords.map(r => JSON.stringify(r)).join('\n'));
    payloadRevisions.set('meta-track-chat', 1);
    await openExplicit('meta-track-chat');

    // C2-R1-03 part 1: In-place chat_metadata mutation during message edit (e.g. tainted = true)
    // is detected via content fingerprint and persisted atomically with update_chat_message.
    expect(main.chat_metadata.tainted).toBeUndefined();
    main.chat[0].mes = 'msg-0-edited';
    main.chat_metadata.tainted = true;
    main.chat_metadata.syncTag = 'from-edit';
    await main.saveChatMessageUpdate(0);
    expect(commitBegins.filter(e => e.kind === 'payload')).toEqual([]);
    expect(granularCalls.at(-1).command).toBe('update_chat_message');
    expect(readHeader('meta-track-chat').chat_metadata.tainted).toBe(true);
    expect(readHeader('meta-track-chat').chat_metadata.syncTag).toBe('from-edit');

    // Immediately reload and verify persisted metadata survived 100%.
    await openExplicit('meta-track-chat');
    expect(main.chat[0].mes).toBe('msg-0-edited');
    expect(main.chat_metadata.tainted).toBe(true);
    expect(main.chat_metadata.syncTag).toBe('from-edit');

    // C2-R1-03 part 2: Deleting a message after another in-place metadata change persists atomically
    // and survives immediate reload.
    main.chat_metadata.deletedTag = 'from-delete';
    await main.deleteMessage(1);
    const pendingDel = main.flushDebouncedChatSave();
    expect(pendingDel).toBeTruthy();
    await pendingDel;
    expect(granularCalls.at(-1).command).toBe('delete_chat_messages');
    expect(readHeader('meta-track-chat').chat_metadata.tainted).toBe(true);
    expect(readHeader('meta-track-chat').chat_metadata.deletedTag).toBe('from-delete');

    await openExplicit('meta-track-chat');
    expect(main.chat.length).toBe(1);
    expect(main.chat_metadata.tainted).toBe(true);
    expect(main.chat_metadata.deletedTag).toBe('from-delete');

    // C2-R1-04: After saveMetadata fails, a subsequent PURE message granular save (no metadata change)
    // succeeds WITHOUT clearing the tracked metadata failure in failedChatSavesByScope.
    const prevInvoke = window.__TAURI_INTERNALS__.invoke;
    const seenArgs = [];
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        seenArgs.push({ command, args });
        if (command === 'update_chat_metadata') {
            throw { InternalServerError: 'Injected metadata write failure C2-R1-04' };
        }
        return prevInvoke(command, args, options);
    };
    try {
        await expect(() => main.saveMetadata()).rejects.toThrow(/Injected metadata write failure C2-R1-04/);

        // Pure message edit (chat_metadata unchanged relative to baseline -> omits metadataJson, scope='message').
        main.chat[0].mes = 'msg-0-pure-edit';
        await main.saveChatMessageUpdate(0);
        const lastUpdateCall = seenArgs.findLast(c => c.command === 'update_chat_message');
        expect(lastUpdateCall).toBeTruthy();
        expect('metadataJson' in lastUpdateCall.args).toBe(false);
        expect(JSON.parse(payloads.get('meta-track-chat').split('\n')[1]).mes).toBe('msg-0-pure-edit');
    } finally {
        window.__TAURI_INTERNALS__.invoke = prevInvoke;
    }

    // Flushing pending/failed saves MUST still surface the preserved metadata failure!
    await expect(() => main.flushAllPendingChatSaves()).rejects.toThrow(/Injected metadata write failure C2-R1-04/);
});

test('C2-R1-12: switch_chat_swipe clears send_date identically across frontend, mock host, and reload when missing or null', async () => {
    await reset('character');
    const integrity = crypto.randomUUID();
    const initialRecords = [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity } },
        {
            name: 'Review',
            is_user: false,
            is_system: false,
            mes: 'no-info-0',
            send_date: '2026-01-01T10:00:00Z',
            swipe_id: 0,
            swipes: ['no-info-0', 'no-info-1'],
            extra: {},
        },
        {
            name: 'Review',
            is_user: false,
            is_system: false,
            mes: 'with-info-0',
            send_date: '2026-01-02T10:00:00Z',
            gen_started: '2026-01-02T09:59:50Z',
            gen_finished: '2026-01-02T10:00:00Z',
            swipe_id: 0,
            swipes: ['with-info-0', 'missing-send-date', 'null-send-date', 'valid-send-date'],
            swipe_info: [
                { send_date: '2026-01-02T10:00:00Z', gen_started: '2026-01-02T09:59:50Z', gen_finished: '2026-01-02T10:00:00Z', extra: { tag: 0 } },
                { extra: { tag: 1 } },
                { send_date: null, gen_started: null, gen_finished: null, extra: { tag: 2 } },
                { send_date: '2026-01-05T10:00:00Z', extra: { tag: 3 } },
            ],
            extra: { tag: 0 },
        },
    ];
    payloads.set('swipe-date-chat', initialRecords.map(r => JSON.stringify(r)).join('\n'));
    payloadRevisions.set('swipe-date-chat', 1);
    await openExplicit('swipe-date-chat');

    // Case 1: Message without swipe_info -> switching swipe 0 -> 1 drops send_date everywhere.
    await main.swipe(null, 'right', { forceMesId: 0, forceDuration: 0, source: 'swipe_picker' });
    await main.flushDebouncedChatSave();
    expect(main.chat[0].mes).toBe('no-info-1');
    expect(main.chat[0].send_date).toBeUndefined();
    expect(Object.hasOwn(main.chat[0], 'send_date')).toBe(false);
    const persisted0 = JSON.parse(payloads.get('swipe-date-chat').split('\n')[1]);
    expect(Object.hasOwn(persisted0, 'send_date')).toBe(false);

    // Case 2: swipe_info exists without send_date -> drops send_date/gen_started/gen_finished.
    await main.swipe(null, 'right', { forceMesId: 1, forceDuration: 0 });
    await main.flushDebouncedChatSave();
    expect(main.chat[1].mes).toBe('missing-send-date');
    expect(main.chat[1].send_date).toBeUndefined();
    expect(Object.hasOwn(main.chat[1], 'send_date')).toBe(false);
    expect(Object.hasOwn(main.chat[1], 'gen_started')).toBe(false);
    expect(Object.hasOwn(main.chat[1], 'gen_finished')).toBe(false);
    const persisted1 = JSON.parse(payloads.get('swipe-date-chat').split('\n')[2]);
    expect(Object.hasOwn(persisted1, 'send_date')).toBe(false);
    expect(Object.hasOwn(persisted1, 'gen_started')).toBe(false);
    expect(Object.hasOwn(persisted1, 'gen_finished')).toBe(false);

    // Case 3: swipe_info has send_date: null -> drops send_date identically.
    await main.swipe(null, 'right', { forceMesId: 1, forceDuration: 0 });
    await main.flushDebouncedChatSave();
    expect(main.chat[1].mes).toBe('null-send-date');
    expect(main.chat[1].send_date).toBeUndefined();
    expect(Object.hasOwn(main.chat[1], 'send_date')).toBe(false);
    const persisted2 = JSON.parse(payloads.get('swipe-date-chat').split('\n')[2]);
    expect(Object.hasOwn(persisted2, 'send_date')).toBe(false);

    // Reload and verify 100% parity with live state.
    await openExplicit('swipe-date-chat');
    expect(main.chat[0].mes).toBe('no-info-1');
    expect(main.chat[0].send_date).toBeUndefined();
    expect(main.chat[1].mes).toBe('null-send-date');
    expect(main.chat[1].send_date).toBeUndefined();
    expect(main.chat[1].extra).toEqual({ tag: 2 });

    // Also verify mock-tauri-host directly for missing/null send_date projection parity.
    const hostTarget = { kind: 'character', characterId: 'Review', fileName: 'review-chat' };
    const openedHost = await hostInvoke('open_chat_payload_jsonl', { target: hostTarget, allowNotFound: false });
    await hostInvoke('plugin:resources|close', { rid: openedHost.readerId });
    const added = await hostInvoke('append_chat_message', {
        target: hostTarget,
        messageJson: JSON.stringify({
            name: 'Review',
            is_user: false,
            mes: 'host-s0',
            send_date: '2026-03-01',
            swipe_id: 0,
            swipes: ['host-s0', 'host-s1-no-date', 'host-s2-null-date'],
            swipe_info: [{ send_date: '2026-03-01', extra: {} }, { extra: {} }, { send_date: null, extra: {} }],
            extra: {},
        }),
        expectedRevision: openedHost.revision,
    });
    const sw1 = await hostInvoke('switch_chat_swipe', {
        target: hostTarget,
        msgIdx: 1,
        swipeId: 1,
        expectedRevision: added.revision,
    });
    const readHostLines = async () => {
        const opened = await hostInvoke('open_chat_payload_jsonl', { target: hostTarget, allowNotFound: false });
        const chunks = [];
        while (true) {
            const chunk = await hostInvoke('read_bytes', { rid: opened.readerId, maxBytes: 65536 });
            if (!chunk || chunk.byteLength === 0) break;
            chunks.push(new Uint8Array(chunk));
        }
        await hostInvoke('plugin:resources|close', { rid: opened.readerId });
        return decodeFrames(chunks).split('\n').filter(Boolean).map(line => JSON.parse(line));
    };
    const hostAfter1 = await readHostLines();
    expect(hostAfter1[2].mes).toBe('host-s1-no-date');
    expect(Object.hasOwn(hostAfter1[2], 'send_date')).toBe(false);

    await hostInvoke('switch_chat_swipe', {
        target: hostTarget,
        msgIdx: 1,
        swipeId: 2,
        expectedRevision: sw1.revision,
    });
    const hostAfter2 = await readHostLines();
    expect(hostAfter2[2].mes).toBe('host-s2-null-date');
    expect(Object.hasOwn(hostAfter2[2], 'send_date')).toBe(false);
});

for (const kind of ['character', 'group']) {
    test(`a ${kind} chat opened during a plugin save adopts the committed contents and revision together`, async () => {
        await reset(kind);
        const transport = await load('scripts/chat-payload-transport.js');
        payloadRevisions.set('target-chat', 1);
        const edited = payloads.get('target-chat').split('\n').map(line => JSON.parse(line));
        edited[1].mes = 'plugin update';
        readBytesHook = async () => {
            readBytesHook = undefined;
            const options = { payload: edited, useActiveSessionRevision: false };
            if (kind === 'character') {
                await transport.saveCharacterChatPayload({ ...options, avatarUrl: 'Review.png', fileName: 'target-chat' });
            } else {
                await transport.saveGroupChatPayload({ ...options, id: 'target-chat' });
            }
        };
        await openExplicit('target-chat');
        expect(main.chat[0].mes).toBe('plugin update');
        await main.saveMetadata();
        expect(payloadRevisions.get('target-chat')).toBe(3);
        expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('plugin update');
    });
}

for (const kind of ['character', 'group']) {
    test(`${kind}: plugin writes cannot authorize stale editor contents and stale plugin reads cannot overwrite an edit`, async () => {
        await reset(kind);
        payloadRevisions.set('target-chat', 1);
        await openExplicit('target-chat');
        const prefix = kind === 'character' ? '/api/chats/' : '/api/chats/group/';
        const address = kind === 'character' ? { avatar_url: 'Review.png', file_name: 'target-chat.jsonl' } : { id: 'target-chat' };
        const post = (action, options = {}) => window.fetch(prefix + action, {
            method: 'POST', headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ ...address, ...options }),
        });
        const copy = () => [{ chat_metadata: main.persistedChatMetadata() }, ...main.chat];
        const same = await post('save', { chat: copy() });
        expect(same.headers.get('X-Chat-Revision')).toBe('2');
        expect(await same.json()).toEqual({ ok: true });
        await main.saveMetadata();
        expect(payloadRevisions.get('target-chat')).toBe(3);

        const pluginChat = structuredClone(copy());
        pluginChat[1].mes = 'plugin-only edit';
        const legacy = await post('save', { chat: pluginChat });
        expect(legacy.status).toBe(200);
        const { Popup, POPUP_RESULT } = await load('scripts/popup.js');
        const original = Popup.show.confirm;
        Popup.show.confirm = async () => POPUP_RESULT.NEGATIVE;
        try {
            main.chat[0].mes = 'local edit';
            const editorSave = kind === 'character' ? main.saveChat() : groupChats.saveGroupChat('review-group', false);
            await expect(editorSave).rejects.toMatchObject({ status: 409 });
            expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('plugin-only edit');
        } finally {
            Popup.show.confirm = original;
        }
        await openExplicit('target-chat');
        expect(main.chat[0].mes).toBe('plugin-only edit');
        const response = await post('get');
        const revision = response.headers.get('X-Chat-Revision');
        expect(revision).toBe('4');
        const previous = await response.json();
        expect(previous[1].mes).toBe('plugin-only edit');
        main.chat[0].mes = 'newer editor change';
        await main.saveChatConditional();
        const stale = await post('save', { chat: previous, expected_revision: revision });
        expect(stale.status).toBe(409);
        expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('newer editor change');
    });
}

test('a projection arriving before a plugin acknowledgement cannot authorize stale editor messages', async () => {
    await reset('character');
    payloadRevisions.set('target-chat', 1);
    await openExplicit('target-chat');
    const transport = await load('scripts/chat-payload-transport.js');
    const target = transport.buildCharacterChatTarget({ avatarUrl: 'Review.png', fileName: 'target-chat' });
    onChatCommitted = () => {
        onChatCommitted = undefined;
        payloadRevisions.set('target-chat', 3);
        transport.advanceActiveChatRevision(target, 3);
    };
    const response = await window.fetch('/api/chats/save', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
            avatar_url: 'Review.png', file_name: 'target-chat',
            chat: [{ chat_metadata: main.persistedChatMetadata() }, { ...main.chat[0], mes: 'other history' }],
        }),
    });
    expect(response.status).toBe(200);
    expect(transport.getActiveChatRevision(target)).toBe(1);
    transport.advanceActiveChatRevision(target, 4);
    expect(transport.getActiveChatRevision(target)).toBe(1);
});

test('an editor commit during a legacy plugin upload cannot be silently overwritten', async () => {
    await reset('character');
    payloadRevisions.set('target-chat', 1);
    await openExplicit('target-chat');
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'finish_chunked_commit' && args.request.domain === 'chat') {
            window.__TAURI_INTERNALS__.invoke = invoke;
            entered.resolve();
            await release.promise;
        }
        return invoke(command, args, options);
    };
    const saving = window.fetch('/api/chats/save', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ avatar_url: 'Review.png', file_name: 'target-chat',
            chat: [{ chat_metadata: main.persistedChatMetadata() }, ...main.chat] }),
    });
    try {
        await entered.promise;
        main.chat[0].mes = 'committed while uploading';
        await main.saveChat();
    } finally {
        window.__TAURI_INTERNALS__.invoke = invoke;
        release.resolve();
    }
    expect((await saving).status).toBe(409);
    expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('committed while uploading');
});

test('background flush persists a metadata-only plugin edit before its timer fires', async () => {
    await reset('character');
    const { saveMetadataDebounced } = await load('scripts/extensions.js');
    const { flushLifecycleState } = await load('tauri/main/services/lifecycle/lifecycle-flush-service.js');
    payloadRevisions.set('target-chat', 1);
    await openExplicit('target-chat');
    main.chat_metadata.variables = { score: '42' };
    saveMetadataDebounced();
    await flushLifecycleState('visibilitychange:hidden');
    expect(readHeader('target-chat').chat_metadata.variables).toEqual({ score: '42' });
});

test('a second background flush covers edits made while the first save was awaiting acknowledgement', async () => {
    await reset('character');
    const { flushLifecycleState } = await load('tauri/main/services/lifecycle/lifecycle-flush-service.js');
    payloadRevisions.set('target-chat', 1);
    await openExplicit('target-chat');
    const committed = Promise.withResolvers();
    const acknowledge = Promise.withResolvers();
    onChatCommitted = () => {
        onChatCommitted = undefined;
        committed.resolve();
        return acknowledge.promise;
    };
    main.chat[0].mes = 'first edit';
    main.saveChatDebounced();
    const first = flushLifecycleState('visibilitychange:hidden');
    await committed.promise;
    main.chat[0].mes = 'second edit';
    main.saveChatDebounced();
    const second = flushLifecycleState('visibilitychange:hidden');
    acknowledge.resolve();
    await Promise.all([first, second]);
    expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('second edit');
    expect(revisionConflicts).toBe(0);
});

test('a delayed plugin acknowledgement during character load does not conflict with the next background save', async () => {
    await reset('character');
    const transport = await load('scripts/chat-payload-transport.js');
    const { flushLifecycleState } = await load('tauri/main/services/lifecycle/lifecycle-flush-service.js');
    payloadRevisions.set('target-chat', 1);
    const edited = payloads.get('target-chat').split('\n').map(line => JSON.parse(line));
    edited[1].mes = 'plugin update';
    const committed = Promise.withResolvers();
    const acknowledge = Promise.withResolvers();
    let pluginSave;
    readBytesHook = async (rid) => {
        readBytesHook = undefined;
        onChatCommitted = () => {
            onChatCommitted = undefined;
            committed.resolve(rid);
            return acknowledge.promise;
        };
        pluginSave = transport.saveCharacterChatPayload({
            avatarUrl: 'Review.png', fileName: 'target-chat', payload: edited, useActiveSessionRevision: false,
        });
        await committed.promise;
    };
    const opening = openExplicit('target-chat');
    try {
        const reader = await committed.promise;
        await expect.poll(() => closedResources.includes(reader)).toBe(true);
        expect(main.chat).toHaveLength(0);
        await flushLifecycleState('visibilitychange:hidden');
        expect(payloadRevisions.get('target-chat')).toBe(2);
    } finally {
        acknowledge.resolve();
        await Promise.all([opening, pluginSave]);
    }
    expect(main.chat[0].mes).toBe('plugin update');
    main.chat[0].mes += ' + local edit';
    main.saveChatDebounced();
    await flushLifecycleState('visibilitychange:hidden');
    expect(commitBegins.at(-1)).toMatchObject({ fileName: 'target-chat', expectedRevision: 2, force: false });
    expect(JSON.parse(payloads.get('target-chat').split('\n')[1]).mes).toBe('plugin update + local edit');
    expect(revisionConflicts).toBe(0);
});

test('a repeatedly superseded cold read stops without adopting stale messages or retaining swipe sources', async () => {
    await reset('character');
    coldSwipes.initializeColdSwipes({ cold_swipes_enabled: true });
    const transport = await load('scripts/chat-payload-transport.js');
    const target = transport.buildCharacterChatTarget({ avatarUrl: 'Review.png', fileName: 'target-chat' });
    payloadRevisions.set('target-chat', 1);
    const records = payloads.get('target-chat').split('\n').map(line => JSON.parse(line));
    records[1].tt_swipe_cold = { record: 1 };
    coldPayloads.set('target-chat', records);
    readBytesHook = rid => {
        if (readCountsByRid.get(rid) !== 1) return;
        const revision = payloadRevisions.get('target-chat') + 1;
        payloadRevisions.set('target-chat', revision);
        transport.advanceActiveChatRevision(target, revision);
    };
    try {
        await expect(openExplicit('target-chat')).rejects.toThrow(/changed repeatedly/);
        expect(main.chat).toHaveLength(0);
        expect(transport.getActiveChatRevision(target)).toBeUndefined();
        const sources = sourceIdsByFile.get('target-chat');
        expect(sources).toHaveLength(2);
        for (const source of sources) expect(closedResources).toContain(source);
    } finally {
        readBytesHook = undefined;
        coldSwipes.initializeColdSwipes({ cold_swipes_enabled: false });
    }
});

test('reopening a group chat ignores a delayed read from the previous visit', async () => {
    await reset('group');
    payloadRevisions.set('target-chat', 1);
    await openExplicit('target-chat');
    const entered = Promise.withResolvers();
    const resume = Promise.withResolvers();
    readBytesHook = () => {
        readBytesHook = undefined;
        entered.resolve();
        return resume.promise;
    };
    const slow = groupChats.getGroupChat('review-group');
    try {
        await entered.promise;
        await openExplicit('later-chat');
        payloads.set('target-chat', chatPayload('latest'));
        payloadRevisions.set('target-chat', 2);
        await openExplicit('target-chat');
    } finally {
        resume.resolve();
        await slow;
    }
    expect(main.chat[0].mes).toBe('latest');
    await main.saveMetadata();
    expect(payloadRevisions.get('target-chat')).toBe(3);
});

for (const useColdSwipes of [false, true]) {
    test(`rapid character switch aborts stale getChat stream immediately (${useColdSwipes ? 'cold swipes' : 'normal'})`, async () => {
        await reset('character');
        coldSwipes.initializeColdSwipes({ cold_swipes_enabled: useColdSwipes });
        const transport = await load('scripts/chat-payload-transport.js');

        const makeMultiChunkChat = (name, messages) => {
            const records = [
                { user_name: 'User', character_name: name, chat_metadata: { integrity: crypto.randomUUID() } },
            ];
            for (let i = 0; i < messages; i++) {
                records.push({
                    name,
                    is_user: false,
                    is_system: false,
                    mes: `${name}-msg-${i}-${'payload'.repeat(16)}`,
                    swipe_id: 1,
                    swipes: [`${name}-old-${i}`, `${name}-msg-${i}-${'payload'.repeat(16)}`],
                    swipe_info: [{ extra: {} }, { extra: {} }],
                    send_date: '2026-01-01T12:00:00Z',
                    extra: {},
                });
            }
            return records;
        };

        const slowRecords = makeMultiChunkChat('SlowChar', 12);
        const fastRecords = makeMultiChunkChat('FastChar', 2);
        payloads.set('slow-chat', slowRecords.map(r => JSON.stringify(r)).join('\n'));
        payloads.set('fast-chat', fastRecords.map(r => JSON.stringify(r)).join('\n'));
        payloadRevisions.set('slow-chat', 7);
        payloadRevisions.set('fast-chat', 12);

        if (useColdSwipes) {
            coldPayloads.set('slow-chat', slowRecords.map((r, idx) => idx === 0 ? r : {
                ...r,
                swipes: [null, r.swipes[1]],
                swipe_info: [null, r.swipe_info[1]],
                tt_swipe_cold: { sourceId: -1, record: idx },
            }));
            coldPayloads.set('fast-chat', fastRecords.map((r, idx) => idx === 0 ? r : {
                ...r,
                swipes: [null, r.swipes[1]],
                swipe_info: [null, r.swipe_info[1]],
                tt_swipe_cold: { sourceId: -1, record: idx },
            }));
        }

        main.characters.splice(0, main.characters.length,
            {
                name: 'SlowChar', avatar: 'SlowChar.png', chat: 'slow-chat', shallow: false,
                description: '', personality: '', first_mes: '', scenario: '', mes_example: '', creatorcomment: '',
                create_date: '2026-01-01T12:00:00Z', json_data: '',
                data: { extensions: {}, tags: [], creator_notes: '', creator: '' },
            },
            {
                name: 'FastChar', avatar: 'FastChar.png', chat: 'fast-chat', shallow: false,
                description: '', personality: '', first_mes: '', scenario: '', mes_example: '', creatorcomment: '',
                create_date: '2026-01-01T12:00:00Z', json_data: '',
                data: { extensions: {}, tags: [], creator_notes: '', creator: '' },
            },
        );

        const loadedEvents = [];
        const onChatLoaded = payload => loadedEvents.push(payload?.detail?.character?.avatar ?? null);
        main.eventSource.on(main.event_types.CHAT_LOADED, onChatLoaded);

        const slowReadEntered = Promise.withResolvers();
        const releaseSlowRead = Promise.withResolvers();
        let slowRid;
        readBytesHook = async (rid) => {
            if (slowRid === undefined && readerIdsByFile.get('slow-chat')?.includes(rid)) {
                slowRid = rid;
                slowReadEntered.resolve();
                await releaseSlowRead.promise;
            }
        };

        try {
            main.setCharacterId(0);
            const staleLoad = main.getChat();
            await slowReadEntered.promise;

            // Rapidly switch to character 1 while slow-chat is blocked mid-stream on chunk 1.
            await main.selectCharacterById(1, { chatFile: 'fast-chat' });

            // Release the original in-flight read_bytes promise after switching.
            releaseSlowRead.resolve();
            await staleLoad;

            // Stale load stopped after chunk 1 (never drained the remaining ~25 chunks).
            expect(readCountsByRid.get(slowRid)).toBe(1);
            expect(closedResources.filter(rid => rid === slowRid)).toHaveLength(1);

            if (useColdSwipes) {
                const slowSourceId = sourceIdsByFile.get('slow-chat')[0];
                const fastSourceId = sourceIdsByFile.get('fast-chat')[0];
                expect(closedResources.filter(rid => rid === slowSourceId)).toHaveLength(1);
                expect(closedResources).not.toContain(fastSourceId);
                expect(swipeSources.has(fastSourceId)).toBe(true);
            }

            // No false error toast, CHAT_LOADED fired only for FastChar, active chat & revision belong to FastChar.
            expect(errors).toEqual([]);
            expect(loadedEvents).toEqual(['FastChar.png']);
            expect(main.chat[0].name).toBe('FastChar');
            expect(transport.getActiveChatRevision({ kind: 'character', characterId: 'FastChar', fileName: 'fast-chat' })).toBe(12);
            expect(transport.getActiveChatRevision({ kind: 'character', characterId: 'SlowChar', fileName: 'slow-chat' })).toBeUndefined();
        } finally {
            releaseSlowRead.resolve();
            readBytesHook = undefined;
            main.eventSource.removeListener(main.event_types.CHAT_LOADED, onChatLoaded);
        }
    });
}
