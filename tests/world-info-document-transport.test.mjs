import { installHostIdentity } from './helpers/host-identity.mjs';
import assert from 'node:assert/strict';
import test from 'node:test';

import { createInvokeService } from '../src/tauri/main/services/invokes/invoke-service.js';
import {
    commitWorldInfoText,
    deleteWorldInfoByName,
    deleteWorldInfoEntries,
    readWorldInfoBytes,
    readWorldInfoDocument,
    readWorldInfoDocumentWithRevision,
    upsertWorldInfoRawEntries,
} from '../src/tauri/main/services/world-info/world-info-ipc.js';
import {
    importWorldInfoFile,
    normalizeWorldInfoName,
} from '../src/scripts/tauri/ipc/world-info-import-ipc.js';
import {
    clearTrackedWorldInfoRevision,
    getTrackedWorldInfoRevision,
    recordWorldInfoRevision,
} from '../src/scripts/tauri/world-info/revision.js';
import { commandErrorStatus } from '../src/scripts/util/command-error-utils.js';

test.beforeEach(t => t.after(installHostIdentity()));

test('world info direct IPC carries JSON text unchanged in both directions', async () => {
    const document = '{ "z":9007199254740993,"entries":{},"originalData":{"b":"你好 👋","a":1} }';
    const request = `{"name":" Lore ","data":${document}}`;
    const encoder = new TextEncoder();
    const decoder = new TextDecoder();
    const frames = [];
    const service = createInvokeService({
        policies: {},
        async invoke(command, args, options) {
            switch (command) {
                case 'get_world_info':
                    assert.deepEqual(args, { dto: { name: ' Lore ' } });
                    return encoder.encode(document);
                case 'begin_chunked_commit':
                    assert.equal(args?.request?.domain, 'world_info');
                    assert.equal(Object.hasOwn(args.request, 'expectedRevision'), false);
                    return { sessionId: 'world', maxFrameBytes: 11 };
                case 'append_chunked_commit_chunk': {
                    assert.equal(options?.headers?.['commit-domain'], 'world_info');
                    frames.push(Buffer.from(args));
                    return Number(options?.headers?.offset) + args.byteLength;
                }
                case 'finish_chunked_commit':
                    assert.equal(args?.request?.domain, 'world_info');
                    assert.equal(args.request.sessionId, 'world');
                    return undefined;
                default: throw new Error(`Unexpected command ${command}`);
            }
        },
    });
    const bytes = await readWorldInfoBytes(service.safeInvoke, ' Lore ');
    assert.equal(decoder.decode(bytes), document);

    await commitWorldInfoText(service.invokeTransport, request);
    assert.equal(Buffer.concat(frames).toString(), request);
});

