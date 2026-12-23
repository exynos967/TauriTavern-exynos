import { installHostIdentity, HOSTS } from './helpers/host-identity.mjs';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

import {
    acceptActiveChatRevision,
    advanceActiveChatRevision,
    appendChatMessageCommit,
    attachPayloadRevision,
    captureActiveChatRevisionSession,
    clearActiveChatRevision,
    commitChatMetadata,
    commitChatMetadataExtension,
    commitChatPayload,
    deleteChatMessagesCommit,
    discardPayloadRevision,
    getActiveChatRevision,
    getPayloadRevision,
    isActiveChatRevisionSession,
    isSameRevisionTarget,
    switchChatSwipeCommit,
    updateChatMessageCommit,
    updateChatMetadataDirect,
} from '../src/scripts/tauri/chat/commit.js';
import {
    appendChatMessageCommit as transportAppendChatMessageCommit,
    deleteChatMessagesCommit as transportDeleteChatMessagesCommit,
    loadCharacterChatPayload,
    loadGroupChatPayload,
    saveCharacterChatMetadata,
    saveCharacterChatPayload,
    saveGroupChatPayload,
    switchChatSwipeCommit as transportSwitchChatSwipeCommit,
    updateChatMessageCommit as transportUpdateChatMessageCommit,
    updateChatMetadataDirect as transportUpdateChatMetadataDirect,
} from '../src/scripts/tauri/chat/transport.js';
import { exportChatPayload } from '../src/scripts/tauri/ipc/chat-ops-ipc.js';
import { stripJsonl } from '../src/tauri/main/kernel/chat-utils.js';

const SESSION_ID = '10000000-0000-4000-8000-000000000001';
const TARGET = Object.freeze({
    kind: 'character',
    characterId: 'Alice',
    fileName: 'Story',
});

