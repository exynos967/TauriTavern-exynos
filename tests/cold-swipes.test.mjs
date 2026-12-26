import assert from 'node:assert/strict';
import test from 'node:test';
import {
    acceptColdChatPayload, discardColdChatPayload, hydrateMessageSwipes, loadColdChatPayload,
    releaseCurrentSwipeSource,
} from '../src/scripts/tauri/chat/cold-swipes.js';
import {
    clearActiveChatRevision,
    getActiveChatRevision,
    getPayloadRevision,
} from '../src/scripts/tauri/chat/commit.js';

const original = {
    mes: 'current body', swipe_id: 1, swipes: ['older', 'active'],
    swipe_info: [{ extra: { state: 'old' } }, { extra: { state: 'current' } }],
    variables: [{ score: 0 }, { score: 1 }], extra: { content: 'live' },
    chat_metadata: { integrity: 'ordinary message data' },
};

function cold(sourceId = 0) {
    return { ...structuredClone(original), swipes: [null, 'active'], swipe_info: [null, { extra: { state: 'current' } }], tt_swipe_cold: { sourceId, record: 3 } };
}

function installHost(invoke) {
    const previous = globalThis.window;
    globalThis.window = { __TAURI_INTERNALS__: { invoke } };
    return () => { globalThis.window = previous; };
}

function byteStream(text) {
    const bytes = new TextEncoder().encode(text);
    return [bytes.subarray(0, 7), bytes.subarray(7), new Uint8Array(0)];
}

test('hydration fills nulls in place and preserves edits, appended slots, selection and JSR variables, and ignores a late duplicate read', async () => {
    const gates = [Promise.withResolvers(), Promise.withResolvers()];
    const streams = new Map();
    const closed = [];
    let reads = 0;
    const restore = installHost(async (command, args) => {
        if (command === 'open_cold_swipe_record') {
            assert.deepEqual(args, {sourceId:0,record:3});
            const index = reads++;
            await gates[index].promise;
            streams.set(index + 10, byteStream(JSON.stringify(original)));
            return index + 10;
        }
        if (command === 'read_bytes') return streams.get(args.rid).shift();
        if (command === 'plugin:resources|close') { closed.push(args.rid); return; }
        throw new Error(command);
    });
    try {
        const message = cold();
        const swipes = message.swipes;
        const info = message.swipe_info;
        const first = hydrateMessageSwipes(message);
        const second = hydrateMessageSwipes(message);
        message.mes = 'edited body';
        message.swipes[1] = 'edited active';
        message.swipe_info[1] = { extra: { edited: true } };
        message.variables[1].score = 9;
        message.swipe_info[0] = { extra: { historicalEdit: true } };
        message.swipes.push('appended one', 'appended two');
        message.swipe_info.push({}, { extra: { appended: true } });
        message.swipe_id = 3;
        gates[0].resolve();
        await first;
        assert.equal(message.swipes, swipes);
        assert.equal(message.swipe_info, info);
        assert.deepEqual(message.swipes, ['older', 'edited active', 'appended one', 'appended two']);
        assert.deepEqual(message.swipe_info, [{ extra: { historicalEdit: true } }, { extra: { edited: true } }, {}, { extra: { appended: true } }]);
        assert.equal(message.swipe_id, 3);
        assert.deepEqual(message.swipe_info[1], { extra: { edited: true } });
        assert.equal(message.variables[1].score, 9);
        assert.equal(message.mes, 'edited body');
        assert.equal(message.tt_swipe_cold, undefined);
        message.swipes[0] = 'edited after hydration';
        gates[1].resolve();
        await second;
        assert.equal(message.swipes[0], 'edited after hydration');
        assert.deepEqual(closed, [10, 11]);
    } finally { restore(); }
});