test('A-01: world info atomic snapshot read eliminates TOCTOU and stale commit returns 409', async () => {
    const bookName = 'GuardedLore';
    clearTrackedWorldInfoRevision(bookName);
    const encoder = new TextEncoder();
    let currentRevision = 3;
    let currentDocument = '{"entries":{"0":{"uid":0,"content":"v3 snapshot"}}}';
    let nextRid = 1;
    const readers = new Map();
    const seenExpected = [];
    let readChunks = 0;

    const invoke = async (command, args, options) => {
        switch (command) {
            case 'open_world_info_json': {
                assert.equal(args?.dto?.name, bookName);
                const rid = nextRid++;
                // Atomic SQLite read snapshot freezes bytes and revision together.
                readers.set(rid, {
                    bytes: encoder.encode(currentDocument),
                    offset: 0,
                });
                return { readerId: rid, revision: currentRevision };
            }
            case 'read_bytes': {
                const state = readers.get(args.rid);
                assert.ok(state, 'reader must exist');
                readChunks += 1;
                // Interleave an external concurrent write mid-stream after the first chunk!
                if (readChunks === 1 && currentRevision === 3) {
                    currentRevision = 4;
                    currentDocument = '{"entries":{"0":{"uid":0,"content":"external v4"}}}';
                }
                const chunk = state.bytes.slice(state.offset, state.offset + 17);
                state.offset += chunk.byteLength;
                return chunk;
            }
            case 'plugin:resources|close': {
                readers.delete(args.rid);
                return undefined;
            }
            case 'world_info_engine_handle':
                throw new Error('Must NOT issue secondary world_info_engine_handle:get_book_meta IPC');
            case 'begin_chunked_commit':
                assert.equal(args?.request?.domain, 'world_info');
                seenExpected.push(args.request.expectedRevision);
                return { sessionId: 'wi-occ', maxFrameBytes: 4096 };
            case 'append_chunked_commit_chunk':
                assert.equal(options?.headers?.['commit-domain'], 'world_info');
                return Number(options?.headers?.offset) + args.byteLength;
            case 'finish_chunked_commit': {
                assert.equal(args?.request?.domain, 'world_info');
                const expected = seenExpected.at(-1);
                if (expected !== currentRevision) {
                    throw { Conflict: `World book revision conflict: expected ${expected}, current ${currentRevision}` };
                }
                currentRevision += 1;
                return { revision: currentRevision };
            }
            case 'abort_chunked_commit':
                assert.equal(args?.request?.domain, 'world_info');
                return undefined;
            default:
                throw new Error(`Unexpected command ${command}`);
        }
    };

    try {
        // Despite an external mutation bumping server revision to 4 mid-stream,
        // the atomic snapshot keeps the v3 body paired with revision 3.
        const snapshot = await readWorldInfoDocumentWithRevision(invoke, bookName);
        assert.equal(snapshot.document.entries[0].content, 'v3 snapshot');
        assert.equal(snapshot.revision, 3);
        assert.equal(getTrackedWorldInfoRevision(bookName), 3);
        assert.equal(readers.size, 0, 'byte reader must be closed after EOF');

        // Submitting the stale snapshot (expectedRevision=3) against server revision 4 MUST fail with 409.
        const staleBody = JSON.stringify({ name: bookName, data: snapshot.document });
        await assert.rejects(
            () => commitWorldInfoText(invoke, staleBody, {
                expectedRevision: getTrackedWorldInfoRevision(bookName),
            }),
            (error) => commandErrorStatus(error) === 409,
        );

        // Fresh snapshot picks up revision 4 and commits cleanly to revision 5.
        const fresh = await readWorldInfoDocument(invoke, bookName);
        assert.equal(fresh.entries[0].content, 'external v4');
        assert.equal(getTrackedWorldInfoRevision(bookName), 4);
        const committed = await commitWorldInfoText(
            invoke,
            JSON.stringify({ name: bookName, data: fresh }),
            { expectedRevision: getTrackedWorldInfoRevision(bookName) },
        );
        assert.equal(committed.revision, 5);
        recordWorldInfoRevision(bookName, committed.revision);
        assert.equal(getTrackedWorldInfoRevision(bookName), 5);
        assert.deepEqual(seenExpected, [3, 4]);
    } finally {
        clearTrackedWorldInfoRevision(bookName);
    }
});

test('world info open handles missing books (revision 0) and legacy numeric readerId responses', async () => {
    const encoder = new TextEncoder();
    clearTrackedWorldInfoRevision('MissingBook');
    clearTrackedWorldInfoRevision('LegacyBook');
    try {
        const missing = await readWorldInfoDocumentWithRevision(async (command) => {
            assert.equal(command, 'open_world_info_json');
            return null;
        }, 'MissingBook');
        assert.deepEqual(missing, { document: { entries: {} }, revision: 0 });
        assert.equal(getTrackedWorldInfoRevision('MissingBook'), 0);

        recordWorldInfoRevision('LegacyBook', 9);
        let served = false;
        let closedRid = null;
        const legacy = await readWorldInfoDocumentWithRevision(async (command, args) => {
            switch (command) {
                case 'open_world_info_json': return 42;
                case 'read_bytes': {
                    assert.equal(args.rid, 42);
                    if (served) return new Uint8Array(0);
                    served = true;
                    return encoder.encode('{"entries":{"1":{"uid":1,"content":"legacy"}}}');
                }
                case 'plugin:resources|close': {
                    closedRid = args.rid;
                    return undefined;
                }
                default: throw new Error(`Unexpected command ${command}`);
            }
        }, 'LegacyBook');
        assert.equal(legacy.document.entries[1].content, 'legacy');
        assert.equal(legacy.revision, undefined);
        assert.equal(getTrackedWorldInfoRevision('LegacyBook'), undefined);
        assert.equal(closedRid, 42);
    } finally {
        clearTrackedWorldInfoRevision('MissingBook');
        clearTrackedWorldInfoRevision('LegacyBook');
    }
});

