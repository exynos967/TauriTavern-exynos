import { installHostIdentity, HOSTS } from './helpers/host-identity.mjs';
import assert from 'node:assert/strict';
import test from 'node:test';

import {
    acceptActiveChatRevision,
    captureActiveChatRevisionSession,
    clearActiveChatRevision,
    commitChatMetadata,
    commitChatMetadataExtension,
    commitChatPayload,
    discardPayloadRevision,
    getActiveChatRevision,
    getPayloadRevision,
    isActiveChatRevisionSession,
} from '../src/scripts/tauri/chat/commit.js';
import {
    loadCharacterChatPayload,
    loadGroupChatPayload,
    saveCharacterChatMetadata,
    saveCharacterChatPayload,
} from '../src/scripts/tauri/chat/transport.js';
import { jsonResponse } from '../src/tauri/main/http-utils.js';
import { stripJsonl } from '../src/tauri/main/kernel/chat-utils.js';
import { createRouteRegistry } from '../src/tauri/main/router.js';
import { registerChatRoutes } from '../src/tauri/main/routes/chat-routes.js';

const SESSION_ID = '10000000-0000-4000-8000-000000000001';
const TARGET = Object.freeze({
    kind: 'character',
    characterId: 'Alice',
    fileName: 'Story',
});

function installRuntime(identity, invoke) {
    const previousWindow = globalThis.window;
    const restoreIdentity = installHostIdentity(identity);
    globalThis.window = { __TAURI__: { core: { invoke } } };
    return () => {
        restoreIdentity();
        if (previousWindow === undefined) {
            delete globalThis.window;
        } else {
            globalThis.window = previousWindow;
        }
    };
}

function createCommitHost({
    maxFrameBytes = 4,
    onAppend,
    expectedColdSourceId,
    finishError,
    abortError,
    expectedTarget = TARGET,
} = {}) {
    const calls = [];
    const frames = [];

    return {
        calls,
        frames,
        invoke: async (command, args, options) => {
            calls.push({ command, args, options });

            if (command === 'begin_chat_commit') {
                assert.deepEqual(args.target, expectedTarget);
                if (expectedColdSourceId !== undefined) assert.equal(args.operation.coldSourceId, expectedColdSourceId);
                return { sessionId: SESSION_ID, maxFrameBytes };
            }

            if (command === 'append_chat_commit_chunk') {
                assert.equal(options?.headers?.['session-id'], SESSION_ID);
                const offset = Number(options?.headers?.offset);
                const bytes = options?.headers?.['chunk-encoding'] === 'base64'
                    ? new Uint8Array(Buffer.from(args.data, 'base64'))
                    : args;
                frames.push({ offset, bytes });
                return onAppend
                    ? onAppend({ offset, bytes, index: frames.length - 1 })
                    : offset + bytes.byteLength;
            }

            if (command === 'finish_chat_commit') {
                assert.equal(args.sessionId, SESSION_ID);
                if (finishError) {
                    throw finishError;
                }
                return undefined;
            }

            if (command === 'abort_chat_commit') {
                assert.equal(args.sessionId, SESSION_ID);
                if (abortError) {
                    throw abortError;
                }
                return undefined;
            }

            throw new Error(`Unexpected command: ${command}`);
        },
    };
}

function commit(payload) {
    return commitChatPayload({
        target: TARGET,
        payload,
        force: false,
        commitReason: 'mutation',
    });
}

test('metadata saves capture nested values before asynchronous transport', async () => {
    const release = Promise.withResolvers();
    const host = createCommitHost();
    const restore = installRuntime(HOSTS.windows, async (...args) => {
        await release.promise;
        return host.invoke(...args);
    });
    const chatMetadata = { variables: { score: 1 } };
    try {
        const pending = commitChatMetadata({ target: TARGET, chatMetadata });
        chatMetadata.variables.score = 2;
        release.resolve();
        await pending;
        assert.deepEqual(JSON.parse(Buffer.concat(host.frames.map(frame => frame.bytes)).toString()), {
            variables: { score: 1 },
        });
    } finally {
        restore();
    }
});