test('current and candidate sources close independently on acceptance, stale load and parse failure', async () => {
    let source = 0;
    const streams = new Map();
    const closed = [];
    const restore = installHost(async (command, args) => {
        if (command === 'open_cold_chat') {
            source++;
            streams.set(source + 100, byteStream(source === 3 ? '{invalid' : JSON.stringify({chat_metadata:{}}) + '\n' + JSON.stringify(cold(source))));
            return { sourceId:source, readerId:source + 100 };
        }
        if (command === 'read_bytes') return streams.get(args.rid).shift();
        if (command === 'plugin:resources|close') { closed.push(args.rid); return; }
        throw new Error(command);
    });
    try {
        const active = await loadColdChatPayload({kind:'group',chatId:'active'}, false);
        active.shift();
        acceptColdChatPayload(active);
        discardColdChatPayload(active);
        assert.deepEqual(closed, [101]);
        const stale = await loadColdChatPayload({kind:'group',chatId:'stale'}, false);
        discardColdChatPayload(stale);
        assert.deepEqual(closed, [101, 102, 2]);
        await assert.rejects(loadColdChatPayload({kind:'group',chatId:'invalid'}, false), /Invalid JSONL/);
        assert.ok(closed.includes(3));
        assert.ok(!closed.includes(1));
        releaseCurrentSwipeSource();
        assert.equal(closed.at(-1), 1);
    } finally { restore(); }
});

test('hydration rejects shortened arrays without partially filling either array', async () => {
    let stream;
    const restore = installHost(async (command) => {
        if (command === 'open_cold_swipe_record') { stream = byteStream(JSON.stringify(original)); return 10; }
        if (command === 'read_bytes') return stream.shift();
        if (command === 'plugin:resources|close') return;
        throw new Error(command);
    });
    try {
        const message = cold();
        message.swipe_info.pop();
        const before = structuredClone(message);
        await assert.rejects(hydrateMessageSwipes(message), /shortened/);
        assert.deepEqual(message, before);
    } finally { restore(); }
});

test('A-03 (cold_swipes): parse failure or discarded cold read never mutates accepted chat revision', async () => {
    const target = { kind: 'group', chatId: 'cold-occ' };
    clearActiveChatRevision();
    let source = 0;
    const streams = new Map();
    const closed = [];
    const restore = installHost(async (command, args) => {
        if (command === 'open_cold_chat') {
            source += 1;
            const readerId = source + 200;
            if (source === 1) {
                streams.set(readerId, byteStream(`${JSON.stringify({ chat_metadata: {} })}\n${JSON.stringify(cold(source))}`));
                return { sourceId: source, readerId, revision: 4 };
            }
            if (source === 2) {
                streams.set(readerId, byteStream('{invalid-cold-jsonl'));
                return { sourceId: source, readerId, revision: 9 };
            }
            streams.set(readerId, byteStream(`${JSON.stringify({ chat_metadata: {} })}\n${JSON.stringify(cold(source))}`));
            return { sourceId: source, readerId, revision: 11 };
        }
        if (command === 'read_bytes') return streams.get(args.rid).shift();
        if (command === 'plugin:resources|close') { closed.push(args.rid); return; }
        throw new Error(command);
    });

    try {
        const active = await loadColdChatPayload(target, false);
        assert.equal(getPayloadRevision(active, target), 4);
        assert.equal(getActiveChatRevision(target), undefined);
        active.shift();
        acceptColdChatPayload(active);
        assert.equal(getActiveChatRevision(target), 4);

        // Parse failure with higher revision must not pollute accepted revision 4.
        await assert.rejects(() => loadColdChatPayload(target, false), /Invalid JSONL/);
        assert.equal(getActiveChatRevision(target), 4);
        assert.ok(closed.includes(2));

        // Discarded newer cold load must not pollute accepted revision 4.
        const stale = await loadColdChatPayload(target, false);
        assert.equal(getPayloadRevision(stale, target), 11);
        assert.equal(getActiveChatRevision(target), 4);
        discardColdChatPayload(stale);
        assert.equal(getPayloadRevision(stale, target), undefined);
        assert.equal(getActiveChatRevision(target), 4);
        assert.ok(closed.includes(3));
    } finally {
        releaseCurrentSwipeSource();
        clearActiveChatRevision();
        restore();
    }
});