test('world info direct IPC commit and delete forward expectedRevision / force and return new revision', async () => {
    const seenBegins = [];
    const seenDeletes = [];
    const frames = [];
    let currentRevision = 2;

    const service = createInvokeService({
        policies: {},
        async invoke(command, args, options) {
            switch (command) {
                case 'begin_chunked_commit':
                    assert.equal(args?.request?.domain, 'world_info');
                    seenBegins.push(args.request);
                    return { sessionId: 'wi-direct', maxFrameBytes: 4096 };
                case 'append_chunked_commit_chunk':
                    assert.equal(options?.headers?.['commit-domain'], 'world_info');
                    frames.push(Buffer.from(args));
                    return Number(options?.headers?.offset) + args.byteLength;
                case 'finish_chunked_commit': {
                    assert.equal(args?.request?.domain, 'world_info');
                    const expected = seenBegins.at(-1)?.expectedRevision;
                    if (expected !== undefined && expected !== currentRevision) {
                        throw { Conflict: `revision mismatch: expected ${expected}, current ${currentRevision}` };
                    }
                    currentRevision += 1;
                    return { revision: currentRevision };
                }
                case 'abort_chunked_commit':
                    assert.equal(args?.request?.domain, 'world_info');
                    return undefined;
                case 'delete_world_info':
                    seenDeletes.push(args?.dto);
                    if (args?.dto?.expectedRevision !== undefined && args.dto.expectedRevision !== currentRevision) {
                        throw { Conflict: `delete revision mismatch` };
                    }
                    return undefined;
                default:
                    throw new Error(`Unexpected command ${command}`);
            }
        },
    });

    // 1. `commitWorldInfoText` with `expectedRevision` preserves raw JSON text byte-for-byte and returns `{ revision }`.
    const rawBody = '{"name":"Lore","data":{"z":9007199254740993,"entries":{}}}';
    const committed = await commitWorldInfoText(service.invokeTransport, rawBody, { expectedRevision: 2 });
    assert.deepEqual(committed, { revision: 3 });
    assert.equal(frames.at(-1).toString(), rawBody);
    assert.deepEqual(seenBegins.at(-1), { domain: 'world_info', expectedRevision: 2 });

    // 2. Stale `expectedRevision` propagates 409 Conflict.
    await assert.rejects(
        () => commitWorldInfoText(service.invokeTransport, '{"name":"Lore","data":{"entries":{}}}', { expectedRevision: 2 }),
        (error) => commandErrorStatus(error) === 409,
    );

    // 3. Omitting `expectedRevision` (force overwrite) omits expectedRevision and succeeds unconditionally.
    const forced = await commitWorldInfoText(service.invokeTransport, '{"name":"Lore","data":{"entries":{}}}');
    assert.deepEqual(forced, { revision: 4 });
    assert.equal(seenBegins.at(-1)?.expectedRevision, undefined);

    // 4. `deleteWorldInfoByName` forwards expectedRevision and rejects stale revision with 409.
    await assert.rejects(
        () => deleteWorldInfoByName(service.safeInvoke, 'Lore', { expectedRevision: 3 }),
        (error) => commandErrorStatus(error) === 409,
    );
    await deleteWorldInfoByName(service.safeInvoke, 'Lore', { expectedRevision: 4 });
    assert.deepEqual(seenDeletes, [
        { name: 'Lore', expectedRevision: 3 },
        { name: 'Lore', expectedRevision: 4 },
    ]);
});