test('chat transport preserves UTF-8 across bounded native and Android frames', async () => {
    const payload = [{ chat_metadata: {} }, { mes: '你好 👋\nnext line'.repeat(20) }, {}];
    for (const identity of [HOSTS.windows, HOSTS.android]) {
        const host = createCommitHost({ maxFrameBytes: 7 });
        const restore = installRuntime(identity, host.invoke);
        try {
            await commit(payload);
            assert.ok(host.frames.every(frame => frame.bytes.byteLength <= 7));
            let offset = 0;
            for (const frame of host.frames) {
                assert.equal(frame.offset, offset);
                offset += frame.bytes.byteLength;
            }
            const appends = host.calls.filter(call => call.command === 'append_chat_commit_chunk');
            assert.ok(appends.every(call => identity.platform === 'android'
                ? typeof call.args.data === 'string'
                : call.args instanceof Uint8Array));
            assert.equal(Buffer.concat(host.frames.map(frame => frame.bytes)).toString(), payload.map(JSON.stringify).join('\n'));
        } finally {
            restore();
        }
    }
});

test('chat save snapshots nested values and keeps one frame in flight', async () => {
    let releaseFirst;
    let markStarted;
    const started = new Promise((resolve) => { markStarted = resolve; });
    const host = createCommitHost({
        onAppend: ({ offset, bytes, index }) => index === 0
            ? new Promise((resolve) => {
                releaseFirst = () => resolve(offset + bytes.byteLength);
                markStarted();
            })
            : offset + bytes.byteLength,
    });
    const restore = installRuntime(HOSTS.android, host.invoke);
    const payload = [
        { chat_metadata: { integrity: '10000000-0000-4000-8000-000000000002', variables: { score: 1 } } },
        { mes: 'first message', extra: { extension: { enabled: true } } },
        { mes: 'last message', swipes: ['original swipe'] },
    ];
    const expected = payload.map(entry => JSON.stringify(entry)).join('\n');

    try {
        const pending = commit(payload);
        payload[0].chat_metadata.variables.score = 2;
        payload[1].extra.extension.enabled = false;
        await started;
        assert.equal(host.frames.length, 1);
        payload[2].swipes[0] = 'changed while sending';
        payload.push({ mes: 'new message' });

        releaseFirst();
        await pending;
        assert.equal(
            Buffer.concat(host.frames.map(frame => Buffer.from(frame.bytes))).toString(),
            expected,
        );
    } finally {
        restore();
    }
});

test('chat payload commit aborts ACK failures', async () => {
    const host = createCommitHost({
        onAppend: ({ offset, bytes }) => offset + bytes.byteLength + 1,
    });
    const restore = installRuntime(HOSTS.macos, host.invoke);

    try {
        await assert.rejects(() => commit([{ mes: '012345' }]), /unexpected offset/i);
        assert.equal(host.calls.filter((call) => call.command === 'abort_chat_commit').length, 1);
    } finally {
        restore();
    }
});

test('chat payload commit surfaces abort failure with the original error', async () => {
    const host = createCommitHost({
        onAppend: () => { throw new Error('append failed'); },
        abortError: new Error('abort failed'),
    });
    const restore = installRuntime(HOSTS.macos, host.invoke);

    try {
        await assert.rejects(
            () => commit([{ mes: 'failure' }]),
            (error) => error instanceof AggregateError
                && error.errors.some((cause) => cause.message === 'append failed')
                && error.errors.some((cause) => cause.message === 'abort failed'),
        );
    } finally {
        restore();
    }
});

for (const route of [
    {
        path: '/api/chats/save',
        body: { ch_name: 'Alice', avatar_url: 'Alice.png', file_name: 'Story' },
        target: TARGET,
        failure: 'Failed to save chat',
    },
    {
        path: '/api/chats/group/save',
        body: { id: 'Story' },
        target: { kind: 'group', chatId: 'Story' },
        failure: 'Failed to save group chat',
    },
]) {
    test(`${route.path} preserves save responses and distinguishes integrity from other failures`, async () => {
        const router = createRouteRegistry();
        registerChatRoutes(router, {
            stripJsonl,
            resolveCharacterId: async () => 'Alice',
        }, { jsonResponse });

        for (const scenario of [
            { status: 200, body: { ok: true } },
            {
                status: 400,
                body: { error: 'integrity' },
                finishError: { BadRequest: 'integrity' },
            },
            {
                status: 409,
                body: { error: 'conflict', details: 'Conflict: stale revision' },
                finishError: { Conflict: 'stale revision' },
            },
            {
                status: 500,
                body: { error: route.failure, details: 'Internal server error: Could not read integrity metadata' },
                finishError: { InternalServerError: 'Could not read integrity metadata' },
            },
        ]) {
            const host = createCommitHost({ finishError: scenario.finishError, expectedTarget: route.target });
            const restore = installRuntime(HOSTS.macos, host.invoke);

            try {
                const response = await router.handle({
                    method: 'POST',
                    path: route.path,
                    body: { ...route.body, chat: [{ chat_metadata: { integrity: '10000000-0000-4000-8000-000000000002' } }, { mes: 'saved' }] },
                });
                assert.equal(response.status, scenario.status);
                assert.deepEqual(await response.json(), scenario.body);
            } finally {
                restore();
            }
        }
    });
}