function installRuntime(identity, invoke) {
    const previousWindow = globalThis.window;
    const restoreIdentity = installHostIdentity(identity);
    globalThis.window = { __TAURI_INTERNALS__: { invoke } };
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

            if (command === 'begin_chunked_commit') {
                assert.equal(args?.request?.domain, 'chat');
                assert.deepEqual(args.request.target, expectedTarget);
                if (expectedColdSourceId !== undefined) assert.equal(args.request.operation.coldSourceId, expectedColdSourceId);
                return { sessionId: SESSION_ID, maxFrameBytes };
            }

            if (command === 'append_chunked_commit_chunk') {
                assert.equal(options?.headers?.['commit-domain'], 'chat');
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

            if (command === 'finish_chunked_commit') {
                assert.equal(args?.request?.domain, 'chat');
                assert.equal(args.request.sessionId, SESSION_ID);
                if (finishError) {
                    throw finishError;
                }
                return undefined;
            }

            if (command === 'abort_chunked_commit') {
                assert.equal(args?.request?.domain, 'chat');
                assert.equal(args.request.sessionId, SESSION_ID);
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
            const appends = host.calls.filter(call => call.command === 'append_chunked_commit_chunk');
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
        assert.equal(host.calls.filter((call) => call.command === 'abort_chunked_commit').length, 1);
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

for (const saveCase of [
    {
        name: 'saveCharacterChatPayload',
        target: TARGET,
        save: (payload) => saveCharacterChatPayload({
            characterName: 'Alice',
            avatarUrl: 'Alice.png',
            fileName: 'Story',
            payload,
            useActiveSessionRevision: false,
        }),
    },
    {
        name: 'saveGroupChatPayload',
        target: { kind: 'group', chatId: 'Story' },
        save: (payload) => saveGroupChatPayload({
            id: 'Story',
            payload,
            useActiveSessionRevision: false,
        }),
    },
]) {
    test(`${saveCase.name} preserves save outcomes and distinguishes integrity and conflict from other failures`, async () => {
        const chatPayload = [
            { chat_metadata: { integrity: '10000000-0000-4000-8000-000000000002' } },
            { mes: 'saved' },
        ];

        for (const scenario of [
            { expectOk: true },
            {
                finishError: { BadRequest: 'integrity' },
                assertError: (error) => error?.code === 'integrity' && error?.message === 'integrity',
            },
            {
                finishError: { Conflict: 'stale revision' },
                assertError: (error) => error?.code === 'conflict' && error?.status === 409 && error?.message === 'Conflict: stale revision',
            },
            {
                finishError: { InternalServerError: 'Could not read integrity metadata' },
                assertError: (error) => error?.code === undefined && error?.message === 'Internal server error: Could not read integrity metadata',
            },
        ]) {
            const host = createCommitHost({ finishError: scenario.finishError, expectedTarget: saveCase.target });
            const restore = installRuntime(HOSTS.macos, host.invoke);

            try {
                if (scenario.expectOk) {
                    await saveCase.save(chatPayload);
                } else {
                    await assert.rejects(() => saveCase.save(chatPayload), scenario.assertError);
                }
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
        if (command === 'begin_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            seenExpectedRevisions.push(args.request.expectedRevision);
            return { sessionId: SESSION_ID, maxFrameBytes: 4096 };
        }
        if (command === 'append_chunked_commit_chunk') {
            assert.equal(options?.headers?.['commit-domain'], 'chat');
            return Number(options?.headers?.offset) + args.byteLength;
        }
        if (command === 'finish_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            const expected = seenExpectedRevisions.at(-1);
            if (expected !== currentRevision) {
                throw { Conflict: `Chat revision conflict: expected ${expected}, current ${currentRevision}` };
            }
            currentRevision += 1;
            return { revision: currentRevision };
        }
        if (command === 'abort_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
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
        if (command === 'begin_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            seenExpectedRevisions.push(args.request.expectedRevision);
            return { sessionId: SESSION_ID, maxFrameBytes: 4096 };
        }
        if (command === 'append_chunked_commit_chunk') {
            assert.equal(options?.headers?.['commit-domain'], 'chat');
            return Number(options?.headers?.offset) + args.byteLength;
        }
        if (command === 'finish_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            const expected = seenExpectedRevisions.at(-1);
            if (expected !== diskRevision) {
                throw { Conflict: `Chat revision conflict: expected ${expected}, current ${diskRevision}` };
            }
            diskRevision += 1;
            return { revision: diskRevision };
        }
        if (command === 'abort_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            return undefined;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    try {
        // Active editor loads and accepts revision 2.
        const activePayload = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'ExportStory' });
        acceptActiveChatRevision(target, activePayload);
        assert.equal(getActiveChatRevision(target), 2);

        // External writer advances the same chat to revision 5 on disk.
        diskRevision = 5;

        // Export IPC reads the higher revision (5) for the same target.
        const exportResult = await exportChatPayload(
            { ch_name: 'Alice', avatar_url: 'Alice.png', file: 'ExportStory', format: 'jsonl' },
            {
                stripJsonl,
                resolveCharacterId: async () => 'Alice',
                exportChatAsText: payload => payload.map(record => record.mes || '').join('\n'),
            },
        );
        assert.match(exportResult.result, /"rev-5"/);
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
        if (command === 'begin_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            return { sessionId: SESSION_ID, maxFrameBytes: 4096 };
        }
        if (command === 'append_chunked_commit_chunk') {
            assert.equal(options?.headers?.['commit-domain'], 'chat');
            return Number(options?.headers?.offset) + args.byteLength;
        }
        if (command === 'finish_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            commitStarted.resolve();
            await commitGate.promise;
            return { revision: 5 };
        }
        if (command === 'abort_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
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
        if (command === 'begin_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            const req = args.request;
            const sid = `sess-${nextSession++}`;
            const record = {
                fileName: req.target.fileName,
                kind: req.operation.kind,
                expectedRevision: req.expectedRevision,
                frames: [],
            };
            commitCalls.push(record);
            activeSessions.set(sid, record);
            return { sessionId: sid, maxFrameBytes: 4096 };
        }
        if (command === 'append_chunked_commit_chunk') {
            assert.equal(options?.headers?.['commit-domain'], 'chat');
            const rec = activeSessions.get(options?.headers?.['session-id']);
            rec.frames.push(new Uint8Array(args));
            return Number(options?.headers?.offset) + args.byteLength;
        }
        if (command === 'finish_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            const rec = activeSessions.get(args.request.sessionId);
            activeSessions.delete(args.request.sessionId);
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
        if (command === 'abort_chunked_commit') {
            assert.equal(args?.request?.domain, 'chat');
            activeSessions.delete(args.request.sessionId);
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

test('C2: 5 granular incremental chat helpers chain revisions, snapshot synchronously, and map 409 Conflict', async () => {
    const target = { kind: 'character', characterId: 'Alice', fileName: 'GranularStory' };
    clearActiveChatRevision();

    // Verify transport.js re-exports all 5 helpers directly.
    assert.equal(transportAppendChatMessageCommit, appendChatMessageCommit);
    assert.equal(transportUpdateChatMessageCommit, updateChatMessageCommit);
    assert.equal(transportDeleteChatMessagesCommit, deleteChatMessagesCommit);
    assert.equal(transportSwitchChatSwipeCommit, switchChatSwipeCommit);
    assert.equal(transportUpdateChatMetadataDirect, updateChatMetadataDirect);

    let currentRevision = 1;
    const calls = [];
    const encoder = new TextEncoder();
    const streams = new Map();
    let nextRid = 500;
    const releaseAppend = Promise.withResolvers();
    let delayNextAppend = false;

    const restore = installRuntime(HOSTS.macos, async (command, args) => {
        if (command === 'open_chat_payload_jsonl') {
            const rid = nextRid++;
            streams.set(rid, [
                encoder.encode('{"chat_metadata":{"integrity":"gran-c2"}}\n{"mes":"m0"}\n'),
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
        if (delayNextAppend && command === 'append_chat_message') {
            delayNextAppend = false;
            await releaseAppend.promise;
        }
        calls.push({ command, args });
        if (args.expectedRevision !== undefined && args.expectedRevision !== currentRevision) {
            throw { Conflict: `Chat revision conflict: expected ${args.expectedRevision}, current ${currentRevision}` };
        }
        currentRevision += 1;
        return { revision: currentRevision };
    });

    try {
        const loaded = await loadCharacterChatPayload({ characterName: 'Alice', fileName: 'GranularStory' });
        acceptActiveChatRevision(target, loaded);
        assert.equal(getActiveChatRevision(target), 1);

        // 1. appendChatMessageCommit snapshots message synchronously before async IPC.
        delayNextAppend = true;
        const mutableMessage = { name: 'You', is_user: true, mes: 'snapshot-v1' };
        const pendingAppend = appendChatMessageCommit({ target, message: mutableMessage });
        mutableMessage.mes = 'mutated-after-call';
        releaseAppend.resolve();
        const r1 = await pendingAppend;
        assert.equal(r1.revision, 2);
        assert.equal(getActiveChatRevision(target), 2);
        assert.equal(calls.at(-1).command, 'append_chat_message');
        assert.equal(calls.at(-1).args.expectedRevision, 1);
        assert.equal(JSON.parse(calls.at(-1).args.messageJson).mes, 'snapshot-v1');

        // 2. updateChatMessageCommit advances 2 -> 3.
        const r2 = await updateChatMessageCommit({
            target,
            msgIdx: 1,
            message: { name: 'You', is_user: true, mes: 'edited-v2' },
        });
        assert.equal(r2.revision, 3);
        assert.equal(getActiveChatRevision(target), 3);
        assert.equal(calls.at(-1).command, 'update_chat_message');
        assert.equal(calls.at(-1).args.msgIdx, 1);
        assert.equal(calls.at(-1).args.expectedRevision, 2);

        // 3. switchChatSwipeCommit advances 3 -> 4.
        const r3 = await switchChatSwipeCommit({ target, msgIdx: 0, swipeId: 2 });
        assert.equal(r3.revision, 4);
        assert.equal(getActiveChatRevision(target), 4);
        assert.equal(calls.at(-1).command, 'switch_chat_swipe');
        assert.deepEqual(
            { msgIdx: calls.at(-1).args.msgIdx, swipeId: calls.at(-1).args.swipeId, expectedRevision: calls.at(-1).args.expectedRevision },
            { msgIdx: 0, swipeId: 2, expectedRevision: 3 },
        );

        // 4. deleteChatMessagesCommit advances 4 -> 5.
        const r4 = await deleteChatMessagesCommit({ target, msgIndices: [1] });
        assert.equal(r4.revision, 5);
        assert.equal(getActiveChatRevision(target), 5);
        assert.equal(calls.at(-1).command, 'delete_chat_messages');
        assert.deepEqual(calls.at(-1).args.msgIndices, [1]);
        assert.equal(calls.at(-1).args.expectedRevision, 4);

        // 5. updateChatMetadataDirect advances 5 -> 6 (with and without namespace).
        const r5 = await updateChatMetadataDirect({
            target,
            chatMetadata: { integrity: 'gran-c2', variables: { score: 7 } },
        });
        assert.equal(r5.revision, 6);
        assert.equal(getActiveChatRevision(target), 6);
        assert.equal(calls.at(-1).command, 'update_chat_metadata');
        assert.equal(calls.at(-1).args.expectedRevision, 5);
        assert.equal('namespace' in calls.at(-1).args, false);

        const r6 = await updateChatMetadataDirect({
            target,
            chatMetadata: { enabled: true },
            namespace: 'extNs',
        });
        assert.equal(r6.revision, 7);
        assert.equal(getActiveChatRevision(target), 7);
        assert.equal(calls.at(-1).args.namespace, 'extNs');
        assert.equal(calls.at(-1).args.expectedRevision, 6);

        // Simulate concurrent writer advancing disk revision to 10 -> ALL 5 helpers must reject with 409 Conflict
        // and leave active session revision pinned at 7.
        currentRevision = 10;
        const staleCalls = [
            () => appendChatMessageCommit({ target, message: { mes: 'stale' } }),
            () => updateChatMessageCommit({ target, msgIdx: 0, message: { mes: 'stale' } }),
            () => deleteChatMessagesCommit({ target, msgIndices: [0] }),
            () => switchChatSwipeCommit({ target, msgIdx: 0, swipeId: 0 }),
            () => updateChatMetadataDirect({ target, chatMetadata: { integrity: 'gran-c2' } }),
        ];
        for (const fn of staleCalls) {
            await assert.rejects(
                fn,
                (error) => error?.code === 'conflict' && error?.status === 409 && /Conflict:/.test(error.message),
            );
            assert.equal(getActiveChatRevision(target), 7);
        }

        // Frozen revisionSession handle chains revisions independently of active chat session.
        currentRevision = 7;
        const frozen = captureActiveChatRevisionSession(target);
        assert.ok(frozen);
        const r7 = await updateChatMetadataDirect({
            target,
            chatMetadata: { integrity: 'gran-c2', note: 'frozen' },
            revisionSession: frozen,
        });
        assert.equal(r7.revision, 8);
        assert.equal(frozen.getExpectedRevision(), 8);

        // Optional metadataJson / chatMetadata on 4 message helpers: omitted when absent,
        // synchronously snapshotted when provided.
        assert.equal('metadataJson' in calls.find(c => c.command === 'append_chat_message').args, false);
        assert.equal('metadataJson' in calls.find(c => c.command === 'update_chat_message').args, false);
        assert.equal('metadataJson' in calls.find(c => c.command === 'switch_chat_swipe').args, false);
        assert.equal('metadataJson' in calls.find(c => c.command === 'delete_chat_messages').args, false);

        const liveMeta = { integrity: 'gran-c2', tainted: true, note: 'before-await' };
        const r8 = await updateChatMessageCommit({
            target,
            msgIdx: 0,
            message: { mes: 'with-meta' },
            chatMetadata: liveMeta,
            revisionSession: frozen,
        });
        liveMeta.note = 'mutated-after-call';
        assert.equal(r8.revision, 9);
        assert.deepEqual(JSON.parse(calls.at(-1).args.metadataJson), {
            integrity: 'gran-c2',
            tainted: true,
            note: 'before-await',
        });

        // C2-R1-02: ALL 5 granular helpers reject missing or non-positive expectedRevision
        // BEFORE invoking IPC, even when an active session revision exists.
        const countBeforeInvalid = calls.length;
        for (const invalidRev of [0, -1, null]) {
            const invalidCalls = [
                () => appendChatMessageCommit({ target, message: { mes: 'x' }, expectedRevision: invalidRev }),
                () => updateChatMessageCommit({ target, msgIdx: 0, message: { mes: 'x' }, expectedRevision: invalidRev }),
                () => deleteChatMessagesCommit({ target, msgIndices: [0], expectedRevision: invalidRev }),
                () => switchChatSwipeCommit({ target, msgIdx: 0, swipeId: 0, expectedRevision: invalidRev }),
                () => updateChatMetadataDirect({ target, chatMetadata: { integrity: 'gran-c2' }, expectedRevision: invalidRev }),
            ];
            for (const fn of invalidCalls) {
                await assert.rejects(fn, /expectedRevision/i);
            }
        }
        clearActiveChatRevision();
        for (const fn of [
            () => appendChatMessageCommit({ target, message: { mes: 'x' } }),
            () => updateChatMessageCommit({ target, msgIdx: 0, message: { mes: 'x' } }),
            () => deleteChatMessagesCommit({ target, msgIndices: [0] }),
            () => switchChatSwipeCommit({ target, msgIdx: 0, swipeId: 0 }),
            () => updateChatMetadataDirect({ target, chatMetadata: { integrity: 'gran-c2' } }),
        ]) {
            await assert.rejects(fn, /expectedRevision/i);
        }
        assert.equal(calls.length, countBeforeInvalid);
    } finally {
        clearActiveChatRevision();
        restore();
    }
});

test('C2: saveGroupMetadata builds fallbackPayload lazily inside recover (zero eager freezeChatMessagesSnapshot on happy path)', async () => {
    const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
    const source = fs.readFileSync(path.join(repoRoot, 'src/scripts/group-chats.js'), 'utf8');
    const fnStart = source.indexOf('export function saveGroupMetadata(');
    assert.ok(fnStart >= 0, 'saveGroupMetadata function must exist in src/scripts/group-chats.js');
    const nextFnStart = source.indexOf('\nasync function saveGroupChatUnsafe(', fnStart);
    assert.ok(nextFnStart > fnStart, 'saveGroupChatUnsafe must follow saveGroupMetadata');

    const fnCode = source.slice(fnStart, nextFnStart).replace(/^export\s+/, '');
    let freezeCalls = 0;
    let recoveredPayload = null;
    let metadataSaved = null;
    let triggerRecover = false;

    const sandbox = {
        groups: [{ id: 'grp-1', chat_id: 'group-chat-1' }],
        chat: [{ mes: 'm0' }, { mes: 'm1' }],
        console,
        structuredClone,
        CHAT_COMMIT_REASON: { MUTATION: 'mutation' },
        t: (strings) => strings[0],
        persistedChatMetadata: () => ({ integrity: 'g-1', note: 'v1' }),
        captureVariableProjectionCommitContext: () => ({ chatRef: { kind: 'group', chatId: 'group-chat-1' } }),
        tryCaptureGroupRevisionSession: () => ({ sessionToken: 1, targetKey: 'group:group-chat-1' }),
        freezeChatMessagesSnapshot: (messages) => {
            freezeCalls += 1;
            return messages.map(m => structuredClone(m));
        },
        enqueueChatSave: (fn) => fn(),
        runChatSave: async ({ save, recover }) => {
            if (triggerRecover) {
                return await recover();
            }
            return await save();
        },
        saveGroupChatMetadata: async (args) => {
            metadataSaved = args;
            return { revision: 2 };
        },
        saveGroupChatUnsafe: async (_groupId, _shouldSave, _force, _reason, pinned) => {
            recoveredPayload = pinned.payload;
            return { revision: 3 };
        },
        applyCommittedVariableProjection: () => {},
    };

    const saveGroupMetadata = vm.runInNewContext(`(${fnCode})`, sandbox);

    // Happy path: metadata save succeeds -> ZERO calls to freezeChatMessagesSnapshot!
    triggerRecover = false;
    const happyResult = await saveGroupMetadata('grp-1');
    assert.equal(happyResult.revision, 2);
    assert.equal(freezeCalls, 0);
    assert.deepEqual(metadataSaved.chatMetadata, { integrity: 'g-1', note: 'v1' });
    assert.equal(recoveredPayload, null);

    // Recovery path: recover() runs -> freezeChatMessagesSnapshot called lazily exactly once!
    triggerRecover = true;
    const recoverResult = await saveGroupMetadata('grp-1');
    assert.equal(recoverResult.revision, 3);
    assert.equal(freezeCalls, 1);
    assert.deepEqual(JSON.parse(JSON.stringify(recoveredPayload)), [
        { chat_metadata: { integrity: 'g-1', note: 'v1' }, user_name: 'unused', character_name: 'unused' },
        { mes: 'm0' },
        { mes: 'm1' },
    ]);
});

test('C2-R1-02 / C2-R1-03 / C2-R1-12: mock-tauri-host enforces required CAS, atomic metadataJson, and swipe send_date clearing', () => {
    const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
    const chatCmdSrc = fs
        .readFileSync(path.join(repoRoot, 'tests/helpers/mock-tauri-host/commands/chat.js'), 'utf8')
        .replace(/^import .*$/gm, '')
        .replace(/\bexport\s+/g, '');
    const byteCommitSrc = fs
        .readFileSync(path.join(repoRoot, 'tests/helpers/mock-tauri-host/protocols/byte-commit.js'), 'utf8')
        .replace(/^import .*$/gm, '')
        .replace(/\bexport\s+/g, '');
    const chatCommitSrc = fs
        .readFileSync(path.join(repoRoot, 'tests/helpers/mock-tauri-host/protocols/chat-commit.js'), 'utf8')
        .replace(/^import .*$/gm, '')
        .replace(/\bexport\s+/g, '');

    const sandbox = {
        Map,
        Set,
        JSON,
        Error,
        Number,
        Object,
        Array,
        TextEncoder,
        TextDecoder,
        Uint8Array,
        structuredClone,
        characterAvatarFileNameFromStem: stem => `${stem}.png`,
    };
    vm.runInNewContext(`${byteCommitSrc}\n${chatCmdSrc}\n${chatCommitSrc}`, sandbox);

    const store = new Map();
    const keyOf = addr => `${addr.avatar_url}::${addr.file_name}`;
    const initialChat = [
        { user_name: 'You', character_name: 'Alice', chat_metadata: { integrity: 'host-int-1' } },
        {
            name: 'Alice',
            is_user: false,
            mes: 's0',
            send_date: '2026-01-01',
            gen_started: 'gs0',
            gen_finished: 'gf0',
            swipe_id: 0,
            swipes: ['s0', 's1-no-date', 's2-null-date'],
            swipe_info: [
                { send_date: '2026-01-01', gen_started: 'gs0', gen_finished: 'gf0', extra: { k: 0 } },
                { extra: { k: 1 } },
                { send_date: null, gen_started: null, gen_finished: null, extra: { k: 2 } },
            ],
            extra: { k: 0 },
        },
        {
            name: 'Alice',
            is_user: false,
            mes: 'no-info-0',
            send_date: '2026-01-02',
            swipe_id: 0,
            swipes: ['no-info-0', 'no-info-1'],
        },
    ];
    store.set('Alice.png::Story', structuredClone(initialChat));

    let saveCount = 0;
    const backend = {
        json(endpoint, body) {
            assert.equal(endpoint, '/api/chats/get');
            return structuredClone(store.get(keyOf(body)) ?? {});
        },
        request(endpoint, rawBody) {
            assert.equal(endpoint, '/api/chats/save');
            saveCount += 1;
            const body = JSON.parse(rawBody);
            store.set(keyOf(body), structuredClone(body.chat));
        },
    };
    const revisions = sandbox.createChatRevisionState();
    const commits = sandbox.createChatCommits(backend, revisions);
    const target = { kind: 'character', characterId: 'Alice', fileName: 'Story' };

    // 1. C2-R1-02: Missing, null, 0, -1 expectedRevision rejected on ALL 5 commands with zero saves.
    for (const badRev of [undefined, null, 0, -1]) {
        const revArg = badRev === undefined ? {} : { expectedRevision: badRev };
        assert.throws(
            () => commits.append_chat_message({ target, messageJson: '{"mes":"bad"}', ...revArg }),
            err => typeof err?.BadRequest === 'string' && /expectedRevision/i.test(err.BadRequest),
        );
        assert.throws(
            () => commits.update_chat_message({ target, msgIdx: 0, messageJson: '{"mes":"bad"}', ...revArg }),
            err => typeof err?.BadRequest === 'string' && /expectedRevision/i.test(err.BadRequest),
        );
        assert.throws(
            () => commits.delete_chat_messages({ target, msgIndices: [0], ...revArg }),
            err => typeof err?.BadRequest === 'string' && /expectedRevision/i.test(err.BadRequest),
        );
        assert.throws(
            () => commits.switch_chat_swipe({ target, msgIdx: 0, swipeId: 1, ...revArg }),
            err => typeof err?.BadRequest === 'string' && /expectedRevision/i.test(err.BadRequest),
        );
        assert.throws(
            () => commits.update_chat_metadata({ target, metadataJson: '{"integrity":"host-int-1"}', ...revArg }),
            err => typeof err?.BadRequest === 'string' && /expectedRevision/i.test(err.BadRequest),
        );
    }
    assert.equal(saveCount, 0);
    assert.equal(revisions.getRevision(target, true), 1);

    // 2. C2-R1-03: Optional metadataJson persists atomically & rejects integrity mismatch without saving.
    assert.throws(
        () => commits.update_chat_message({
            target,
            msgIdx: 0,
            messageJson: '{"mes":"should-not-write"}',
            metadataJson: JSON.stringify({ integrity: 'wrong-int', tainted: true }),
            expectedRevision: 1,
        }),
        err => err?.BadRequest === 'integrity',
    );
    assert.equal(saveCount, 0);

    const r1 = commits.append_chat_message({
        target,
        messageJson: JSON.stringify({ name: 'You', is_user: true, mes: 'appended' }),
        metadataJson: JSON.stringify({ integrity: 'host-int-1', tainted: true, tag: 'atomic' }),
        expectedRevision: 1,
    });
    assert.equal(r1.revision, 2);
    assert.deepEqual(store.get('Alice.png::Story')[0].chat_metadata, {
        integrity: 'host-int-1',
        tainted: true,
        tag: 'atomic',
    });

    // 3. C2-R1-12: switch_chat_swipe clears send_date for missing swipe_info, missing send_date, and send_date: null.
    const r2 = commits.switch_chat_swipe({ target, msgIdx: 0, swipeId: 1, expectedRevision: 2 });
    assert.equal(r2.revision, 3);
    const m0After1 = store.get('Alice.png::Story')[1];
    assert.equal(m0After1.mes, 's1-no-date');
    assert.equal(Object.hasOwn(m0After1, 'send_date'), false);
    assert.equal(Object.hasOwn(m0After1, 'gen_started'), false);
    assert.equal(Object.hasOwn(m0After1, 'gen_finished'), false);

    const r3 = commits.switch_chat_swipe({ target, msgIdx: 0, swipeId: 2, expectedRevision: 3 });
    assert.equal(r3.revision, 4);
    const m0After2 = store.get('Alice.png::Story')[1];
    assert.equal(m0After2.mes, 's2-null-date');
    assert.equal(Object.hasOwn(m0After2, 'send_date'), false);

    const r4 = commits.switch_chat_swipe({ target, msgIdx: 1, swipeId: 1, expectedRevision: 4 });
    assert.equal(r4.revision, 5);
    const m1After1 = store.get('Alice.png::Story')[2];
    assert.equal(m1After1.mes, 'no-info-1');
    assert.equal(Object.hasOwn(m1After1, 'send_date'), false);
    assert.deepEqual(m1After1.extra, {});
});

test('C2-R1-03, C2-R1-04 & C2-R1-12: script.js metadata fingerprint, scoped failure tracking, and syncSwipeToMes parity', async () => {
    const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
    const scriptSrc = fs.readFileSync(path.join(repoRoot, 'src/script.js'), 'utf8');
    const swipeControllerSrc = fs.readFileSync(path.join(repoRoot, 'src/scripts/core/swipe-controller.js'), 'utf8');

    const extractBetween = (source, startMarker, endMarker) => {
        const start = source.indexOf(startMarker);
        assert.ok(start >= 0, `Missing marker: ${startMarker}`);
        const end = source.indexOf(endMarker, start);
        assert.ok(end > start, `Missing end marker: ${endMarker}`);
        return source.slice(start, end).replace(/\bexport\s+/g, '');
    };

    const queueBlock = extractBetween(scriptSrc, 'export function replaceChatContents(', 'let firstRun = false;');
    const syncSwipeBlock = extractBetween(swipeControllerSrc, 'export function syncSwipeToMes(', 'function syncElementAttr(');
    const flushBlock = extractBetween(scriptSrc, 'export async function flushAllPendingChatSaves()', 'export function freezeChatMessagesSnapshot(');
    const granularBlock = extractBetween(scriptSrc, 'function canUseGranularChatCommit(', 'function scheduleDebouncedGranularChatSave(');

    const activeTarget = {
        kind: 'character',
        character: { name: 'Alice', avatar: 'Alice.png', date_last_chat: 0 },
        group: null,
        characterName: 'Alice',
        avatarUrl: 'Alice.png',
        fileName: 'Story',
        chatId: null,
        target: { kind: 'character', characterId: 'Alice', fileName: 'Story' },
        chatRef: { kind: 'character', characterId: 'Alice', fileName: 'Story' },
    };
    const activeSession = {
        sessionToken: 1,
        targetKey: 'character:Alice:Story',
        getExpectedRevision: () => 2,
        advanceRevision: () => {},
    };

    let cancelMetaCalls = 0;
    const sandbox = {
        console,
        Map,
        Set,
        Promise,
        Number,
        Object,
        Array,
        JSON,
        Date,
        Error,
        structuredClone,
        SWIPE_STATE: { NONE: 0 },
        CHAT_COMMIT_REASON: { MUTATION: 'mutation' },
        t: strings => strings[0],
        chat: [{ name: 'Alice', mes: 'm0', is_user: false }],
        chat_metadata: { integrity: 'fp-1' },
        completedChatSaveSeq: 0,
        bumpActiveChatSessionEpoch: () => {},
        acceptActiveChatRevision: () => {},
        clearActiveChatRevision: () => {},
        acceptColdChatPayload: () => {},
        invalidateMessageDepths: () => {},
        tryGetActiveChatRef: () => activeTarget.chatRef,
        captureActiveChatRevisionSession: () => activeSession,
        isActiveChatRevisionSession: s => s === activeSession,
        getActiveChatRevision: () => 2,
        persistedChatMetadata: (overrides) => {
            const m = { ...sandbox.chat_metadata, ...overrides };
            delete m.lastInContextMessageId;
            return m;
        },
        setProjectedChatStateId: (meta, id) => {
            meta.extensions ??= {};
            meta.extensions.tauritavern = { ...meta.extensions.tauritavern, projectedStateId: id };
        },
        projectTimedWorldInfoToMetadata: () => {},
        flushDebouncedChatSave: () => null,
        cancelDebouncedChatSave: () => {},
        cancelDebouncedMetadataSave: () => { cancelMetaCalls += 1; },
        isMatchingPendingChatSaveKind: () => true,
        captureVariableProjectionCommitContext: () => ({ chatRef: activeTarget.chatRef }),
        freezeChatMessagesSnapshot: msgs => msgs.map(m => structuredClone(m)),
        saveCharacterChatPayload: async () => ({ revision: 3 }),
        saveGroupChatPayload: async () => ({ revision: 3 }),
        saveChatConditional: async () => { throw new Error('unexpected full fallback'); },
        runChatSave: async ({ save }) => await save(),
        isUnsupportedChatCommandError: () => false,
        applyCommittedVariableProjection: () => {},
        getCurrentChatId: () => 'Story',
        captureItemizedPromptsSaveSnapshot: () => [],
        saveItemizedPrompts: async () => {},
        saveTokenCache: async () => {},
        getScriptRuntime: () => sandbox,
    };

    vm.runInNewContext(`${queueBlock}\n${syncSwipeBlock}\n${flushBlock}\n${granularBlock}`, sandbox);

    // Seed loaded chat baseline -> trackedChatMetadataSnapshotJson = '{"integrity":"fp-1"}'
    sandbox.replaceChatContents(sandbox.chat, { chatTarget: activeTarget.target });

    // C2-R1-03: In-place chat_metadata mutation (`tainted = true`) is detected and passed as metadataJson,
    // AND a concurrent mutation while the async commit is in flight is NOT swallowed when the commit completes!
    sandbox.chat_metadata.tainted = true;
    const seenMetaArgs = [];
    const inflight = Promise.withResolvers();
    const editPromise = sandbox.runGranularChatSave({
        activeTarget,
        runCommit: async (_session, metadataJson) => {
            seenMetaArgs.push(metadataJson);
            await inflight.promise;
            return { revision: 3 };
        },
    });
    // Wait a microtask so runCommit starts, then mutate chat_metadata concurrently.
    await Promise.resolve();
    sandbox.chat_metadata.concurrentNote = 'must-not-be-lost';
    inflight.resolve();
    await editPromise;
    assert.equal(cancelMetaCalls, 1);
    assert.deepEqual(JSON.parse(seenMetaArgs[0]), { integrity: 'fp-1', tainted: true });

    // Next granular save MUST still detect `concurrentNote` because baseline advanced only to the committed snapshot!
    await sandbox.runGranularChatSave({
        activeTarget,
        runCommit: async (_session, metadataJson) => {
            seenMetaArgs.push(metadataJson);
            return { revision: 4 };
        },
    });
    assert.deepEqual(JSON.parse(seenMetaArgs[1]), {
        integrity: 'fp-1',
        tainted: true,
        concurrentNote: 'must-not-be-lost',
    });

    // C2-R1-04: Metadata save fails -> subsequent PURE message save (no metadata change, no metadataJson)
    // succeeds WITHOUT clearing the tracked metadata failure!
    const metaErr = new Error('metadata write failed C2-R1-04');
    await assert.rejects(
        () => sandbox.enqueueChatSave(async () => { throw metaErr; }, {
            scope: 'metadata',
            chatRef: activeTarget.chatRef,
            revisionSession: activeSession,
            committedMetadata: structuredClone(sandbox.persistedChatMetadata()),
        }),
        /metadata write failed C2-R1-04/,
    );

    await sandbox.runGranularChatSave({
        activeTarget,
        runCommit: async (_session, metadataJson) => {
            seenMetaArgs.push(metadataJson);
            return { revision: 5 };
        },
    });
    assert.equal(seenMetaArgs[2], undefined, 'pure message save must omit metadataJson');
    await assert.rejects(
        () => sandbox.flushAllPendingChatSaves(),
        err => err === metaErr,
    );

    // C2-R1-12: syncSwipeToMes deletes send_date/gen_started/gen_finished when missing or null.
    const msgNoInfo = {
        mes: 's0',
        send_date: '2026-01-01',
        gen_started: 'gs0',
        gen_finished: 'gf0',
        swipe_id: 0,
        swipes: ['s0', 's1'],
    };
    assert.equal(sandbox.syncSwipeToMes(null, 1, msgNoInfo), true);
    assert.equal(msgNoInfo.mes, 's1');
    assert.equal(Object.hasOwn(msgNoInfo, 'send_date'), false);
    assert.equal(Object.hasOwn(msgNoInfo, 'gen_started'), false);
    assert.equal(Object.hasOwn(msgNoInfo, 'gen_finished'), false);
    assert.deepEqual(msgNoInfo.extra, {});

    const msgWithInfo = {
        mes: 'a0',
        send_date: '2026-02-01',
        gen_started: 't0s',
        gen_finished: 't0f',
        swipe_id: 0,
        swipes: ['a0', 'a1-missing', 'a2-null', 'a3-valid'],
        swipe_info: [
            { send_date: '2026-02-01', gen_started: 't0s', gen_finished: 't0f', extra: { i: 0 } },
            { extra: { i: 1 } },
            { send_date: null, gen_started: null, gen_finished: null, extra: { i: 2 } },
            { send_date: '2026-02-04', extra: { i: 3 } },
        ],
    };
    assert.equal(sandbox.syncSwipeToMes(null, 1, msgWithInfo), true);
    assert.equal(Object.hasOwn(msgWithInfo, 'send_date'), false);
    assert.equal(Object.hasOwn(msgWithInfo, 'gen_started'), false);
    assert.equal(Object.hasOwn(msgWithInfo, 'gen_finished'), false);
    assert.deepEqual(msgWithInfo.extra, { i: 1 });

    assert.equal(sandbox.syncSwipeToMes(null, 3, msgWithInfo), true);
    assert.equal(msgWithInfo.send_date, '2026-02-04');

    assert.equal(sandbox.syncSwipeToMes(null, 2, msgWithInfo), true);
    assert.equal(Object.hasOwn(msgWithInfo, 'send_date'), false);
    assert.equal(Object.hasOwn(msgWithInfo, 'gen_started'), false);
    assert.equal(Object.hasOwn(msgWithInfo, 'gen_finished'), false);
    assert.deepEqual(msgWithInfo.extra, { i: 2 });
});

test('R9 P0-1 & P1-4: advanceActiveChatRevision isolates pre-captured queued handles, normalizes targets, and never regresses', async () => {
    const activeTarget = { kind: 'character', characterId: 'Hero', fileName: 'Chapter1' };
    const otherTarget = { kind: 'character', characterId: 'Hero', fileName: 'Chapter2' };
    const payload = [{ chat_metadata: { integrity: 'int-1' } }];
    clearActiveChatRevision();

    try {
        attachPayloadRevision(payload, activeTarget, 5);
        acceptActiveChatRevision(activeTarget, payload);
        assert.equal(getActiveChatRevision(activeTarget), 5);

        // Non-positive, invalid, or non-active targets leave active revision untouched.
        assert.equal(advanceActiveChatRevision(activeTarget, undefined), false);
        assert.equal(advanceActiveChatRevision(activeTarget, 0), false);
        assert.equal(advanceActiveChatRevision(otherTarget, 99), false);
        assert.equal(getActiveChatRevision(activeTarget), 5);

        // P0-1 queue isolation: pre-captured handle stays pinned at rev 5 while keeping sessionToken active.
        const queuedHandle = captureActiveChatRevisionSession(activeTarget);
        assert.ok(queuedHandle);
        assert.equal(queuedHandle.getExpectedRevision(), 5);
        assert.equal(isActiveChatRevisionSession(queuedHandle), true);

        assert.equal(advanceActiveChatRevision(activeTarget, 6), true);
        assert.equal(getActiveChatRevision(activeTarget), 6);
        assert.equal(queuedHandle.getExpectedRevision(), 5);
        assert.equal(isActiveChatRevisionSession(queuedHandle), true);

        // Monotonicity: stale/lower revisions never regress the active baseline.
        assert.equal(advanceActiveChatRevision(activeTarget, 5), true);
        assert.equal(getActiveChatRevision(activeTarget), 6);

        // Newly captured handle after advanceActiveChatRevision receives rev 6.
        const freshHandle = captureActiveChatRevisionSession(activeTarget);
        assert.ok(freshHandle);
        assert.equal(freshHandle.getExpectedRevision(), 6);
        assert.equal(isActiveChatRevisionSession(freshHandle), true);
        assert.equal(freshHandle.sessionToken, queuedHandle.sessionToken);

        // P1-4 target normalization: .png / .PNG / .jsonl suffixes and whitespace still match active target.
        assert.equal(
            isSameRevisionTarget(
                { kind: 'character', characterId: ' Hero.PNG ', fileName: ' Chapter1.jsonl ' },
                activeTarget,
            ),
            true,
        );
        assert.equal(
            isSameRevisionTarget(
                { kind: 'character', characterId: '   ', fileName: 'Chapter1' },
                activeTarget,
            ),
            false,
        );
        assert.equal(
            advanceActiveChatRevision(
                { kind: 'character', characterId: ' Hero.png ', fileName: ' Chapter1.jsonl ' },
                7,
            ),
            true,
        );
        assert.equal(getActiveChatRevision(activeTarget), 7);
        assert.equal(queuedHandle.getExpectedRevision(), 5);
        assert.equal(freshHandle.getExpectedRevision(), 6);

        // Group target normalization: whitespace and .jsonl suffix match active group chat.
        const groupTarget = { kind: 'group', chatId: 'GroupAlpha' };
        const groupPayload = [{ chat_metadata: { integrity: 'grp-1' } }];
        attachPayloadRevision(groupPayload, groupTarget, 3);
        acceptActiveChatRevision(groupTarget, groupPayload);
        assert.equal(
            advanceActiveChatRevision({ kind: 'group', chatId: '  GroupAlpha.jsonl  ' }, 4),
            true,
        );
        assert.equal(getActiveChatRevision(groupTarget), 4);
        assert.equal(
            advanceActiveChatRevision({ kind: 'group', chatId: '   ' }, 5),
            false,
        );
    } finally {
        clearActiveChatRevision();
    }
});

test('R9 P0-1, P0-3, P2-2: TavernHelper & PromptTemplate revision sync gates unsynced message writes, syncs worldbooks, captures targets pre-await, and defaults unwrapping', async () => {
    const { installTavernHelperApi } = await import('../src/tauri/main/api/tavern-helper.js');
    const { createTavernHelperWorldbookAndScriptApi } = await import('../src/tauri/main/api/tavern-helper-worldbook-scripts.js');

    const chatA = { kind: 'character', characterId: 'Hero', fileName: 'Chapter1' };
    const chatB = { kind: 'character', characterId: 'Hero', fileName: 'Chapter2' };
    clearActiveChatRevision();

    try {
        const payloadA = [{ chat_metadata: { integrity: 'int-a' } }];
        attachPayloadRevision(payloadA, chatA, 8);
        acceptActiveChatRevision(chatA, payloadA);

        let currentRef = chatA;
        let slashMutatedChat = false;
        const worldbookSyncCalls = [];
        let activeLoadScript = async () => ({
            saveChatConditional: async () => {},
            saveMetadata: async () => {},
            syncActiveChatWorldbookBinding: (target, worldbookName, chatRevision) => {
                worldbookSyncCalls.push({ target, worldbookName, chatRevision });
                return advanceActiveChatRevision(target, chatRevision);
            },
        });

        const responses = {
            apply_output_side_effects: { applied: true, chatRevision: 10, nextVariables: { a: 1 }, committedScopes: [] },
            replace_variables: { scope: 'chat', scopeKey: 'chat:int-a', revision: 1, variables: { a: 2 }, chatRevision: 11 },
            insert_or_assign_variables: { scope: 'chat', scopeKey: 'chat:int-a', revision: 2, variables: { a: 3 }, chatRevision: 12 },
            insert_variables: { scope: 'chat', scopeKey: 'chat:int-a', revision: 3, variables: { a: 4 }, chatRevision: 13 },
            delete_variable: { scope: 'chat', scopeKey: 'chat:int-a', revision: 4, variables: {}, chatRevision: 14 },
            set_chat_messages: [{ message_id: 0, message: 'edited' }],
            create_chat_messages: [{ message_id: 1, message: 'added' }],
            delete_chat_messages: { deleted: 1, chatRevision: 99 },
            rebind_chat_worldbook: { name: 'LoreA', chatRevision: 15 },
            get_or_create_chat_worldbook: { name: 'LoreB', chatRevision: 16 },
            generate: { generationId: 'g1', streaming: false, text: 'ok', chatRevision: 17 },
        };

        const api = {
            chat: { current: { ref: () => currentRef } },
        };
        installTavernHelperApi(api, {
            safeInvoke: async (_cmd, { request }) => {
                if (request.action === 'trigger_slash') {
                    return {
                        pipe: 'ok',
                        echoes: [],
                        mutatedChat: slashMutatedChat,
                        mutatedVariables: !slashMutatedChat,
                        mutatedWorldInfo: false,
                        triggerRequested: false,
                        chatRevision: slashMutatedChat ? 98 : 18,
                    };
                }
                return responses[request.action];
            },
            loadScript: () => activeLoadScript(),
        });
        const ctxA = { chatRef: chatA, stableChatId: 'int-a' };

        // 1. Variable writes + applyOutputSideEffects + generate + non-chat triggerSlash advance revision.
        await api.promptTemplate.applyOutputSideEffects({
            characterName: 'Hero.png',
            chatFile: 'Chapter1.jsonl',
            stableChatId: 'int-a',
            messageIndex: 0,
            swipeId: 0,
            content: 'x',
        });
        assert.equal(getActiveChatRevision(chatA), 10);

        await api.tavernHelper.replaceVariables(ctxA, { a: 2 }, { type: 'chat' });
        assert.equal(getActiveChatRevision(chatA), 11);
        await api.tavernHelper.insertOrAssignVariables(ctxA, { a: 3 }, { type: 'chat' });
        assert.equal(getActiveChatRevision(chatA), 12);
        await api.tavernHelper.insertVariables(ctxA, { a: 4 }, { type: 'chat' });
        assert.equal(getActiveChatRevision(chatA), 13);
        await api.tavernHelper.deleteVariable(ctxA, 'a', { type: 'chat' });
        assert.equal(getActiveChatRevision(chatA), 14);

        // 2. P0-1 unsynced message writes MUST NOT advance activeChatSession.revision.
        const setRes = await api.tavernHelper.setChatMessages(ctxA, [{ message_id: 0, message: 'edited' }]);
        assert.deepEqual(setRes, [{ message_id: 0, message: 'edited' }]);
        assert.equal(getActiveChatRevision(chatA), 14);

        const createRes = await api.tavernHelper.createChatMessages(ctxA, [{ role: 'user', message: 'added' }]);
        assert.deepEqual(createRes, [{ message_id: 1, message: 'added' }]);
        assert.equal(getActiveChatRevision(chatA), 14);

        const delRes = await api.tavernHelper.deleteChatMessages(ctxA, [1]);
        assert.equal(delRes.deleted, 1);
        assert.equal(getActiveChatRevision(chatA), 14);

        slashMutatedChat = true;
        await api.tavernHelper.triggerSlash(ctxA, '/send hi');
        assert.equal(getActiveChatRevision(chatA), 14);

        // 3. P0-1 worldbook sync: calls loadScript().syncActiveChatWorldbookBinding and advances only when synced.
        const rebound = await api.tavernHelper.rebindChatWorldbook(ctxA, 'LoreA');
        assert.equal(rebound, 'LoreA');
        assert.equal(getActiveChatRevision(chatA), 15);
        assert.deepEqual(worldbookSyncCalls.at(-1), { target: chatA, worldbookName: 'LoreA', chatRevision: 15 });

        const ensured = await api.tavernHelper.getOrCreateChatWorldbook(ctxA, 'LoreB');
        assert.equal(ensured, 'LoreB');
        assert.equal(getActiveChatRevision(chatA), 16);
        assert.deepEqual(worldbookSyncCalls.at(-1), { target: chatA, worldbookName: 'LoreB', chatRevision: 16 });

        // When loadScript lacks syncActiveChatWorldbookBinding or throws, name still unwraps and revision stays armed.
        activeLoadScript = async () => ({ saveChatConditional: async () => {}, saveMetadata: async () => {} });
        responses.rebind_chat_worldbook = { name: null, chatRevision: 25 };
        assert.equal(await api.tavernHelper.rebindChatWorldbook(ctxA, null), null);
        assert.equal(getActiveChatRevision(chatA), 16);

        activeLoadScript = async () => { throw new Error('script unavailable'); };
        responses.get_or_create_chat_worldbook = { name: 'LoreC', chatRevision: 26 };
        assert.equal(await api.tavernHelper.getOrCreateChatWorldbook(ctxA, 'LoreC'), 'LoreC');
        assert.equal(getActiveChatRevision(chatA), 16);

        // generate + triggerSlash(mutatedChat: false) advance revision.
        await api.tavernHelper.generate(ctxA, {});
        assert.equal(getActiveChatRevision(chatA), 17);
        slashMutatedChat = false;
        await api.tavernHelper.triggerSlash(ctxA, '/setvar key=x 1');
        assert.equal(getActiveChatRevision(chatA), 18);

        // 4. P2-2: createTavernHelperWorldbookAndScriptApi without reconcileChatWorldbookResult STILL unwraps envelope.
        const standaloneWb = createTavernHelperWorldbookAndScriptApi({
            safeInvoke: async (_cmd, { request }) => (
                request.action === 'rebind_chat_worldbook'
                    ? { name: null, chatRevision: 50 }
                    : { name: 'StandaloneLore', chatRevision: 51 }
            ),
            emitEvent: () => {},
        });
        assert.equal(await standaloneWb.rebindChatWorldbook(ctxA, null), null);
        assert.equal(await standaloneWb.getOrCreateChatWorldbook(ctxA, 'StandaloneLore'), 'StandaloneLore');
        assert.equal(getActiveChatRevision(chatA), 18);

        // 5. P0-3: snake_case chat_ref for non-active Chat B does NOT advance active Chat A.
        responses.replace_variables = { scope: 'chat', scopeKey: 'chat:int-b', revision: 1, variables: {}, chatRevision: 40 };
        await api.tavernHelper.replaceVariables({ chat_ref: chatB, stableChatId: 'int-b' }, { b: 1 }, { type: 'chat' });
        assert.equal(getActiveChatRevision(chatA), 18);

        // Explicit chatRef: null never falls back to active Chat A.
        await api.tavernHelper.replaceVariables({ chatRef: null, stableChatId: 'int-b' }, { b: 2 }, { type: 'chat' });
        assert.equal(getActiveChatRevision(chatA), 18);

        // 6. P0-3: omitting chatRef and switching active chat A -> B mid-await NEVER pollutes Chat B!
        const gate = Promise.withResolvers();
        const started = Promise.withResolvers();
        const raceApi = {
            chat: { current: { ref: () => currentRef } },
        };
        installTavernHelperApi(raceApi, {
            safeInvoke: async () => {
                started.resolve();
                await gate.promise;
                return { scope: 'chat', scopeKey: 'chat:int-a', revision: 5, variables: {}, chatRevision: 30 };
            },
        });
        currentRef = chatA;
        const pendingVarWrite = raceApi.tavernHelper.replaceVariables({ stableChatId: 'int-a' }, { a: 9 }, { type: 'chat' });
        await started.promise;

        // Switch active chat to Chat B (rev 2) before IPC resolves.
        currentRef = chatB;
        const payloadB = [{ chat_metadata: { integrity: 'int-b' } }];
        attachPayloadRevision(payloadB, chatB, 2);
        acceptActiveChatRevision(chatB, payloadB);
        assert.equal(getActiveChatRevision(chatB), 2);

        gate.resolve();
        await pendingVarWrite;
        assert.equal(getActiveChatRevision(chatB), 2);

        // 7. P0-3: api.chat.current.ref() throwing when no active chat exists must NOT reject.
        const throwingApi = {
            chat: {
                current: {
                    ref: () => { throw new Error('no active chat'); },
                },
            },
        };
        installTavernHelperApi(throwingApi, {
            safeInvoke: async () => ({ scope: 'global', scopeKey: 'global', revision: 1, variables: { ok: true }, chatRevision: 99 }),
        });
        const resNoChat = await throwingApi.tavernHelper.replaceVariables({}, { ok: true }, { type: 'global' });
        assert.deepEqual(resNoChat.variables, { ok: true });
        assert.equal(getActiveChatRevision(chatB), 2);
    } finally {
        clearActiveChatRevision();
    }
});

test('R9 P0-2: attachHostCommitBridge advances active chat revision on output_side_effects_applied events', async () => {
    const { attachHostCommitBridge } = await import('../src/tauri/main/api/agent-chat-commit-bridge.js');

    const activeTarget = { kind: 'character', characterId: 'AgentChar', fileName: 'RunChat' };
    const otherTarget = { kind: 'character', characterId: 'AgentChar', fileName: 'OtherChat' };
    clearActiveChatRevision();

    try {
        const payload = [{ chat_metadata: { integrity: 'agent-int' } }];
        attachPayloadRevision(payload, activeTarget, 4);
        acceptActiveChatRevision(activeTarget, payload);
        assert.equal(getActiveChatRevision(activeTarget), 4);

        let emitEvent = null;
        attachHostCommitBridge({
            runId: 'run-r9-p02',
            chatRef: activeTarget,
            safeInvoke: async () => ({}),
            readWorkspaceFile: async () => ({ text: '', sha256: '' }),
            subscribe: (_runId, onEvent) => {
                emitEvent = onEvent;
                return () => {};
            },
        });
        assert.equal(typeof emitEvent, 'function');

        // Uses payload.chatRef when present.
        emitEvent({
            type: 'output_side_effects_applied',
            payload: {
                chatRef: { kind: 'character', characterId: 'AgentChar.png', fileName: 'RunChat.jsonl' },
                chatRevision: 5,
            },
        });
        assert.equal(getActiveChatRevision(activeTarget), 5);

        // Falls back to state.chatRef when payload.chatRef is omitted.
        emitEvent({
            type: 'output_side_effects_applied',
            payload: { chatRevision: 6 },
        });
        assert.equal(getActiveChatRevision(activeTarget), 6);

        // Non-active target in payload.chatRef does NOT advance the active chat.
        emitEvent({
            type: 'output_side_effects_applied',
            payload: { chatRef: otherTarget, chatRevision: 99 },
        });
        assert.equal(getActiveChatRevision(activeTarget), 6);
    } finally {
        clearActiveChatRevision();
    }
});

test('R9 P0-1: syncActiveChatWorldbookBinding syncs chat_metadata.world_info, preserves dirty state, and enforces active target match', () => {
    const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
    const scriptSrc = fs.readFileSync(path.join(repoRoot, 'src/script.js'), 'utf8');
    const extractBetween = (source, startMarker, endMarker) => {
        const start = source.indexOf(startMarker);
        assert.ok(start >= 0, `Missing marker: ${startMarker}`);
        const end = source.indexOf(endMarker, start);
        assert.ok(end > start, `Missing end marker: ${endMarker}`);
        return source.slice(start, end).replace(/\bexport\s+/g, '');
    };
    const baselineBlock = extractBetween(
        scriptSrc,
        'let trackedChatMetadataSnapshotJson = null;',
        'function buildCommittedMetadataBaseline(',
    );
    const syncBlock = extractBetween(
        scriptSrc,
        'export function syncActiveChatWorldbookBinding(',
        'function canUseGranularChatCommit(',
    );

    const targetA = { kind: 'character', characterId: 'Alice', fileName: 'LoreStory' };
    const targetB = { kind: 'character', characterId: 'Bob', fileName: 'OtherStory' };
    let currentTarget = targetA;
    clearActiveChatRevision();

    try {
        const payloadA = [{ chat_metadata: { integrity: 'wb-1' } }];
        attachPayloadRevision(payloadA, targetA, 4);
        acceptActiveChatRevision(targetA, payloadA);

        const sandbox = {
            METADATA_KEY: 'world_info',
            chat_metadata: { integrity: 'wb-1' },
            persistedChatMetadata: () => {
                const m = { ...sandbox.chat_metadata };
                delete m.lastInContextMessageId;
                return m;
            },
            tryResolveActiveChatTarget: () => ({ target: currentTarget }),
            isSameRevisionTarget,
            getActiveChatRevision,
            advanceActiveChatRevision,
            JSON,
        };
        vm.runInNewContext(
            `${baselineBlock}\n${syncBlock}\nglobalThis.__readTracked = () => trackedChatMetadataSnapshotJson;`,
            sandbox,
        );
        sandbox.captureTrackedChatMetadataBaseline();

        // 1. Clean baseline: sets world_info, keeps baseline clean, and advances revision.
        assert.equal(
            sandbox.syncActiveChatWorldbookBinding(
                { kind: 'character', characterId: 'Alice.png', fileName: 'LoreStory.jsonl' },
                '  LoreAlpha  ',
                5,
            ),
            true,
        );
        assert.equal(sandbox.chat_metadata.world_info, 'LoreAlpha');
        assert.equal(getActiveChatRevision(targetA), 5);
        assert.equal(sandbox.__readTracked(), JSON.stringify({ integrity: 'wb-1', world_info: 'LoreAlpha' }));

        // 1b. Out-of-order stale revision (<= current 5) MUST NOT revert world_info.
        assert.equal(sandbox.syncActiveChatWorldbookBinding(targetA, 'OlderLore', 5), false);
        assert.equal(sandbox.syncActiveChatWorldbookBinding(targetA, 'OlderLore', 4), false);
        assert.equal(sandbox.chat_metadata.world_info, 'LoreAlpha');
        assert.equal(getActiveChatRevision(targetA), 5);

        // 2. Dirty baseline: unbinds world_info, advances revision, and preserves dirty tracking for local note.
        sandbox.chat_metadata.note = 'unsaved-local-edit';
        assert.equal(sandbox.syncActiveChatWorldbookBinding(targetA, null, 6), true);
        assert.equal(Object.hasOwn(sandbox.chat_metadata, 'world_info'), false);
        assert.equal(getActiveChatRevision(targetA), 6);
        assert.notEqual(sandbox.__readTracked(), JSON.stringify(sandbox.persistedChatMetadata()));

        // 3. Mismatched active target (chat switched before loadScript resolved): returns false and mutates nothing.
        currentTarget = targetB;
        assert.equal(sandbox.syncActiveChatWorldbookBinding(targetA, 'StaleLore', 7), false);
        assert.equal(Object.hasOwn(sandbox.chat_metadata, 'world_info'), false);
        assert.equal(getActiveChatRevision(targetA), 6);
    } finally {
        clearActiveChatRevision();
    }
});