test('normalizeWorldInfoName and importWorldInfoFile invoke native commands with staging cleanup and settings invalidation', async () => {
    const calls = [];
    const invalidated = [];

    // 1. normalizeWorldInfoName validates input and forwards importFilename flag.
    await assert.rejects(() => normalizeWorldInfoName(''), /World file must have a name/);
    const sanitized = await normalizeWorldInfoName('Dragon Lore.json', { importFilename: true }, {
        invoke: async (command, args) => {
            calls.push({ command, args });
            return { name: 'Dragon Lore' };
        },
    });
    assert.deepEqual(sanitized, { name: 'Dragon Lore' });
    assert.deepEqual(calls.at(-1), {
        command: 'normalize_world_info_name',
        args: { dto: { name: 'Dragon Lore.json', import_filename: true } },
    });

    // 2. importWorldInfoFile with convertedData sends JSON directly without staging and invalidates settings cache.
    const jsonFile = new File(['{"entries":{}}'], 'lore.json', { type: 'application/json' });
    const importedConverted = await importWorldInfoFile(
        { file: jsonFile, convertedData: '{"entries":{"0":{"uid":0}}}' },
        {
            invoke: async (command, args) => {
                calls.push({ command, args });
                return { name: 'lore' };
            },
            invalidateAll: command => invalidated.push(command),
            materializeUploadFile: async () => {
                throw new Error('Must not stage file when convertedData is provided');
            },
        },
    );
    assert.deepEqual(importedConverted, { name: 'lore' });
    assert.deepEqual(calls.at(-1), {
        command: 'import_world_info',
        args: {
            dto: {
                file_path: '',
                original_filename: 'lore.json',
                converted_data: '{"entries":{"0":{"uid":0}}}',
            },
        },
    });
    assert.deepEqual(invalidated, ['get_sillytavern_settings']);

    // 3. importWorldInfoFile without convertedData stages file, invokes native command, invalidates cache, and cleans up.
    let cleanups = 0;
    const rawFile = new File([new Uint8Array([1, 2, 3])], 'card.png', { type: 'image/png' });
    const importedStaged = await importWorldInfoFile(
        { file: rawFile },
        {
            materializeUploadFile: async (file, options) => {
                assert.equal(file, rawFile);
                assert.deepEqual(options, { kind: 'worldinfo-import', preferredName: 'card.png' });
                return { filePath: '/tmp/card.png', cleanup: async () => { cleanups += 1; } };
            },
            invoke: async (command, args) => {
                calls.push({ command, args });
                return { name: 'card' };
            },
            invalidateAll: command => invalidated.push(command),
        },
    );
    assert.deepEqual(importedStaged, { name: 'card' });
    assert.equal(cleanups, 1);
    assert.deepEqual(calls.at(-1), {
        command: 'import_world_info',
        args: {
            dto: {
                file_path: '/tmp/card.png',
                original_filename: 'card.png',
                converted_data: null,
            },
        },
    });
    assert.deepEqual(invalidated, ['get_sillytavern_settings', 'get_sillytavern_settings']);

    // 4. Staged upload cleanup still runs if import_world_info fails.
    await assert.rejects(
        () => importWorldInfoFile(
            { file: rawFile },
            {
                materializeUploadFile: async () => ({
                    filePath: '/tmp/failing.png',
                    cleanup: async () => { cleanups += 1; },
                }),
                invoke: async () => { throw new Error('import failed'); },
                invalidateAll: command => invalidated.push(command),
            },
        ),
        /import failed/,
    );
    assert.equal(cleanups, 2);
});

test('readWorldInfoDocumentWithRevision falls back to get_world_info on wrapped Unsupported cause errors and rethrows other errors', async () => {
    const encoder = new TextEncoder();
    const bookName = 'WrappedUnsupportedBook';
    clearTrackedWorldInfoRevision(bookName);

    try {
        // 1. Direct Error wrapping { Unsupported: ... } in error.cause
        recordWorldInfoRevision(bookName, 7);
        const directCalls = [];
        const directResult = await readWorldInfoDocumentWithRevision(async (command, args) => {
            directCalls.push({ command, args });
            if (command === 'open_world_info_json') {
                throw new Error('open_world_info_json unsupported', {
                    cause: { Unsupported: 'open_world_info_json is not supported by this host' },
                });
            }
            if (command === 'get_world_info') {
                return encoder.encode('{"entries":{"0":{"uid":0,"content":"fallback-direct"}}}');
            }
            throw new Error(`Unexpected command ${command}`);
        }, bookName);

        assert.deepEqual(directCalls.map((c) => c.command), ['open_world_info_json', 'get_world_info']);
        assert.equal(directResult.document.entries[0].content, 'fallback-direct');
        assert.equal(directResult.revision, undefined);
        assert.equal(getTrackedWorldInfoRevision(bookName), undefined);

        // 2. End-to-end through real createInvokeService().safeInvoke wrapping raw { Unsupported } into Error.cause
        recordWorldInfoRevision(bookName, 12);
        const serviceCalls = [];
        const service = createInvokeService({
            policies: {},
            async invoke(command) {
                serviceCalls.push(command);
                if (command === 'open_world_info_json') {
                    throw { Unsupported: 'Mock host does not implement open_world_info_json' };
                }
                if (command === 'get_world_info') {
                    return encoder.encode('{"entries":{"2":{"uid":2,"content":"fallback-safeInvoke"}}}');
                }
                throw new Error(`Unexpected command ${command}`);
            },
        });
        const serviceResult = await readWorldInfoDocumentWithRevision(service.safeInvoke, bookName);
        assert.deepEqual(serviceCalls, ['open_world_info_json', 'get_world_info']);
        assert.equal(serviceResult.document.entries[2].content, 'fallback-safeInvoke');
        assert.equal(serviceResult.revision, undefined);
        assert.equal(getTrackedWorldInfoRevision(bookName), undefined);

        // 3. Non-Unsupported wrapped error MUST still reject without falling back
        let fallbackCalled = false;
        await assert.rejects(
            () => readWorldInfoDocumentWithRevision(async (command) => {
                if (command === 'open_world_info_json') {
                    throw new Error('disk failure', { cause: { InternalServerError: 'sqlite busy' } });
                }
                fallbackCalled = true;
                return encoder.encode('{}');
            }, bookName),
            /disk failure/,
        );
        assert.equal(fallbackCalled, false);
    } finally {
        clearTrackedWorldInfoRevision(bookName);
    }
});