test('cold commit captures source references before asynchronous transport', async () => {
    const payload = [{ chat_metadata:{}, tt_swipe_cold:{opaque_header_field:true} }, {mes:'active',swipe_id:1,swipes:[null,'active'],swipe_info:[null,{}],tt_swipe_cold:{sourceId:7,record:3}}];
    const host = createCommitHost({ expectedColdSourceId:7 });
    const restore = installRuntime(HOSTS.windows, host.invoke);
    try {
        const pending = commit(payload);
        payload[1].tt_swipe_cold.sourceId = 99;
        payload[1].mes = 'later';
        await pending;
        const sent = Buffer.concat(host.frames.map(frame => Buffer.from(frame.bytes))).toString();
        assert.deepEqual(JSON.parse(sent.split('\n')[0]), payload[0]);
        const message = JSON.parse(sent.split('\n')[1]);
        assert.equal(message.tt_swipe_cold.sourceId, 7);
        assert.equal(message.mes, 'active');
    } finally { restore(); }
});

test('chat transport binds revision to accepted snapshot and propagates Conflict (409)', async () => {
    const target = { kind: 'character', characterId: 'Alice', fileName: 'OccStory' };
    clearActiveChatRevision();
    let currentRevision = 2;
    const seenExpectedRevisions = [];
    const encoder = new TextEncoder();
    const streams = new Map();
    let nextRid = 100;

    const restore = installRuntime(HOSTS.macos, async (command, args, options) => {
        if (command === 'open_chat_payload_jsonl') {
            const rid = nextRid++;
            streams.set(rid, [
                encoder.encode('{"chat_metadata":{"integrity":"occ-1"}}\n{"mes":"v2"}\n'),
                new Uint8Array(0),
            ]);
            return { readerId: rid, revision: currentRevision };
        }
        if (command === 'read_bytes') {
            return streams.get(args.rid).shift();
        }
        if (command === 'plugin:resources|close') {
            streams.delete(args.rid);
            return;
        }
        if (command === 'begin_chat_commit') {
            seenExpectedRevisions.push(args.expectedRevision);
            return { sessionId: SESSION_ID, maxFrameBytes: 4096 };
        }
        if (command === 'append_chat_commit_chunk') {
            return Number(options?.headers?.offset) + args.byteLength;
        }
        if (command === 'finish_chat_commit') {
            const expected = seenExpectedRevisions.at(-1);
            if (expected !== currentRevision) {
                throw { Conflict: `Chat revision conflict: expected ${expected}, current ${currentRevision}` };
            }
            currentRevision += 1;
            return { revision: currentRevision };
        }
        if (command === 'abort_chat_commit') {
            return undefined;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    try {
        const loaded = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'OccStory' });
        assert.equal(loaded.length, 2);
        // Reading alone must never mutate the active chat baseline.
        assert.equal(getPayloadRevision(loaded, target), 2);
        assert.equal(getActiveChatRevision(target), undefined);

        assert.equal(acceptActiveChatRevision(target, loaded), 2);
        assert.equal(getActiveChatRevision(target), 2);

        const res1 = await saveCharacterChatPayload({
            characterName: 'Alice',
            fileName: 'OccStory',
            payload: [{ chat_metadata: { integrity: 'occ-1' } }, { mes: 'v3' }],
        });
        assert.equal(res1.revision, 3);
        assert.equal(getActiveChatRevision(target), 3);
        assert.deepEqual(seenExpectedRevisions, [2]);

        // Simulate concurrent writer advancing SQLite revision to 4.
        currentRevision = 4;
        await assert.rejects(
            () => saveCharacterChatPayload({
                characterName: 'Alice',
                fileName: 'OccStory',
                payload: [{ chat_metadata: { integrity: 'occ-1' } }, { mes: 'stale' }],
            }),
            (error) => error?.code === 'conflict' && error?.status === 409 && /Conflict:/.test(error.message),
        );
        // Active session revision must NOT advance on Conflict.
        assert.equal(getActiveChatRevision(target), 3);
        assert.deepEqual(seenExpectedRevisions, [2, 3]);
    } finally {
        clearActiveChatRevision();
        restore();
    }
});

test('A-02: side-channel export and payload reads never overwrite the active editor revision baseline', async () => {
    const target = { kind: 'character', characterId: 'Alice', fileName: 'ExportStory' };
    const groupTarget = { kind: 'group', chatId: 'GroupExport' };
    clearActiveChatRevision();
    let diskRevision = 2;
    let groupDiskRevision = 7;
    const seenExpectedRevisions = [];
    const encoder = new TextEncoder();
    const streams = new Map();
    let nextRid = 200;

    const restore = installRuntime(HOSTS.macos, async (command, args, options) => {
        if (command === 'open_chat_payload_jsonl') {
            const rid = nextRid++;
            const isGroup = args.target.kind === 'group';
            const rev = isGroup ? groupDiskRevision : diskRevision;
            streams.set(rid, [
                encoder.encode(`{"chat_metadata":{"integrity":"exp-1"}}\n{"mes":"rev-${rev}"}\n`),
                new Uint8Array(0),
            ]);
            return { readerId: rid, revision: rev };
        }
        if (command === 'read_bytes') {
            return streams.get(args.rid).shift();
        }
        if (command === 'plugin:resources|close') {
            streams.delete(args.rid);
            return;
        }
        if (command === 'begin_chat_commit') {
            seenExpectedRevisions.push(args.expectedRevision);
            return { sessionId: SESSION_ID, maxFrameBytes: 4096 };
        }
        if (command === 'append_chat_commit_chunk') {
            return Number(options?.headers?.offset) + args.byteLength;
        }
        if (command === 'finish_chat_commit') {
            const expected = seenExpectedRevisions.at(-1);
            if (expected !== diskRevision) {
                throw { Conflict: `Chat revision conflict: expected ${expected}, current ${diskRevision}` };
            }
            diskRevision += 1;
            return { revision: diskRevision };
        }
        if (command === 'abort_chat_commit') {
            return undefined;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const router = createRouteRegistry();
    registerChatRoutes(router, {
        stripJsonl,
        resolveCharacterId: async () => 'Alice',
        exportChatAsText: payload => payload.map(record => record.mes || '').join('\n'),
    }, { jsonResponse });

    try {
        // Active editor loads and accepts revision 2.
        const activePayload = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ExportStory' });
        acceptActiveChatRevision(target, activePayload);
        assert.equal(getActiveChatRevision(target), 2);

        // External writer advances the same chat to revision 5 on disk.
        diskRevision = 5;

        // Export route reads the higher revision (5) for the same target.
        const exportResp = await router.handle({
            method: 'POST',
            path: '/api/chats/export',
            body: { ch_name: 'Alice', avatar_url: 'Alice.png', file: 'ExportStory', format: 'jsonl' },
        });
        assert.equal(exportResp.status, 200);
        // Active editor baseline must remain pinned at 2.
        assert.equal(getActiveChatRevision(target), 2);

        // Direct side-channel character/group reads also must not touch the active baseline.
        const sideChar = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ExportStory' });
        assert.equal(getPayloadRevision(sideChar, target), 5);
        assert.equal(getActiveChatRevision(target), 2);
        const sideGroup = await loadGroupChatPayload({ id: 'GroupExport' });
        assert.equal(getPayloadRevision(sideGroup, groupTarget), 7);
        assert.equal(getActiveChatRevision(target), 2);
        assert.equal(getActiveChatRevision(groupTarget), undefined);

        // Saving stale editor content must still send expectedRevision=2 and reject with 409 Conflict.
        await assert.rejects(
            () => saveCharacterChatPayload({
                characterName: 'Alice',
                fileName: 'ExportStory',
                payload: [{ chat_metadata: { integrity: 'exp-1' } }, { mes: 'stale editor body' }],
            }),
            (error) => error?.code === 'conflict' && error?.status === 409,
        );
        assert.deepEqual(seenExpectedRevisions, [2]);
        assert.equal(getActiveChatRevision(target), 2);
    } finally {
        clearActiveChatRevision();
        restore();
    }
});

test('A-03: failed, corrupted, or discarded chat reads and in-flight chat switches never pollute active revision', async () => {
    const activeTarget = { kind: 'character', characterId: 'Alice', fileName: 'ActiveStory' };
    const otherTarget = { kind: 'character', characterId: 'Alice', fileName: 'OtherStory' };
    clearActiveChatRevision();
    const encoder = new TextEncoder();
    const streams = new Map();
    let nextRid = 300;
    let mode = 'valid-active';
    const commitGate = Promise.withResolvers();
    const commitStarted = Promise.withResolvers();

    const restore = installRuntime(HOSTS.macos, async (command, args, options) => {
        if (command === 'open_chat_payload_jsonl') {
            const rid = nextRid++;
            if (mode === 'valid-active') {
                streams.set(rid, [encoder.encode('{"chat_metadata":{}}\n{"mes":"v4"}\n'), new Uint8Array(0)]);
                return { readerId: rid, revision: 4 };
            }
            if (mode === 'corrupt-jsonl') {
                streams.set(rid, [encoder.encode('{broken-jsonl'), new Uint8Array(0)]);
                return { readerId: rid, revision: 9 };
            }
            if (mode === 'stream-error') {
                streams.set(rid, [new Error('read stream aborted')]);
                return { readerId: rid, revision: 10 };
            }
            if (mode === 'discarded-newer') {
                streams.set(rid, [encoder.encode('{"chat_metadata":{}}\n{"mes":"v11"}\n'), new Uint8Array(0)]);
                return { readerId: rid, revision: 11 };
            }
            if (mode === 'other-chat') {
                streams.set(rid, [encoder.encode('{"chat_metadata":{}}\n{"mes":"other"}\n'), new Uint8Array(0)]);
                return { readerId: rid, revision: 1 };
            }
        }
        if (command === 'read_bytes') {
            const next = streams.get(args.rid).shift();
            if (next instanceof Error) throw next;
            return next;
        }
        if (command === 'plugin:resources|close') {
            streams.delete(args.rid);
            return;
        }
        if (command === 'begin_chat_commit') {
            return { sessionId: SESSION_ID, maxFrameBytes: 4096 };
        }
        if (command === 'append_chat_commit_chunk') {
            return Number(options?.headers?.offset) + args.byteLength;
        }
        if (command === 'finish_chat_commit') {
            commitStarted.resolve();
            await commitGate.promise;
            return { revision: 5 };
        }
        if (command === 'abort_chat_commit') {
            return undefined;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    try {
        const active = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ActiveStory' });
        acceptActiveChatRevision(activeTarget, active);
        assert.equal(getActiveChatRevision(activeTarget), 4);

        // Corrupted JSONL parse failure must not overwrite revision 4 with 9.
        mode = 'corrupt-jsonl';
        await assert.rejects(
            () => loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ActiveStory' }),
            /Invalid JSONL/,
        );
        assert.equal(getActiveChatRevision(activeTarget), 4);

        // Mid-stream read error must not overwrite revision 4 with 10.
        mode = 'stream-error';
        await assert.rejects(
            () => loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ActiveStory' }),
            /read stream aborted/,
        );
        assert.equal(getActiveChatRevision(activeTarget), 4);

        // Completed read discarded after chat switch must not overwrite revision 4 with 11.
        mode = 'discarded-newer';
        const discarded = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ActiveStory' });
        assert.equal(getPayloadRevision(discarded, activeTarget), 11);
        discardPayloadRevision(discarded);
        assert.equal(getPayloadRevision(discarded, activeTarget), undefined);
        assert.equal(getActiveChatRevision(activeTarget), 4);

        // Switching chats while a commit for ActiveStory is in flight must not pollute OtherStory's baseline.
        const inFlightSave = saveCharacterChatPayload({
            characterName: 'Alice',
            fileName: 'ActiveStory',
            payload: [{ chat_metadata: {} }, { mes: 'v5' }],
        });
        await commitStarted.promise;

        mode = 'other-chat';
        const other = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'OtherStory' });
        acceptActiveChatRevision(otherTarget, other);
        assert.equal(getActiveChatRevision(otherTarget), 1);
        assert.equal(getActiveChatRevision(activeTarget), undefined);

        commitGate.resolve();
        await inFlightSave;
        assert.equal(getActiveChatRevision(otherTarget), 1);
        assert.equal(getActiveChatRevision(activeTarget), undefined);
    } finally {
        commitGate.resolve();
        clearActiveChatRevision();
        restore();
    }
});

test('R3-03: queued saves freeze session identity across same-chat reload and chat switches without borrowing newer revisions or downgrading to unconditional writes', async () => {
    const targetA = { kind: 'character', characterId: 'Alice', fileName: 'ChatA' };
    const targetB = { kind: 'character', characterId: 'Alice', fileName: 'ChatB' };
    clearActiveChatRevision();

    const revisionsByFile = new Map([
        ['ChatA', 1],
        ['ChatB', 10],
    ]);
    const savedBodies = new Map([
        ['ChatA', 'v1'],
        ['ChatB', 'b-v10'],
    ]);
    const commitCalls = [];
    const activeSessions = new Map();
    const encoder = new TextEncoder();
    const streams = new Map();
    let nextRid = 400;
    let nextSession = 1;

    const restore = installRuntime(HOSTS.macos, async (command, args, options) => {
        if (command === 'open_chat_payload_jsonl') {
            const fileName = args.target.fileName;
            const rid = nextRid++;
            const rev = revisionsByFile.get(fileName);
            const body = savedBodies.get(fileName);
            streams.set(rid, [
                encoder.encode(`{"chat_metadata":{"integrity":"${fileName}"}}\n{"mes":"${body}"}\n`),
                new Uint8Array(0),
            ]);
            return { readerId: rid, revision: rev };
        }
        if (command === 'read_bytes') {
            return streams.get(args.rid).shift();
        }
        if (command === 'plugin:resources|close') {
            streams.delete(args.rid);
            return;
        }
        if (command === 'begin_chat_commit') {
            const sid = `sess-${nextSession++}`;
            const record = {
                fileName: args.target.fileName,
                kind: args.operation.kind,
                expectedRevision: args.expectedRevision,
                frames: [],
            };
            commitCalls.push(record);
            activeSessions.set(sid, record);
            return { sessionId: sid, maxFrameBytes: 4096 };
        }
        if (command === 'append_chat_commit_chunk') {
            const rec = activeSessions.get(options?.headers?.['session-id']);
            rec.frames.push(new Uint8Array(args));
            return Number(options?.headers?.offset) + args.byteLength;
        }
        if (command === 'finish_chat_commit') {
            const rec = activeSessions.get(args.sessionId);
            activeSessions.delete(args.sessionId);
            const currentRev = revisionsByFile.get(rec.fileName);
            if (rec.expectedRevision !== undefined && rec.expectedRevision !== currentRev) {
                throw { Conflict: `Chat revision conflict: expected ${rec.expectedRevision}, current ${currentRev}` };
            }
            const nextRev = currentRev + 1;
            revisionsByFile.set(rec.fileName, nextRev);
            if (rec.kind === 'payload') {
                const text = Buffer.concat(rec.frames.map(f => Buffer.from(f))).toString();
                const lines = text.split('\n').filter(Boolean);
                savedBodies.set(rec.fileName, JSON.parse(lines[1]).mes);
            }
            return { revision: nextRev };
        }
        if (command === 'abort_chat_commit') {
            activeSessions.delete(args.sessionId);
            return undefined;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    try {
        // 1. Open ChatA as Session S1 (A@1) and capture frozen session handle at enqueue time.
        const loadedS1 = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ChatA' });
        acceptActiveChatRevision(targetA, loadedS1);
        assert.equal(getActiveChatRevision(targetA), 1);

        const sessionS1 = captureActiveChatRevisionSession(targetA);
        assert.ok(sessionS1);
        assert.equal(sessionS1.getExpectedRevision(), 1);
        assert.equal(isActiveChatRevisionSession(sessionS1), true);

        // 2. While S1's queued save is blocked, external writer updates ChatA -> A@2 and UI reloads as S2 (A@2).
        revisionsByFile.set('ChatA', 2);
        savedBodies.set('ChatA', 'server-v2');
        const loadedS2 = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ChatA' });
        acceptActiveChatRevision(targetA, loadedS2);
        assert.equal(getActiveChatRevision(targetA), 2);
        assert.equal(isActiveChatRevisionSession(sessionS1), false);
        assert.equal(sessionS1.getExpectedRevision(), 1);

        // 3. Releasing S1's old payload, metadata, and extension saves MUST send S1's expectedRevision=1
        // (never borrow S2's 2, never downgrade to undefined), be rejected with 409, and leave S2 untouched.
        await assert.rejects(
            () => saveCharacterChatPayload({
                characterName: 'Alice',
                fileName: 'ChatA',
                payload: [{ chat_metadata: { integrity: 'ChatA' } }, { mes: 'stale-s1' }],
                revisionSession: sessionS1,
            }),
            (error) => error?.code === 'conflict' && error?.status === 409,
        );
        await assert.rejects(
            () => saveCharacterChatMetadata({
                characterName: 'Alice',
                fileName: 'ChatA',
                chatMetadata: { integrity: 'ChatA', stale: true },
                revisionSession: sessionS1,
            }),
            (error) => error?.code === 'conflict' && error?.status === 409,
        );
        await assert.rejects(
            () => commitChatMetadataExtension({
                target: targetA,
                namespace: 'ext',
                value: { stale: true },
                revisionSession: sessionS1,
            }),
            (error) => error?.code === 'conflict' && error?.status === 409,
        );

        assert.deepEqual(
            commitCalls.map(c => ({ fileName: c.fileName, kind: c.kind, expectedRevision: c.expectedRevision })),
            [
                { fileName: 'ChatA', kind: 'payload', expectedRevision: 1 },
                { fileName: 'ChatA', kind: 'metadata', expectedRevision: 1 },
                { fileName: 'ChatA', kind: 'metadataExtension', expectedRevision: 1 },
            ],
        );
        assert.equal(revisionsByFile.get('ChatA'), 2);
        assert.equal(savedBodies.get('ChatA'), 'server-v2');
        assert.equal(getActiveChatRevision(targetA), 2);

        // 4. Chained queued saves in S2 capture the same S2 session and advance 2 -> 3 -> 4 cleanly.
        const sessionS2First = captureActiveChatRevisionSession(targetA);
        const sessionS2Second = captureActiveChatRevisionSession(targetA);
        assert.equal(sessionS2First.sessionToken, sessionS2Second.sessionToken);

        await saveCharacterChatPayload({
            characterName: 'Alice',
            fileName: 'ChatA',
            payload: [{ chat_metadata: { integrity: 'ChatA' } }, { mes: 's2-write-1' }],
            revisionSession: sessionS2First,
        });
        assert.equal(getActiveChatRevision(targetA), 3);

        // 5. Switch active chat to ChatB (B@10) BEFORE S2's second queued save executes.
        const loadedB = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ChatB' });
        acceptActiveChatRevision(targetB, loadedB);
        assert.equal(getActiveChatRevision(targetB), 10);
        assert.equal(getActiveChatRevision(targetA), undefined);

        // S2's second queued save MUST keep expectedRevision=3 (never undefined, never B's 10) and not pollute ChatB.
        await saveCharacterChatPayload({
            characterName: 'Alice',
            fileName: 'ChatA',
            payload: [{ chat_metadata: { integrity: 'ChatA' } }, { mes: 's2-write-2' }],
            revisionSession: sessionS2Second,
        });
        assert.equal(commitCalls.at(-1).fileName, 'ChatA');
        assert.equal(commitCalls.at(-1).expectedRevision, 3);
        assert.equal(revisionsByFile.get('ChatA'), 4);
        assert.equal(savedBodies.get('ChatA'), 's2-write-2');
        assert.equal(revisionsByFile.get('ChatB'), 10);
        assert.equal(savedBodies.get('ChatB'), 'b-v10');
        assert.equal(getActiveChatRevision(targetB), 10);
        assert.equal(getActiveChatRevision(targetA), undefined);
    } finally {
        clearActiveChatRevision();
        restore();
    }
});