test('aborted cold chat loads stop reading immediately, close reader and source once, and keep active source and revision intact', async () => {
    const target = { kind: 'character', characterId: 'Alice', fileName: 'cold-abort' };
    clearActiveChatRevision();
    let nextSource = 0;
    const streams = new Map();
    const closed = [];
    const readCounts = new Map();
    let openCalls = 0;
    let openGate = null;
    let readGate = null;

    const multiChunk = () => {
        const text = `${JSON.stringify({ chat_metadata: {} })}\n${JSON.stringify(cold(nextSource))}`;
        const bytes = new TextEncoder().encode(text);
        const chunks = [];
        for (let offset = 0; offset < bytes.length; offset += 8) {
            chunks.push(bytes.subarray(offset, offset + 8));
        }
        chunks.push(new Uint8Array(0));
        return chunks;
    };

    const restore = installHost(async (command, args) => {
        if (command === 'open_cold_chat') {
            openCalls += 1;
            nextSource += 1;
            const sourceId = nextSource;
            const readerId = sourceId + 300;
            streams.set(readerId, multiChunk());
            if (openGate) {
                const gate = openGate;
                openGate = null;
                gate.entered.resolve();
                await gate.release.promise;
            }
            return { sourceId, readerId, revision: sourceId * 10 };
        }
        if (command === 'read_bytes') {
            readCounts.set(args.rid, (readCounts.get(args.rid) ?? 0) + 1);
            if (readGate && readGate.rid === args.rid) {
                const gate = readGate;
                readGate = null;
                gate.entered.resolve();
                await gate.release.promise;
            }
            return streams.get(args.rid)?.shift() ?? new Uint8Array(0);
        }
        if (command === 'plugin:resources|close') {
            closed.push(args.rid);
            return;
        }
        throw new Error(command);
    });

    try {
        // 1. Accept an active cold chat (sourceId=1, revision=10).
        const active = await loadColdChatPayload(target, false);
        active.shift();
        acceptColdChatPayload(active, target);
        assert.equal(getActiveChatRevision(target), 10);
        assert.deepEqual(closed, [301]);

        // 2. Pre-aborted signal must not call open_cold_chat or read_bytes.
        const preAborted = new AbortController();
        preAborted.abort();
        const opensBefore = openCalls;
        await assert.rejects(
            () => loadColdChatPayload(target, false, { signal: preAborted.signal }),
            error => error?.name === 'AbortError',
        );
        assert.equal(openCalls, opensBefore);
        assert.equal(getActiveChatRevision(target), 10);
        assert.ok(!closed.includes(1));

        // 3. Abort while open_cold_chat is in flight closes reader and source once with zero read_bytes.
        const openAbortCtrl = new AbortController();
        const openPendingGate = { entered: Promise.withResolvers(), release: Promise.withResolvers() };
        openGate = openPendingGate;
        const openPending = loadColdChatPayload(target, false, { signal: openAbortCtrl.signal });
        await openPendingGate.entered.promise;
        openAbortCtrl.abort();
        openPendingGate.release.resolve();
        await assert.rejects(() => openPending, error => error?.name === 'AbortError');
        assert.equal(readCounts.get(302) ?? 0, 0);
        assert.equal(closed.filter(id => id === 302).length, 1);
        assert.equal(closed.filter(id => id === 2).length, 1);
        assert.ok(!closed.includes(1));
        assert.equal(getActiveChatRevision(target), 10);

        // 4. Abort mid-stream during chunk 1 stops further read_bytes and closes reader & source once.
        const streamAbortCtrl = new AbortController();
        const gate = { rid: 303, entered: Promise.withResolvers(), release: Promise.withResolvers() };
        readGate = gate;
        const streamPending = loadColdChatPayload(target, false, { signal: streamAbortCtrl.signal });
        await gate.entered.promise;
        streamAbortCtrl.abort();
        await assert.rejects(() => streamPending, error => error?.name === 'AbortError');
        gate.release.resolve();
        await Promise.resolve();
        assert.equal(readCounts.get(303), 1);
        assert.equal(closed.filter(id => id === 303).length, 1);
        assert.equal(closed.filter(id => id === 3).length, 1);
        assert.ok(!closed.includes(1));
        assert.equal(getActiveChatRevision(target), 10);
    } finally {
        releaseCurrentSwipeSource();
        clearActiveChatRevision();
        restore();
    }
});