test('C2: upsertWorldInfoRawEntries and deleteWorldInfoEntries forward incremental payloads, revisions, and propagate 409 conflicts', async () => {
    const seenRequests = [];
    let currentRevision = 4;

    const invoke = async (command, args) => {
        assert.equal(command, 'world_info_engine_handle');
        const req = args?.request;
        seenRequests.push(req);
        if (req.expectedRevision !== undefined && req.expectedRevision !== currentRevision) {
            throw { Conflict: `World book revision conflict: expected ${req.expectedRevision}, current ${currentRevision}` };
        }
        if (req.action === 'upsert_raw_entries') {
            currentRevision += 1;
            return {
                entries: req.entries.map((item) => ({
                    uid: item.rawEntry.uid,
                    entryKey: item.entryKey,
                    content: item.rawEntry.content,
                })),
                revision: currentRevision,
            };
        }
        if (req.action === 'delete_entries') {
            currentRevision += 1;
            return {
                deleted: req.uids.length,
                revision: currentRevision,
            };
        }
        throw new Error(`Unexpected action ${req.action}`);
    };

    // 1. Upsert raw entry with expectedRevision & originalDataEntries.
    const upsertRes = await upsertWorldInfoRawEntries(
        invoke,
        'LoreBook',
        [{ entryKey: '0', rawEntry: { uid: 0, key: ['dragon'], content: 'Fire', displayIndex: 2 } }],
        {
            expectedRevision: 4,
            originalDataEntries: { 0: { uid: 0, keys: ['dragon'], content: 'Fire' } },
        },
    );
    assert.equal(upsertRes.revision, 5);
    assert.equal(upsertRes.entries.length, 1);
    assert.deepEqual(seenRequests[0], {
        action: 'upsert_raw_entries',
        bookName: 'LoreBook',
        entries: [{ entryKey: '0', rawEntry: { uid: 0, key: ['dragon'], content: 'Fire', displayIndex: 2 } }],
        expectedRevision: 4,
        originalDataEntries: { 0: { uid: 0, keys: ['dragon'], content: 'Fire' } },
    });

    // 2. Empty originalDataEntries is omitted cleanly from payload.
    const upsertNoOrig = await upsertWorldInfoRawEntries(
        invoke,
        'LoreBook',
        [{ entryKey: '1', rawEntry: { uid: 1, content: 'Ice' } }],
        { expectedRevision: 5, originalDataEntries: {} },
    );
    assert.equal(upsertNoOrig.revision, 6);
    assert.equal(Object.hasOwn(seenRequests[1], 'originalDataEntries'), false);

    // 3. Stale expectedRevision on upsert rejects with 409 Conflict.
    await assert.rejects(
        () => upsertWorldInfoRawEntries(
            invoke,
            'LoreBook',
            [{ entryKey: '0', rawEntry: { uid: 0, content: 'Stale' } }],
            { expectedRevision: 5 },
        ),
        (error) => commandErrorStatus(error) === 409,
    );

    // 4. Delete entries forwards syncOriginalData & expectedRevision and returns { deleted, revision }.
    const deleteRes = await deleteWorldInfoEntries(invoke, 'LoreBook', [0, 1], {
        expectedRevision: 6,
        syncOriginalData: true,
    });
    assert.deepEqual(deleteRes, { deleted: 2, revision: 7 });
    assert.deepEqual(seenRequests.at(-1), {
        action: 'delete_entries',
        bookName: 'LoreBook',
        uids: [0, 1],
        expectedRevision: 6,
        syncOriginalData: true,
    });

    // 5. Stale expectedRevision on delete rejects with 409 Conflict.
    await assert.rejects(
        () => deleteWorldInfoEntries(invoke, 'LoreBook', [0], { expectedRevision: 6 }),
        (error) => commandErrorStatus(error) === 409,
    );
});
