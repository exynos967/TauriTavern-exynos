import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { installHostIdentity } from './helpers/host-identity.mjs';
import { createByteCommitHandlers, createWorldInfoOpenHandlers } from './helpers/ipc-commit-stub.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const encodeJson = (value) => new TextEncoder().encode(JSON.stringify(value));

const persistenceHook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (specifier.startsWith('/tauri/')) {
            return {
                url: pathToFileURL(path.join(REPO_ROOT, 'src', specifier.slice(1))).href,
                shortCircuit: true,
            };
        }
        if (context.parentURL?.endsWith('/src/scripts/world-info-persistence.js')) {
            if (specifier === './events.js') return { url: 'tt-wi-mock:events.js', shortCircuit: true };
            if (specifier === './constants.js') return { url: 'tt-wi-mock:constants.js', shortCircuit: true };
            if (specifier === './utils.js') return { url: 'tt-wi-mock:utils.js', shortCircuit: true };
            if (specifier === '../tauri/main/services/lifecycle/lifecycle-flush-service.js') {
                return { url: 'tt-wi-mock:lifecycle-flush-service.js', shortCircuit: true };
            }
        }
        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (url === 'tt-wi-mock:events.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const event_types = {
                        WORLDINFO_UPDATED: 'worldinfo_updated',
                        CHAT_CHANGED: 'chat_changed',
                        CHAT_LOADED: 'chat_loaded',
                        GENERATION_STARTED: 'generation_started',
                        GENERATE_BEFORE_COMBINE_PROMPTS: 'generate_before_combine_prompts',
                    };
                    const listeners = new Map();
                    export const eventSource = {
                        on(type, fn) {
                            const list = listeners.get(type) ?? [];
                            list.push(fn);
                            listeners.set(type, list);
                        },
                        makeFirst(type, fn) {
                            const list = listeners.get(type) ?? [];
                            list.unshift(fn);
                            listeners.set(type, list);
                        },
                        async emit(type, ...args) {
                            for (const fn of [...(listeners.get(type) ?? [])]) {
                                await fn(...args);
                            }
                        },
                    };
                `,
            };
        }
        if (url === 'tt-wi-mock:constants.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const debounce_timeout = { relaxed: 5000 };',
            };
        }
        if (url === 'tt-wi-mock:utils.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function debounce(fn, wait) {
                        let timer = null;
                        const wrapped = (...args) => {
                            if (timer !== null) clearTimeout(timer);
                            timer = setTimeout(() => { timer = null; fn(...args); }, wait);
                            timer.unref?.();
                        };
                        wrapped.cancel = () => {
                            if (timer !== null) {
                                clearTimeout(timer);
                                timer = null;
                            }
                        };
                        return wrapped;
                    }
                    export function cancelDebounce(fn) {
                        fn?.cancel?.();
                    }
                `,
            };
        }
        if (url === 'tt-wi-mock:lifecycle-flush-service.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function registerLifecycleFlushHandler() {}',
            };
        }
        return nextLoad(url, context);
    },
});

const persistence = await import('../src/scripts/world-info-persistence.js');
const { createWorldInfoEngineHandler, createWorldInfoState } = await import(
    './helpers/mock-tauri-host/protocols/world-info-commit.js'
);

test.after(() => {
    persistenceHook.deregister();
});

const originalWindow = globalThis.window;
const originalToastr = globalThis.toastr;

test.beforeEach((t) => {
    t.after(installHostIdentity());
    globalThis.toastr = { error() {} };
});

test.afterEach(() => {
    if (originalWindow === undefined) delete globalThis.window;
    else globalThis.window = originalWindow;
    if (originalToastr === undefined) delete globalThis.toastr;
    else globalThis.toastr = originalToastr;
});

function installInvokeMock(handlers) {
    globalThis.window = {
        __TAURI_INTERNALS__: {
            invoke: async (command, args, options) => {
                if (Object.hasOwn(handlers, command)) {
                    return handlers[command](args, options);
                }
                throw new Error(`Unexpected IPC command: ${command}`);
            },
        },
    };
}

test('C2-R1-05 (P1-04): debounced incompatible expectedRevision mutations never drop prior dirty entries or downgrade full saves', async () => {
    const bookChain = 'QueueChainBook';
    const bookConflict = 'QueueConflictBook';
    const bookFull = 'QueueFullPreservedBook';

    const remote = new Map([
        [bookChain, {
            data: {
                entries: {
                    0: { uid: 0, key: ['a'], content: 'a-v1' },
                    1: { uid: 1, key: ['b'], content: 'b-v1' },
                },
            },
            revision: 1,
        }],
        [bookConflict, {
            data: {
                entries: {
                    0: { uid: 0, key: ['a'], content: 'a-v1' },
                    1: { uid: 1, key: ['b'], content: 'b-v1' },
                },
            },
            revision: 1,
        }],
        [bookFull, {
            data: {
                entries: {
                    0: { uid: 0, key: ['a'], content: 'a-v1' },
                    1: { uid: 1, key: ['b'], content: 'b-v1' },
                },
            },
            revision: 1,
        }],
    ]);

    const fullCommits = [];
    const engineCalls = [];

    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const book = remote.get(dto.name);
            return book ? { bytes: encodeJson(book.data), revision: book.revision } : null;
        }),
        ...createByteCommitHandlers('world_info', ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            fullCommits.push({ name, expectedRevision: metadata?.expectedRevision, data: structuredClone(data) });
            const book = remote.get(name);
            const current = book?.revision ?? 0;
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== current) {
                throw { Conflict: `Full conflict on ${name}: expected ${metadata.expectedRevision}, current ${current}` };
            }
            const next = current + 1;
            remote.set(name, { data: structuredClone(data), revision: next });
            return { revision: next };
        }),
        world_info_engine_handle: ({ request }) => {
            engineCalls.push(structuredClone(request));
            const book = remote.get(request.bookName);
            const current = book?.revision ?? 0;
            if (request.expectedRevision !== undefined && request.expectedRevision !== current) {
                throw { Conflict: `Engine conflict on ${request.bookName}: expected ${request.expectedRevision}, current ${current}` };
            }
            if (request.action === 'upsert_raw_entries') {
                for (const item of request.entries) {
                    book.data.entries[item.entryKey] = structuredClone(item.rawEntry);
                }
                book.revision = current + 1;
                return { entries: request.entries.map((i) => i.rawEntry), revision: book.revision };
            }
            throw { Unsupported: `Unexpected action ${request.action}` };
        },
    });

    try {
        // Case 1: Entry A (implicit rev 1) followed by Entry B (explicit expectedRevision=2)
        // in the SAME debounce window -> both persist in FIFO order (1 -> 2 -> 3), A is NOT dropped,
        // and mutating doc after B is enqueued cannot pollute A's frozen snapshot.
        const doc1 = await persistence.loadWorldInfo(bookChain);
        doc1.entries[0].content = 'a-v2';
        await persistence.saveWorldInfoEntry(bookChain, doc1, 0, false);
        doc1.entries[1].content = 'b-v2';
        await persistence.saveWorldInfoEntry(bookChain, doc1, 1, false, { expectedRevision: 2 });
        // Post-enqueue in-place edit on entry 0 must NOT corrupt entry A's frozen snapshot.
        doc1.entries[0].content = 'a-mutated-later';

        await persistence.flushWorldInfoSaves('test_chain', [bookChain]);
        const chainCalls = engineCalls.filter((c) => c.bookName === bookChain);
        assert.equal(chainCalls.length, 2);
        assert.equal(chainCalls[0].expectedRevision, 1);
        assert.deepEqual(chainCalls[0].entries.map((e) => [e.entryKey, e.rawEntry.content]), [['0', 'a-v2']]);
        assert.equal(chainCalls[1].expectedRevision, 2);
        assert.deepEqual(chainCalls[1].entries.map((e) => [e.entryKey, e.rawEntry.content]), [['1', 'b-v2']]);
        assert.equal(remote.get(bookChain).revision, 3);
        assert.equal(remote.get(bookChain).data.entries[0].content, 'a-v2');
        assert.equal(remote.get(bookChain).data.entries[1].content, 'b-v2');

        // Case 2: Entry A (implicit rev 1) followed by Entry B with incompatible explicit expectedRevision=99
        // -> Entry A persists (rev 1 -> 2) and is NOT silently dropped; Entry B hits explicit 409 conflict!
        const doc2 = await persistence.loadWorldInfo(bookConflict);
        doc2.entries[0].content = 'a-saved-first';
        await persistence.saveWorldInfoEntry(bookConflict, doc2, 0, false);
        doc2.entries[1].content = 'b-conflicts';
        await persistence.saveWorldInfoEntry(bookConflict, doc2, 1, false, { expectedRevision: 99 });

        await assert.rejects(
            () => persistence.flushWorldInfoSaves('test_conflict', [bookConflict]),
            (err) => persistence.isWorldInfoConflictError(err),
        );
        assert.equal(remote.get(bookConflict).revision, 2);
        assert.equal(remote.get(bookConflict).data.entries[0].content, 'a-saved-first');
        assert.equal(remote.get(bookConflict).data.entries[1].content, 'b-v1');
        assert.equal(persistence.hasWorldInfoConflict(bookConflict), true);
        const conflict = persistence.getWorldInfoConflict(bookConflict);
        assert.equal(conflict.expectedRevision, 99);
        assert.equal(conflict.localData.entries[0].content, 'a-saved-first');
        assert.equal(conflict.localData.entries[1].content, 'b-conflicts');

        // Case 3: Pending `full` save followed by an `incremental` edit with different explicit expectedRevision=2
        // -> `full` is NEVER downgraded to `incremental` and executes first with its pristine snapshot!
        const doc3 = await persistence.loadWorldInfo(bookFull);
        doc3.entries[0].content = 'full-a-v2';
        doc3.customTopLevel = 'kept-by-full';
        await persistence.saveWorldInfo(bookFull, doc3, false);
        doc3.entries[1].content = 'inc-b-v2';
        await persistence.saveWorldInfoEntry(bookFull, doc3, 1, false, { expectedRevision: 2 });

        await persistence.flushWorldInfoSaves('test_full_preserved', [bookFull]);
        const bookFullCommits = fullCommits.filter((c) => c.name === bookFull);
        const bookFullEngine = engineCalls.filter((c) => c.bookName === bookFull);
        assert.equal(bookFullCommits.length, 1, 'pending full save must NOT be downgraded to incremental');
        assert.equal(bookFullCommits[0].expectedRevision, 1);
        assert.equal(bookFullCommits[0].data.customTopLevel, 'kept-by-full');
        assert.equal(bookFullCommits[0].data.entries[0].content, 'full-a-v2');
        assert.equal(bookFullCommits[0].data.entries[1].content, 'b-v1', 'full snapshot must not leak later non-coalescing edit');
        assert.equal(bookFullEngine.length, 1);
        assert.equal(bookFullEngine[0].expectedRevision, 2);
        assert.deepEqual(bookFullEngine[0].entries.map((e) => [e.entryKey, e.rawEntry.content]), [['1', 'inc-b-v2']]);
        assert.equal(remote.get(bookFull).revision, 3);
        assert.equal(remote.get(bookFull).data.customTopLevel, 'kept-by-full');
        assert.equal(remote.get(bookFull).data.entries[0].content, 'full-a-v2');
        assert.equal(remote.get(bookFull).data.entries[1].content, 'inc-b-v2');
    } finally {
        persistence.discardWorldInfoDocument(bookChain);
        persistence.discardWorldInfoDocument(bookConflict);
        persistence.discardWorldInfoDocument(bookFull);
    }
});

test('C2-R1-06 (P2-01): partial success in delete -> upsert propagates revision and never resends completed delete on retry or conflict', async () => {
    const bookImplicit = 'PartialImplicitBook';
    const bookExplicit = 'PartialExplicitBook';
    const bookMerge = 'PartialMergeBook';
    const bookConflict = 'PartialConflictBook';

    const makeBook = () => ({
        data: {
            entries: {
                0: { uid: 0, key: ['del'], content: 'to-delete' },
                1: { uid: 1, key: ['up'], content: 'v1' },
                2: { uid: 2, key: ['extra'], content: 'extra-v1' },
            },
        },
        revision: 1,
    });

    const remote = new Map([
        [bookImplicit, makeBook()],
        [bookExplicit, makeBook()],
        [bookMerge, makeBook()],
        [bookConflict, makeBook()],
    ]);

    const calls = [];
    const failOnceUpsertBooks = new Set([bookImplicit, bookExplicit, bookMerge]);
    const conflictOnUpsertBooks = new Set([bookConflict]);
    let mergeUpsertGate = null;

    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const book = remote.get(dto.name);
            return book ? { bytes: encodeJson(book.data), revision: book.revision } : null;
        }),
        world_info_engine_handle: async ({ request }) => {
            calls.push(structuredClone(request));
            const book = remote.get(request.bookName);
            const current = book?.revision ?? 0;

            if (request.action === 'upsert_raw_entries' && request.bookName === bookMerge && mergeUpsertGate) {
                const gate = mergeUpsertGate;
                mergeUpsertGate = null;
                gate.started.resolve();
                await gate.release.promise;
            }

            if (request.action === 'upsert_raw_entries' && conflictOnUpsertBooks.has(request.bookName)) {
                // Simulate external concurrent edit bumping server revision after delete completed!
                book.revision = current + 1;
                throw { Conflict: `External concurrent edit: expected ${request.expectedRevision}, current ${book.revision}` };
            }

            if (request.expectedRevision !== undefined && request.expectedRevision !== current) {
                throw { Conflict: `Revision conflict on ${request.bookName}: expected ${request.expectedRevision}, current ${current}` };
            }

            if (request.action === 'delete_entries') {
                for (const uid of request.uids) {
                    delete book.data.entries[String(uid)];
                }
                book.revision = current + 1;
                return { deleted: request.uids.length, revision: book.revision };
            }

            if (request.action === 'upsert_raw_entries') {
                if (failOnceUpsertBooks.delete(request.bookName)) {
                    throw { InternalServerError: 'transient sqlite busy' };
                }
                for (const item of request.entries) {
                    book.data.entries[item.entryKey] = structuredClone(item.rawEntry);
                }
                book.revision = current + 1;
                return { entries: request.entries.map((i) => i.rawEntry), revision: book.revision };
            }

            throw { Unsupported: `Unexpected action ${request.action}` };
        },
    });

    try {
        // 1. Implicit revision: delete (1 -> 2) succeeds, upsert fails transiently -> retry uses rev 2 and NEVER resends delete!
        const docImp = await persistence.loadWorldInfo(bookImplicit);
        delete docImp.entries[0];
        await persistence.deleteWorldInfoEntryMutation(bookImplicit, docImp, 0, false);
        docImp.entries[1].content = 'v2-implicit';
        await persistence.saveWorldInfoEntry(bookImplicit, docImp, 1, false);

        await assert.rejects(() => persistence.flushWorldInfoSaves('first_try', [bookImplicit]), /transient sqlite busy/);
        await persistence.flushWorldInfoSaves('retry', [bookImplicit]);

        const impCalls = calls.filter((c) => c.bookName === bookImplicit);
        assert.deepEqual(
            impCalls.map((c) => [c.action, c.expectedRevision]),
            [
                ['delete_entries', 1],
                ['upsert_raw_entries', 2],
                ['upsert_raw_entries', 2],
            ],
        );
        assert.equal(remote.get(bookImplicit).revision, 3);
        assert.equal(remote.get(bookImplicit).data.entries[0], undefined);
        assert.equal(remote.get(bookImplicit).data.entries[1].content, 'v2-implicit');

        // 2. Explicit expectedRevision=1: delete (1 -> 2) succeeds, upsert fails transiently ->
        //    entry.expectedRevision advances to 2 so retry succeeds with NO self-inflicted 409 and NO duplicate delete!
        const docExp = await persistence.loadWorldInfo(bookExplicit);
        delete docExp.entries[0];
        await persistence.deleteWorldInfoEntryMutation(bookExplicit, docExp, 0, false, { expectedRevision: 1 });
        docExp.entries[1].content = 'v2-explicit';
        await persistence.saveWorldInfoEntry(bookExplicit, docExp, 1, false, { expectedRevision: 1 });

        await assert.rejects(() => persistence.flushWorldInfoSaves('first_try', [bookExplicit]), /transient sqlite busy/);
        await persistence.flushWorldInfoSaves('retry', [bookExplicit]);

        const expCalls = calls.filter((c) => c.bookName === bookExplicit);
        assert.deepEqual(
            expCalls.map((c) => [c.action, c.expectedRevision]),
            [
                ['delete_entries', 1],
                ['upsert_raw_entries', 2],
                ['upsert_raw_entries', 2],
            ],
        );
        assert.equal(remote.get(bookExplicit).revision, 3);
        assert.equal(persistence.hasWorldInfoConflict(bookExplicit), false);
        assert.equal(remote.get(bookExplicit).data.entries[1].content, 'v2-explicit');

        // 3. Transient upsert failure while a newer pending entry arrives in-flight ->
        //    failed entry merges into newer entry WITHOUT re-adding completed deleteUids!
        const docMerge = await persistence.loadWorldInfo(bookMerge);
        delete docMerge.entries[0];
        await persistence.deleteWorldInfoEntryMutation(bookMerge, docMerge, 0, false, { expectedRevision: 1 });
        docMerge.entries[1].content = 'v2-merged-1';
        await persistence.saveWorldInfoEntry(bookMerge, docMerge, 1, false, { expectedRevision: 1 });

        const gate = { started: Promise.withResolvers(), release: Promise.withResolvers() };
        mergeUpsertGate = gate;
        const firstFlush = persistence.flushWorldInfoSaves('in_flight_merge', [bookMerge]);
        await gate.started.promise;

        // Queue a newer edit while step 2 upsert is paused before failing.
        docMerge.entries[2].content = 'v2-merged-2';
        await persistence.saveWorldInfoEntry(bookMerge, docMerge, 2, false);

        gate.release.resolve();
        await assert.rejects(() => firstFlush, /transient sqlite busy/);

        await persistence.flushWorldInfoSaves('merged_retry', [bookMerge]);
        const mergeCalls = calls.filter((c) => c.bookName === bookMerge);
        assert.deepEqual(
            mergeCalls.map((c) => [c.action, c.expectedRevision]),
            [
                ['delete_entries', 1],
                ['upsert_raw_entries', 2],
                ['upsert_raw_entries', 2],
            ],
        );
        assert.deepEqual(
            mergeCalls[2].entries.map((e) => e.entryKey).sort(),
            ['1', '2'],
        );
        assert.equal(remote.get(bookMerge).revision, 3);
        assert.equal(remote.get(bookMerge).data.entries[0], undefined);
        assert.equal(remote.get(bookMerge).data.entries[1].content, 'v2-merged-1');
        assert.equal(remote.get(bookMerge).data.entries[2].content, 'v2-merged-2');

        // 4. 409 conflict on step 2 upsert after step 1 delete succeeded ->
        //    conflictRecord.expectedRevision MUST report post-delete revision 2 (NOT stale 1)!
        const docConf = await persistence.loadWorldInfo(bookConflict);
        delete docConf.entries[0];
        await persistence.deleteWorldInfoEntryMutation(bookConflict, docConf, 0, false, { expectedRevision: 1 });
        docConf.entries[1].content = 'v2-conflict';
        await persistence.saveWorldInfoEntry(bookConflict, docConf, 1, false, { expectedRevision: 1 });

        await assert.rejects(
            () => persistence.flushWorldInfoSaves('conflict_step2', [bookConflict]),
            (err) => persistence.isWorldInfoConflictError(err),
        );
        assert.equal(persistence.hasWorldInfoConflict(bookConflict), true);
        assert.equal(persistence.getWorldInfoConflict(bookConflict).expectedRevision, 2);
    } finally {
        persistence.discardWorldInfoDocument(bookImplicit);
        persistence.discardWorldInfoDocument(bookExplicit);
        persistence.discardWorldInfoDocument(bookMerge);
        persistence.discardWorldInfoDocument(bookConflict);
    }
});

test('C2-R1-07 (P1-05): originalData object and array shapes stay consistent across edit, delete, mock-host engine, full save, and export', async () => {
    const shapes = [
        {
            name: 'OrigObjectMap',
            makeOriginalEntries: () => ({
                17: { uid: 17, content: 'orig-17', enabled: true },
                18: { uid: 18, content: 'orig-18', enabled: true },
            }),
            assertEdited: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), false);
                assert.equal(doc.originalData.entries['17'].content, 'edited-17');
                assert.equal(doc.originalData.entries['18'].content, 'orig-18');
            },
            assertDeleted: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), false);
                assert.equal(Object.hasOwn(doc.originalData.entries, '17'), false);
                assert.equal(doc.originalData.entries['18'].content, 'orig-18');
            },
        },
        {
            name: 'OrigArrayNumUid',
            makeOriginalEntries: () => ([
                { uid: 17, content: 'orig-17', enabled: true },
                { uid: 18, content: 'orig-18', enabled: true },
            ]),
            assertEdited: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), true);
                assert.equal(doc.originalData.entries.length, 2);
                assert.equal(doc.originalData.entries[0].content, 'edited-17');
            },
            assertDeleted: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), true);
                assert.deepEqual(doc.originalData.entries.map((e) => e.uid), [18]);
            },
        },
        {
            name: 'OrigArrayStrUid',
            makeOriginalEntries: () => ([
                { uid: '17', content: 'orig-17', enabled: true },
                { uid: '18', content: 'orig-18', enabled: true },
            ]),
            assertEdited: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), true);
                assert.equal(doc.originalData.entries[0].uid, '17');
                assert.equal(doc.originalData.entries[0].content, 'edited-17');
            },
            assertDeleted: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), true);
                assert.deepEqual(doc.originalData.entries.map((e) => e.uid), ['18']);
            },
        },
        {
            name: 'OrigArrayNumId',
            makeOriginalEntries: () => ([
                { id: 17, content: 'orig-17', enabled: true },
                { id: 18, content: 'orig-18', enabled: true },
            ]),
            assertEdited: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), true);
                assert.equal(doc.originalData.entries[0].id, 17);
                assert.equal(doc.originalData.entries[0].content, 'edited-17');
            },
            assertDeleted: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), true);
                assert.deepEqual(doc.originalData.entries.map((e) => e.id), [18]);
            },
        },
        {
            name: 'OrigArrayStrId',
            makeOriginalEntries: () => ([
                { id: '17', content: 'orig-17', enabled: true },
                { id: '18', content: 'orig-18', enabled: true },
            ]),
            assertEdited: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), true);
                assert.equal(doc.originalData.entries[0].id, '17');
                assert.equal(doc.originalData.entries[0].content, 'edited-17');
            },
            assertDeleted: (doc) => {
                assert.equal(Array.isArray(doc.originalData.entries), true);
                assert.deepEqual(doc.originalData.entries.map((e) => e.id), ['18']);
            },
        },
    ];

    const store = new Map();
    for (const shape of shapes) {
        store.set(shape.name, {
            entries: {
                17: { uid: 17, key: ['a'], content: 'orig-17', disable: false },
                18: { uid: 18, key: ['b'], content: 'orig-18', disable: false },
            },
            originalData: {
                name: shape.name,
                entries: shape.makeOriginalEntries(),
            },
        });
    }

    const backend = {
        json(path, body) {
            if (path === '/api/settings/get') return { world_names: [...store.keys()] };
            if (path === '/api/worldinfo/get') return store.get(body.name);
            throw new Error(`Unexpected mock backend json path: ${path}`);
        },
        request(path, text) {
            if (path === '/api/worldinfo/edit') {
                const { name, data } = JSON.parse(text);
                store.set(name, structuredClone(data));
                return;
            }
            throw new Error(`Unexpected mock backend request path: ${path}`);
        },
    };
    const worldInfoState = createWorldInfoState(backend);
    const engineHandler = createWorldInfoEngineHandler(backend, worldInfoState);

    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const doc = store.get(dto.name);
            if (!doc) return null;
            return { bytes: encodeJson(doc), revision: worldInfoState.getRevision(dto.name) };
        }),
        ...createByteCommitHandlers('world_info', ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            const current = worldInfoState.assertExpectedRevision(name, metadata?.expectedRevision);
            store.set(name, structuredClone(data));
            return { revision: worldInfoState.bumpRevision(name, current) };
        }),
        world_info_engine_handle: engineHandler,
    });

    try {
        for (const shape of shapes) {
            const doc = await persistence.loadWorldInfo(shape.name);
            const origEntry = persistence.getOriginalWorldEntry(doc, 17);
            assert.ok(origEntry, `${shape.name}: getOriginalWorldEntry(doc, 17) must match`);
            assert.equal(persistence.getOriginalWorldEntry(doc, '17'), origEntry, `${shape.name}: string uid lookup must match`);

            // Edit both entries[17] and originalData.entries[17], then save incrementally.
            doc.entries[17].content = 'edited-17';
            origEntry.content = 'edited-17';
            await persistence.saveWorldInfoEntry(shape.name, doc, 17, true);

            // Re-read fresh snapshot from host and verify edit persisted consistently.
            persistence.discardWorldInfoDocument(shape.name);
            const reloadedAfterEdit = await persistence.loadWorldInfo(shape.name);
            assert.equal(reloadedAfterEdit.entries[17].content, 'edited-17');
            shape.assertEdited(reloadedAfterEdit);

            // Full save roundtrip + JSON export check.
            await persistence.saveWorldInfo(shape.name, reloadedAfterEdit, true);
            const exportedAfterEdit = JSON.parse(JSON.stringify(reloadedAfterEdit));
            shape.assertEdited(exportedAfterEdit);

            // Delete entry 17 in both main entries and originalData.entries, then delete incrementally.
            delete reloadedAfterEdit.entries[17];
            persistence.deleteOriginalWorldEntry(reloadedAfterEdit, 17);
            shape.assertDeleted(reloadedAfterEdit);
            await persistence.deleteWorldInfoEntryMutation(shape.name, reloadedAfterEdit, 17, true);

            // Re-read from host and verify deletion persisted in both entries and originalData.entries.
            persistence.discardWorldInfoDocument(shape.name);
            const reloadedAfterDelete = await persistence.loadWorldInfo(shape.name);
            assert.equal(reloadedAfterDelete.entries[17], undefined);
            assert.equal(reloadedAfterDelete.entries[18].content, 'orig-18');
            shape.assertDeleted(reloadedAfterDelete);
        }

        // Edge case: deleting uid 0 in mock-tauri-host MUST NOT accidentally delete entries with null uid/id!
        store.set('NullIdGuard', {
            entries: {
                0: { uid: 0, content: 'zero' },
                1: { uid: 1, content: 'one' },
            },
            originalData: {
                entries: [
                    { uid: 0, content: 'zero' },
                    { uid: null, id: null, content: 'keep-null' },
                    { uid: 1, content: 'one' },
                ],
            },
        });
        const delRes = engineHandler({
            request: {
                action: 'delete_entries',
                bookName: 'NullIdGuard',
                uids: [0],
                syncOriginalData: true,
            },
        });
        assert.equal(delRes.deleted, 1);
        assert.deepEqual(
            store.get('NullIdGuard').originalData.entries.map((e) => e.content),
            ['keep-null', 'one'],
        );
    } finally {
        for (const shape of shapes) {
            persistence.discardWorldInfoDocument(shape.name);
        }
    }
});

test('P1-04 regression guard: 409 conflict pause, newer in-flight edit preservation, and queued forceOverwriteWorldInfo recovery remain intact', async () => {
    const bookName = 'ForceQueueGuardBook';
    const remote = new Map([
        [bookName, { data: { entries: { 0: { uid: 0, content: 'v1 initial' } } }, revision: 1 }],
    ]);
    const commitCalls = [];
    let activeGate = null;

    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const book = remote.get(dto.name);
            return book ? { bytes: encodeJson(book.data), revision: book.revision } : null;
        }),
        ...createByteCommitHandlers('world_info', async ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            const content = data?.entries?.[0]?.content;
            commitCalls.push({ name, expectedRevision: metadata?.expectedRevision, content });
            if (activeGate && activeGate.match(content, metadata?.expectedRevision)) {
                const gate = activeGate;
                activeGate = null;
                gate.started.resolve();
                await gate.release.promise;
            }
            const current = remote.get(name)?.revision ?? 0;
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== current) {
                throw { Conflict: `Conflict: expected ${metadata.expectedRevision}, current ${current}` };
            }
            const next = current + 1;
            remote.set(name, { data: structuredClone(data), revision: next });
            return { revision: next };
        }),
    });

    try {
        await persistence.loadWorldInfo(bookName);
        remote.set(bookName, { data: { entries: { 0: { uid: 0, content: 'v2 remote' } } }, revision: 2 });

        // 1. In-flight 409 preserves newer edit B from different object ref.
        const firstGate = {
            match: (content) => content === 'stale A',
            started: Promise.withResolvers(),
            release: Promise.withResolvers(),
        };
        activeGate = firstGate;
        const saveA = persistence.saveWorldInfo(bookName, { entries: { 0: { uid: 0, content: 'stale A' } } }, true);
        await firstGate.started.promise;
        await persistence.saveWorldInfo(bookName, { entries: { 0: { uid: 0, content: 'newer B' } } }, false);
        firstGate.release.resolve();
        await assert.rejects(() => saveA, (e) => persistence.isWorldInfoConflictError(e));
        assert.equal(persistence.hasWorldInfoConflict(bookName), true);
        assert.equal(persistence.getWorldInfoConflict(bookName).localData.entries[0].content, 'newer B');

        // 2. Force overwrite B paused in-flight while edit C arrives -> C re-queued onto new revision 3!
        const forceBGate = {
            match: (content, expectedRevision) => content === 'newer B' && expectedRevision === undefined,
            started: Promise.withResolvers(),
            release: Promise.withResolvers(),
        };
        activeGate = forceBGate;
        const forceB = persistence.forceOverwriteWorldInfo(bookName);
        await forceBGate.started.promise;
        await persistence.saveWorldInfo(bookName, { entries: { 0: { uid: 0, content: 'edit C' } } }, false);
        forceBGate.release.resolve();
        const afterForceB = await forceB;
        assert.equal(afterForceB.entries[0].content, 'edit C');
        assert.equal(remote.get(bookName).revision, 3);
        assert.equal(remote.get(bookName).data.entries[0].content, 'newer B');
        assert.equal(persistence.hasWorldInfoConflict(bookName), false);

        await persistence.flushWorldInfoSaves();
        assert.deepEqual(commitCalls.at(-1), { name: bookName, expectedRevision: 3, content: 'edit C' });
        assert.equal(remote.get(bookName).revision, 4);
        assert.equal(remote.get(bookName).data.entries[0].content, 'edit C');

        // 3. Queued second force overwrite + in-flight edit F never regress to older snapshots.
        remote.set(bookName, { data: { entries: { 0: { uid: 0, content: 'v5 remote' } } }, revision: 5 });
        await assert.rejects(
            () => persistence.saveWorldInfo(bookName, { entries: { 0: { uid: 0, content: 'edit D' } } }, true),
            (e) => persistence.isWorldInfoConflictError(e),
        );
        const forceDGate = {
            match: (content, expectedRevision) => content === 'edit D' && expectedRevision === undefined,
            started: Promise.withResolvers(),
            release: Promise.withResolvers(),
        };
        activeGate = forceDGate;
        const forceD = persistence.forceOverwriteWorldInfo(bookName);
        await forceDGate.started.promise;
        await persistence.saveWorldInfo(bookName, { entries: { 0: { uid: 0, content: 'edit E' } } }, false);
        const queuedForceE = persistence.forceOverwriteWorldInfo(bookName);
        await persistence.saveWorldInfo(bookName, { entries: { 0: { uid: 0, content: 'edit F' } } }, false);

        forceDGate.release.resolve();
        await Promise.all([forceD, queuedForceE]);
        await persistence.flushWorldInfoSaves();
        assert.equal(remote.get(bookName).data.entries[0].content, 'edit F');
        assert.equal(persistence.hasWorldInfoConflict(bookName), false);
    } finally {
        persistence.discardWorldInfoDocument(bookName);
    }
});

test('C2-R2-02 (P1-04): same-UID in-place follow-up edit with incompatible expectedRevision never contaminates prior queued snapshot', async () => {
    const bookName = 'SameUidCasIsolationBook';
    const remote = new Map([
        [bookName, {
            data: {
                entries: {
                    0: { uid: 0, key: ['alpha'], content: 'v1' },
                },
                originalData: {
                    entries: [
                        { uid: 0, keys: ['alpha'], content: 'v1' },
                    ],
                },
            },
            revision: 1,
        }],
    ]);
    const engineCalls = [];
    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const state = remote.get(dto.name);
            return state ? { bytes: encodeJson(state.data), revision: state.revision } : null;
        }),
        world_info_engine_handle: ({ request }) => {
            engineCalls.push(structuredClone(request));
            const state = remote.get(request.bookName);
            if (request.action === 'upsert_raw_entries') {
                if (request.expectedRevision !== state.revision) {
                    throw { Conflict: `expected ${request.expectedRevision}, current ${state.revision}` };
                }
                for (const item of request.entries) {
                    state.data.entries[item.entryKey] = structuredClone(item.rawEntry);
                }
                if (request.originalDataEntries) {
                    for (const [k, orig] of Object.entries(request.originalDataEntries)) {
                        const idx = state.data.originalData.entries.findIndex((e) => String(e.uid) === String(k));
                        if (idx >= 0) state.data.originalData.entries[idx] = structuredClone(orig);
                    }
                }
                state.revision += 1;
                return { revision: state.revision };
            }
            throw { Unsupported: `Unexpected action ${request.action}` };
        },
    });

    try {
        const doc = await persistence.loadWorldInfo(bookName);
        // Step 1: User edits UID 0 in-place to v2 and enqueues implicit incremental save (rev 1).
        doc.entries[0].content = 'v2';
        doc.originalData.entries[0].content = 'v2';
        await persistence.saveWorldInfoEntry(bookName, doc, 0, false);

        // Step 2: Before flush, user edits the SAME UID 0 in-place to v3 with incompatible expectedRevision=99.
        doc.entries[0].content = 'v3';
        doc.originalData.entries[0].content = 'v3';
        await persistence.saveWorldInfoEntry(bookName, doc, 0, false, { expectedRevision: 99 });

        // Step 3: Flush executes first save (v2 @ rev 1 -> rev 2), then second save (v3 @ rev 99 -> 409).
        await assert.rejects(
            () => persistence.flushWorldInfoSaves('c2_r2_02', [bookName]),
            (err) => persistence.isWorldInfoConflictError(err),
        );

        assert.equal(engineCalls.length, 2);
        assert.equal(engineCalls[0].expectedRevision, 1);
        assert.equal(engineCalls[0].entries[0].rawEntry.content, 'v2', 'first entry MUST commit v2, never contaminated by v3');
        assert.equal(engineCalls[0].originalDataEntries['0'].content, 'v2', 'originalData snapshot MUST also stay at v2');
        assert.equal(engineCalls[1].expectedRevision, 99);
        assert.equal(engineCalls[1].entries[0].rawEntry.content, 'v3');

        // Server MUST strictly retain v2 (both main entry and originalData), NEVER v3!
        assert.equal(remote.get(bookName).revision, 2);
        assert.equal(remote.get(bookName).data.entries[0].content, 'v2');
        assert.equal(remote.get(bookName).data.originalData.entries[0].content, 'v2');
        assert.equal(persistence.hasWorldInfoConflict(bookName), true);
        assert.equal(persistence.getWorldInfoConflict(bookName).expectedRevision, 99);
        assert.equal(persistence.getWorldInfoConflict(bookName).localData.entries[0].content, 'v3');
    } finally {
        persistence.discardWorldInfoDocument(bookName);
    }
});

test('C2-R2-04 (P2): flushWorldInfoSaves blocks conflicted books consistently for Array, Set, Generator, and Map.keys() iterables', async () => {
    const bookName = 'OneShotIterableConflictBook';
    const remote = new Map([
        [bookName, { data: { entries: { 0: { uid: 0, content: 'v2-remote' } } }, revision: 2 }],
    ]);
    installInvokeMock({
        world_info_engine_handle: ({ request }) => {
            const state = remote.get(request.bookName);
            if (request.expectedRevision !== state.revision) {
                throw { Conflict: `expected ${request.expectedRevision}, current ${state.revision}` };
            }
            return { revision: state.revision + 1 };
        },
    });

    try {
        // Trigger a 409 conflict on bookName so it is conflicted with an empty pending queue.
        const doc = { entries: { 0: { uid: 0, content: 'stale-local' } } };
        await assert.rejects(
            () => persistence.saveWorldInfoEntry(bookName, doc, 0, true, { expectedRevision: 1 }),
            (err) => persistence.isWorldInfoConflictError(err),
        );
        assert.equal(persistence.hasWorldInfoConflict(bookName), true);

        const makeGenerator = function* () {
            yield bookName;
        };
        const targets = [
            ['Array', [bookName]],
            ['Set', new Set([bookName])],
            ['Generator', makeGenerator()],
            ['Map.keys()', new Map([[bookName, true]]).keys()],
        ];

        for (const [label, iterable] of targets) {
            await assert.rejects(
                () => persistence.flushWorldInfoSaves(`c2_r2_04_${label}`, iterable),
                (err) => persistence.isWorldInfoConflictError(err),
                `${label} iterable MUST block on conflicted book instead of exhausting before conflict check`,
            );
        }
    } finally {
        persistence.discardWorldInfoDocument(bookName);
    }
});

test('C2-R2-02 fallback (P1-04): Unsupported incremental fallback uses enqueue-time snapshots and never leaks later incompatible same-UID or cross-UID edits', async () => {
    const bookName = 'SameUidFallbackIsolationBook';
    const remote = new Map([
        [bookName, {
            data: {
                entries: {
                    0: { uid: 0, key: ['alpha'], content: 'v1' },
                    1: { uid: 1, key: ['beta'], content: 'b-v1' },
                },
                originalData: {
                    entries: [
                        { uid: 0, keys: ['alpha'], content: 'v1' },
                        { uid: 1, keys: ['beta'], content: 'b-v1' },
                    ],
                },
            },
            revision: 1,
        }],
    ]);
    const fullCommits = [];
    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const state = remote.get(dto.name);
            return state ? { bytes: encodeJson(state.data), revision: state.revision } : null;
        }),
        ...createByteCommitHandlers('world_info', ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            fullCommits.push({
                name,
                expectedRevision: metadata?.expectedRevision,
                data: structuredClone(data),
            });
            const state = remote.get(name);
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== state.revision) {
                throw { Conflict: `Full fallback conflict: expected ${metadata.expectedRevision}, current ${state.revision}` };
            }
            state.data = structuredClone(data);
            state.revision += 1;
            return { revision: state.revision };
        }),
        world_info_engine_handle: ({ request }) => {
            throw { Unsupported: `Legacy host does not support world_info_engine_handle:${request.action}` };
        },
    });

    try {
        const doc = await persistence.loadWorldInfo(bookName);
        // Step 1: In-place edit UID 0 -> v2 and enqueue implicit incremental save (rev 1).
        doc.entries[0].content = 'v2';
        doc.originalData.entries[0].content = 'v2';
        await persistence.saveWorldInfoEntry(bookName, doc, 0, false);

        // Step 2: Before flush, mutate BOTH the SAME UID 0 -> v3 AND sibling UID 1 -> b-v2
        // on the shared document object, then enqueue with incompatible expectedRevision=99.
        doc.entries[0].content = 'v3';
        doc.originalData.entries[0].content = 'v3';
        doc.entries[1].content = 'b-v2';
        doc.originalData.entries[1].content = 'b-v2';
        await persistence.saveWorldInfoEntry(bookName, doc, 0, false, { expectedRevision: 99 });

        // Step 3: Flush triggers Unsupported -> fallbackToFullCommit for entry 1 (rev 1 -> 2),
        // then entry 2 hits 409 (expectedRevision=99 vs current 2).
        await assert.rejects(
            () => persistence.flushWorldInfoSaves('c2_r2_02_fallback', [bookName]),
            (err) => persistence.isWorldInfoConflictError(err),
        );

        assert.equal(fullCommits.length, 2);
        assert.equal(fullCommits[0].expectedRevision, 1);
        assert.equal(
            fullCommits[0].data.entries[0].content,
            'v2',
            'full fallback for entry 1 MUST commit v2, never contaminated by v3',
        );
        assert.equal(
            fullCommits[0].data.originalData.entries[0].content,
            'v2',
            'full fallback originalData for entry 1 MUST stay v2, never v3',
        );
        assert.equal(
            fullCommits[0].data.entries[1].content,
            'b-v1',
            'full fallback for entry 1 MUST NOT leak sibling UID 1 edit b-v2',
        );
        assert.equal(
            fullCommits[0].data.originalData.entries[1].content,
            'b-v1',
            'full fallback originalData for sibling UID 1 MUST stay b-v1',
        );
        assert.equal(fullCommits[1].expectedRevision, 99);
        assert.equal(fullCommits[1].data.entries[0].content, 'v3');

        // Remote server MUST strictly preserve v2 / b-v1 after entry 2 returns 409!
        assert.equal(remote.get(bookName).revision, 2);
        assert.equal(remote.get(bookName).data.entries[0].content, 'v2');
        assert.equal(remote.get(bookName).data.originalData.entries[0].content, 'v2');
        assert.equal(remote.get(bookName).data.entries[1].content, 'b-v1');
        assert.equal(remote.get(bookName).data.originalData.entries[1].content, 'b-v1');
        assert.equal(persistence.hasWorldInfoConflict(bookName), true);
        assert.equal(persistence.getWorldInfoConflict(bookName).expectedRevision, 99);
    } finally {
        persistence.discardWorldInfoDocument(bookName);
    }
});

test('C2-R2-02 unloaded fallback (P1-04): book without prior loadWorldInfo baseline never leaks same-UID or cross-UID edits on Unsupported fallback', async () => {
    const bookName = 'UnloadedFallbackIsolationBook';
    const remote = new Map([
        [bookName, {
            data: {
                entries: {
                    0: { uid: 0, key: ['alpha'], content: 'v1' },
                    1: { uid: 1, key: ['beta'], content: 'b-v1' },
                },
                originalData: {
                    entries: [
                        { uid: 0, keys: ['alpha'], content: 'v1' },
                        { uid: 1, keys: ['beta'], content: 'b-v1' },
                    ],
                },
            },
            revision: 1,
        }],
    ]);
    const fullCommits = [];
    installInvokeMock({
        ...createByteCommitHandlers('world_info', ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            fullCommits.push({
                name,
                expectedRevision: metadata?.expectedRevision,
                data: structuredClone(data),
            });
            const state = remote.get(name);
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== state.revision) {
                throw { Conflict: `Unloaded fallback conflict: expected ${metadata.expectedRevision}, current ${state.revision}` };
            }
            state.data = structuredClone(data);
            state.revision += 1;
            return { revision: state.revision };
        }),
        world_info_engine_handle: ({ request }) => {
            throw { Unsupported: `Legacy host does not support world_info_engine_handle:${request.action}` };
        },
    });

    try {
        // Deliberately DO NOT call loadWorldInfo(bookName) so `committedDocs` has NO baseline!
        const doc = structuredClone(remote.get(bookName).data);

        // Step 1: In-place edit UID 0 -> v2 and enqueue implicit incremental save (no prior loadWorldInfo).
        doc.entries[0].content = 'v2';
        doc.originalData.entries[0].content = 'v2';
        await persistence.saveWorldInfoEntry(bookName, doc, 0, false);

        // Step 2: Before flush, mutate BOTH UID 0 -> v3 AND sibling UID 1 -> b-v2 on the shared `doc`
        // object, then enqueue with incompatible expectedRevision=99.
        doc.entries[0].content = 'v3';
        doc.originalData.entries[0].content = 'v3';
        doc.entries[1].content = 'b-v2';
        doc.originalData.entries[1].content = 'b-v2';
        await persistence.saveWorldInfoEntry(bookName, doc, 0, false, { expectedRevision: 99 });

        // Step 3: Flush triggers Unsupported -> fallbackToFullCommit for entry 1 (succeeds -> rev 2),
        // then entry 2 hits 409 (expectedRevision=99 vs rev 2).
        await assert.rejects(
            () => persistence.flushWorldInfoSaves('c2_r2_02_unloaded_fallback', [bookName]),
            (err) => persistence.isWorldInfoConflictError(err),
        );

        assert.equal(fullCommits.length, 2);
        assert.equal(fullCommits[0].data.entries[0].content, 'v2', 'entry 1 fallback MUST commit v2');
        assert.equal(fullCommits[0].data.originalData.entries[0].content, 'v2');
        assert.equal(
            fullCommits[0].data.entries[1].content,
            'b-v1',
            'unloaded-book fallback MUST NOT leak cross-UID edit b-v2',
        );
        assert.equal(fullCommits[0].data.originalData.entries[1].content, 'b-v1');
        assert.equal(fullCommits[1].expectedRevision, 99);
        assert.equal(fullCommits[1].data.entries[0].content, 'v3');

        // Remote server MUST strictly preserve v2 / b-v1!
        assert.equal(remote.get(bookName).revision, 2);
        assert.equal(remote.get(bookName).data.entries[0].content, 'v2');
        assert.equal(remote.get(bookName).data.originalData.entries[0].content, 'v2');
        assert.equal(remote.get(bookName).data.entries[1].content, 'b-v1');
        assert.equal(remote.get(bookName).data.originalData.entries[1].content, 'b-v1');
        assert.equal(persistence.hasWorldInfoConflict(bookName), true);
        assert.equal(persistence.getWorldInfoConflict(bookName).expectedRevision, 99);
    } finally {
        persistence.discardWorldInfoDocument(bookName);
    }
});

test('reconcileExternalWorldInfoWrite invalidates cache, clears conflict, and advances or clears tracked revision', async () => {
    const { notifyExternalWorldInfoWrite, getTrackedWorldInfoRevision, recordWorldInfoRevision } =
        await import('../src/scripts/tauri/world-info/revision.js');
    const bookName = 'ExternalReconcileBook';
    const remote = new Map([[bookName, { revision: 2, data: { entries: { 0: { uid: 0, content: 'disk-v2' } } } }]]);
    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const state = remote.get(dto.name);
            return { bytes: encodeJson(state.data), revision: state.revision };
        }),
        ...createByteCommitHandlers('world_info', ({ metadata }) => {
            const state = remote.get(bookName);
            if (metadata.expectedRevision !== undefined && metadata.expectedRevision !== state.revision) {
                throw { Conflict: `expected ${metadata.expectedRevision}, current ${state.revision}` };
            }
            state.revision += 1;
            return { ok: true, revision: state.revision };
        }),
    });
    try {
        await persistence.loadWorldInfo(bookName);
        assert.equal(persistence.worldInfoCache.has(bookName), true);
        assert.equal(getTrackedWorldInfoRevision(bookName), 2);

        // Trigger a 409 conflict on this book.
        remote.get(bookName).revision = 5;
        await assert.rejects(
            () => persistence.saveWorldInfo(bookName, { entries: { 0: { uid: 0, content: 'local' } } }, true),
            (err) => persistence.isWorldInfoConflictError(err),
        );
        assert.equal(persistence.hasWorldInfoConflict(bookName), true);

        // External write via notifyExternalWorldInfoWrite (used by /api/worldinfo/edit) reconciles all state.
        notifyExternalWorldInfoWrite(bookName, 6);
        assert.equal(persistence.worldInfoCache.has(bookName), false);
        assert.equal(persistence.hasWorldInfoConflict(bookName), false);
        assert.equal(getTrackedWorldInfoRevision(bookName), 6);

        // External delete clears tracked revision.
        recordWorldInfoRevision(bookName, 6);
        notifyExternalWorldInfoWrite(bookName);
        assert.equal(getTrackedWorldInfoRevision(bookName), undefined);
    } finally {
        persistence.discardWorldInfoDocument(bookName);
    }
});

test('P1 worldInfoCache clean LRU bounds idle books, protects dirty/conflicted/prefetch entries, and detaches post-commit cache snapshots', async () => {
    const allNames = [];
    const remote = new Map();
    const readCounts = new Map();
    const fullCommits = [];

    const registerBook = (name, extraEntries = {}) => {
        allNames.push(name);
        remote.set(name, {
            revision: 1,
            data: {
                entries: {
                    0: { uid: 0, key: [name], content: `${name}-v1` },
                    ...extraEntries,
                },
            },
        });
    };

    for (let i = 1; i <= 20; i++) {
        registerBook(`LruBook_${String(i).padStart(2, '0')}`);
    }
    registerBook('DirtyProtectedBook');
    registerBook('ConflictedProtectedBook');
    registerBook('LazyBaselineBook', {
        1: { uid: 1, key: ['sibling'], content: 'sibling-v1' },
    });
    for (let i = 1; i <= 20; i++) {
        registerBook(`PrefetchBook_${String(i).padStart(2, '0')}`);
    }

    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            readCounts.set(dto.name, (readCounts.get(dto.name) ?? 0) + 1);
            const state = remote.get(dto.name);
            return state ? { bytes: encodeJson(state.data), revision: state.revision } : null;
        }),
        ...createByteCommitHandlers('world_info', ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            fullCommits.push({ name, expectedRevision: metadata?.expectedRevision, data: structuredClone(data) });
            const state = remote.get(name);
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== state.revision) {
                throw { Conflict: `Conflict on ${name}: expected ${metadata.expectedRevision}, current ${state.revision}` };
            }
            state.data = structuredClone(data);
            state.revision += 1;
            return { revision: state.revision };
        }),
        world_info_engine_handle: ({ request }) => {
            throw { Unsupported: `Legacy host fallback for ${request.action}` };
        },
    });

    try {
        // 1. Clean LRU caps clean entries at 16, refreshes recency on hit, and transparently re-reads evicted books.
        for (let i = 1; i <= 16; i++) {
            await persistence.loadWorldInfo(`LruBook_${String(i).padStart(2, '0')}`);
        }
        assert.equal(persistence.worldInfoCache.size, 16);

        // Touch LruBook_01 so LruBook_02 becomes the oldest clean entry.
        const touched = await persistence.loadWorldInfo('LruBook_01');
        assert.equal(touched.entries[0].content, 'LruBook_01-v1');
        assert.equal(readCounts.get('LruBook_01'), 1);

        // Loading 4 more books evicts LruBook_02..LruBook_05 while keeping LruBook_01 resident.
        for (let i = 17; i <= 20; i++) {
            await persistence.loadWorldInfo(`LruBook_${String(i).padStart(2, '0')}`);
        }
        assert.equal(persistence.worldInfoCache.size, 16);
        assert.equal(persistence.worldInfoCache.has('LruBook_01'), true);
        assert.equal(persistence.worldInfoCache.has('LruBook_02'), false);
        assert.equal(persistence.worldInfoCache.has('LruBook_05'), false);
        assert.equal(persistence.worldInfoCache.has('LruBook_06'), true);
        assert.equal(persistence.worldInfoCache.has('LruBook_20'), true);

        // Re-loading an evicted book transparently re-reads from IPC.
        const reloaded = await persistence.loadWorldInfo('LruBook_02');
        assert.equal(reloaded.entries[0].content, 'LruBook_02-v1');
        assert.equal(readCounts.get('LruBook_02'), 2);
        assert.equal(persistence.worldInfoCache.size, 16);

        // 2. Dirty (pending) and conflicted books are NEVER evicted by clean LRU pressure.
        const dirtyDoc = await persistence.loadWorldInfo('DirtyProtectedBook');
        dirtyDoc.entries[0].content = 'dirty-unsaved';
        await persistence.saveWorldInfo('DirtyProtectedBook', dirtyDoc, false);

        await persistence.loadWorldInfo('ConflictedProtectedBook');
        remote.get('ConflictedProtectedBook').revision = 9;
        await assert.rejects(
            () => persistence.saveWorldInfo(
                'ConflictedProtectedBook',
                { entries: { 0: { uid: 0, content: 'stale-conflict' } } },
                true,
            ),
            (err) => persistence.isWorldInfoConflictError(err),
        );
        assert.equal(persistence.hasWorldInfoConflict('ConflictedProtectedBook'), true);

        for (let i = 1; i <= 20; i++) {
            await persistence.loadWorldInfo(`LruBook_${String(i).padStart(2, '0')}`);
        }
        assert.equal(persistence.worldInfoCache.has('DirtyProtectedBook'), true);
        assert.equal(persistence.worldInfoCache.has('ConflictedProtectedBook'), true);
        assert.equal(persistence.worldInfoCache.get('DirtyProtectedBook').entries[0].content, 'dirty-unsaved');
        assert.equal(persistence.worldInfoCache.size, 18);

        // 3. prefetchWorldInfos with >16 books keeps the entire batch resident while evicting older clean books.
        const prefetchBatch = Array.from({ length: 20 }, (_, idx) => `PrefetchBook_${String(idx + 1).padStart(2, '0')}`);
        await persistence.prefetchWorldInfos(prefetchBatch);
        for (const name of prefetchBatch) {
            assert.equal(persistence.worldInfoCache.has(name), true, `${name} must remain resident during prefetch batch`);
        }
        assert.equal(persistence.worldInfoCache.has('DirtyProtectedBook'), true);
        assert.equal(persistence.worldInfoCache.has('ConflictedProtectedBook'), true);
        assert.equal(persistence.worldInfoCache.has('LruBook_01'), false);

        // 4. Lazy baseline + clean post-commit cache detachment:
        //    - Idle loadWorldInfo + in-place mutation of two entries, saving only entry 0 via fallback,
        //      must reconstruct from the lazily captured pre-mutation baseline (never leaking sibling edits).
        //    - After clean drain, mutating the caller's object in place must NOT corrupt worldInfoCache.
        const doc = await persistence.loadWorldInfo('LazyBaselineBook');
        doc.entries[0].content = 'entry0-v2';
        doc.entries[1].content = 'uncommitted-sibling-edit';
        await persistence.saveWorldInfoEntry('LazyBaselineBook', doc, 0, true);

        const firstFallback = fullCommits.filter((c) => c.name === 'LazyBaselineBook');
        assert.equal(firstFallback.length, 1);
        assert.equal(firstFallback[0].data.entries[0].content, 'entry0-v2');
        assert.equal(firstFallback[0].data.entries[1].content, 'sibling-v1');

        // Mutating the caller's object AFTER clean save drain must NOT mutate the cached committed snapshot.
        doc.entries[0].content = 'caller-mutated-after-save';
        const cachedAfterDrain = await persistence.loadWorldInfo('LazyBaselineBook');
        assert.equal(cachedAfterDrain.entries[0].content, 'entry0-v2');
        assert.equal(cachedAfterDrain.entries[1].content, 'sibling-v1');
    } finally {
        for (const name of allNames) {
            persistence.discardWorldInfoDocument(name);
        }
    }
});

test('worldInfoCache byte-budget LRU evicts older clean oversized books while preserving MRU clean book and protected entries', async () => {
    const chunk15M = 'x'.repeat(15 * 1024 * 1024);
    const chunk26M = 'm'.repeat(26 * 1024 * 1024);

    const encodedBooks = new Map([
        ['MegaSolo', {
            revision: 1,
            bytes: encodeJson({ entries: { 0: { uid: 0, content: chunk26M } } }),
        }],
        ['BigCleanA', {
            revision: 1,
            bytes: encodeJson({ entries: { 0: { uid: 0, content: chunk15M } } }),
        }],
        ['BigCleanB', {
            revision: 1,
            bytes: encodeJson({ entries: { 0: { uid: 0, content: chunk15M } } }),
        }],
        ['BigOrigData', {
            revision: 1,
            bytes: encodeJson({
                entries: { 0: { uid: 0, content: 'tiny' } },
                originalData: { entries: [{ uid: 0, content: chunk15M }] },
            }),
        }],
        ['DirtyBig', {
            revision: 1,
            bytes: encodeJson({ entries: { 0: { uid: 0, content: chunk15M } } }),
        }],
        ['ConflictedBig', {
            revision: 1,
            bytes: encodeJson({ entries: { 0: { uid: 0, content: chunk15M } } }),
        }],
        ['PrefetchBig1', {
            revision: 1,
            bytes: encodeJson({ entries: { 0: { uid: 0, content: chunk15M } } }),
        }],
        ['PrefetchBig2', {
            revision: 1,
            bytes: encodeJson({ entries: { 0: { uid: 0, content: chunk15M } } }),
        }],
    ]);

    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const book = encodedBooks.get(dto.name);
            return book ? { bytes: book.bytes, revision: book.revision } : null;
        }),
        ...createByteCommitHandlers('world_info', ({ metadata, text }) => {
            const { name } = JSON.parse(text);
            const state = encodedBooks.get(name);
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== state.revision) {
                throw { Conflict: `Conflict on ${name}` };
            }
            state.revision += 1;
            return { revision: state.revision };
        }),
    });

    try {
        // 1. A single oversized clean mega-book (> 24 MB) stays resident (minimum 1 clean book).
        await persistence.loadWorldInfo('MegaSolo');
        assert.equal(persistence.worldInfoCache.has('MegaSolo'), true);

        // 2. Loading BigCleanA (15 MB) evicts MegaSolo (26 MB) because cleanCount > 1 and total > 24 MB.
        await persistence.loadWorldInfo('BigCleanA');
        assert.equal(persistence.worldInfoCache.has('MegaSolo'), false);
        assert.equal(persistence.worldInfoCache.has('BigCleanA'), true);

        // 3. Loading BigCleanB (15 MB) evicts BigCleanA while keeping MRU BigCleanB resident.
        await persistence.loadWorldInfo('BigCleanB');
        assert.equal(persistence.worldInfoCache.has('BigCleanA'), false);
        assert.equal(persistence.worldInfoCache.has('BigCleanB'), true);

        // 4. `originalData.entries` size is counted toward byte budget too (evicts BigCleanB).
        await persistence.loadWorldInfo('BigOrigData');
        assert.equal(persistence.worldInfoCache.has('BigCleanB'), false);
        assert.equal(persistence.worldInfoCache.has('BigOrigData'), true);

        // 5. Dirty and conflicted oversized books are NEVER evicted by byte-budget pressure.
        const dirtyDoc = await persistence.loadWorldInfo('DirtyBig');
        await persistence.saveWorldInfo('DirtyBig', dirtyDoc, false);

        const conflictedDoc = await persistence.loadWorldInfo('ConflictedBig');
        encodedBooks.get('ConflictedBig').revision = 9;
        await assert.rejects(
            () => persistence.saveWorldInfo('ConflictedBig', conflictedDoc, true),
            (err) => persistence.isWorldInfoConflictError(err),
        );
        assert.equal(persistence.hasWorldInfoConflict('ConflictedBig'), true);

        await persistence.loadWorldInfo('BigCleanA');
        await persistence.loadWorldInfo('BigCleanB');
        assert.equal(persistence.worldInfoCache.has('DirtyBig'), true);
        assert.equal(persistence.worldInfoCache.has('ConflictedBig'), true);
        assert.equal(persistence.worldInfoCache.has('BigCleanA'), false);
        assert.equal(persistence.worldInfoCache.has('BigCleanB'), true);

        // 6. Prefetch-pinned oversized books stay resident for the whole batch while evicting older clean books.
        await persistence.prefetchWorldInfos(['PrefetchBig1', 'PrefetchBig2']);
        assert.equal(persistence.worldInfoCache.has('PrefetchBig1'), true);
        assert.equal(persistence.worldInfoCache.has('PrefetchBig2'), true);
        assert.equal(persistence.worldInfoCache.has('BigCleanB'), false);
        assert.equal(persistence.worldInfoCache.has('DirtyBig'), true);
        assert.equal(persistence.worldInfoCache.has('ConflictedBig'), true);
    } finally {
        for (const name of encodedBooks.keys()) {
            persistence.discardWorldInfoDocument(name);
        }
    }
});

test('deferred cache sizing avoids scanning sibling entries on edit, invalidates stale sizes on in-place growth, and preserves dirty protection and 409 conflict snapshots', async () => {
    const chunk15M = 'x'.repeat(15 * 1024 * 1024);
    const remote = new Map([
        ['DeferredEditBook', {
            revision: 1,
            data: {
                entries: {
                    0: { uid: 0, key: ['alpha'], comment: 'title-0', content: 'tiny' },
                    1: { uid: 1, key: ['beta'], comment: 'sibling', content: 'untouched' },
                },
                originalData: {
                    entries: [
                        { uid: 0, content: 'tiny' },
                        { uid: 1, content: 'untouched' },
                    ],
                },
            },
        }],
        ['PeerBigClean', {
            revision: 1,
            data: { entries: { 0: { uid: 0, key: ['peer'], content: chunk15M } } },
        }],
        ['PressureBigA', {
            revision: 1,
            data: { entries: { 0: { uid: 0, key: ['pa'], content: chunk15M } } },
        }],
        ['PressureBigB', {
            revision: 1,
            data: { entries: { 0: { uid: 0, key: ['pb'], content: chunk15M } } },
        }],
        ['TinyTrigger', {
            revision: 1,
            data: { entries: { 0: { uid: 0, key: ['trigger'], content: 'small' } } },
        }],
    ]);

    installInvokeMock({
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const state = remote.get(dto.name);
            return state ? { bytes: encodeJson(state.data), revision: state.revision } : null;
        }),
        world_info_engine_handle: ({ request }) => {
            const state = remote.get(request.bookName);
            if (request.expectedRevision !== undefined && request.expectedRevision !== state.revision) {
                throw { Conflict: `Conflict on ${request.bookName}: expected ${request.expectedRevision}, current ${state.revision}` };
            }
            if (request.action === 'upsert_raw_entries') {
                for (const item of request.entries) {
                    state.data.entries[item.entryKey] = structuredClone(item.rawEntry);
                }
                if (request.originalDataEntries && Array.isArray(state.data.originalData?.entries)) {
                    for (const [k, orig] of Object.entries(request.originalDataEntries)) {
                        const idx = state.data.originalData.entries.findIndex((e) => String(e.uid) === String(k));
                        if (idx >= 0) state.data.originalData.entries[idx] = structuredClone(orig);
                    }
                }
                state.revision += 1;
                return { entries: request.entries.map((i) => i.rawEntry), revision: state.revision };
            }
            throw { Unsupported: `Unexpected action ${request.action}` };
        },
    });

    try {
        // 1. Load peer + target so initial clean eviction evaluates DeferredEditBook as tiny,
        //    then verify 10 in-place debounced entry edits never scan untouched sibling entries.
        await persistence.loadWorldInfo('PeerBigClean');
        const doc = await persistence.loadWorldInfo('DeferredEditBook');
        assert.equal(persistence.worldInfoCache.has('PeerBigClean'), true);
        assert.equal(persistence.worldInfoCache.has('DeferredEditBook'), true);

        let siblingContentReads = 0;
        Object.defineProperty(doc.entries[1], 'content', {
            enumerable: true,
            configurable: true,
            get() {
                siblingContentReads += 1;
                return 'untouched';
            },
        });

        for (let i = 1; i <= 10; i++) {
            doc.entries[0].comment = `title-${i}`;
            await persistence.saveWorldInfoEntry('DeferredEditBook', doc, 0, false);
        }
        assert.equal(siblingContentReads, 0, 'debounced entry edits must not scan untouched sibling entries for size estimation');

        // Dirty book with pending mutations must stay protected under byte-budget pressure.
        await persistence.loadWorldInfo('PressureBigA');
        await persistence.loadWorldInfo('PressureBigB');
        assert.equal(persistence.worldInfoCache.has('DeferredEditBook'), true);
        assert.equal(persistence.worldInfoCache.has('PressureBigA'), false);
        assert.equal(persistence.worldInfoCache.has('PressureBigB'), true);

        // 2. Growing DeferredEditBook in place and committing cleanly recomputes its new size
        //    during clean eviction and evicts the older clean PeerBigClean (> 24 MB combined).
        await persistence.loadWorldInfo('PeerBigClean');
        assert.equal(persistence.worldInfoCache.has('PeerBigClean'), true);

        doc.entries[0].content = chunk15M;
        await persistence.saveWorldInfoEntry('DeferredEditBook', doc, 0, true);
        assert.equal(remote.get('DeferredEditBook').revision, 2);
        assert.equal(persistence.worldInfoCache.has('DeferredEditBook'), true);
        assert.equal(persistence.worldInfoCache.has('PeerBigClean'), false);

        // 3. Direct cache object mutated in place (including originalData growth) must not keep
        //    a stale tiny size estimate on subsequent clean eviction.
        persistence.discardWorldInfoDocument('DeferredEditBook');
        const directDoc = {
            entries: { 0: { uid: 0, content: 'tiny' } },
            originalData: { entries: [{ uid: 0, content: 'tiny' }] },
        };
        persistence.worldInfoCache.set('DirectMutatedBook', directDoc);
        await persistence.loadWorldInfo('PeerBigClean');
        assert.equal(persistence.worldInfoCache.has('DirectMutatedBook'), true);
        assert.equal(persistence.worldInfoCache.has('PeerBigClean'), true);

        directDoc.originalData.entries[0].content = chunk15M;
        await persistence.loadWorldInfo('TinyTrigger');
        assert.equal(persistence.worldInfoCache.has('DirectMutatedBook'), false);
        assert.equal(persistence.worldInfoCache.has('PeerBigClean'), true);
        assert.equal(persistence.worldInfoCache.has('TinyTrigger'), true);

        // 4. CAS expectedRevision and 409 conflict localData snapshot remain intact after deferred sizing.
        const editDoc = await persistence.loadWorldInfo('DeferredEditBook');
        remote.get('DeferredEditBook').revision = 5;
        editDoc.entries[0].comment = 'unsaved-local-title';
        await persistence.saveWorldInfoEntry('DeferredEditBook', editDoc, 0, false);

        await assert.rejects(
            () => persistence.flushWorldInfoSaves('deferred_size_conflict', ['DeferredEditBook']),
            (err) => persistence.isWorldInfoConflictError(err),
        );
        assert.equal(persistence.hasWorldInfoConflict('DeferredEditBook'), true);
        const conflict = persistence.getWorldInfoConflict('DeferredEditBook');
        assert.equal(conflict.expectedRevision, 2);
        assert.equal(conflict.localData.entries[0].comment, 'unsaved-local-title');
    } finally {
        for (const name of [...remote.keys(), 'DirectMutatedBook']) {
            persistence.discardWorldInfoDocument(name);
        }
    }
});

test('EventEmitter.listenerCount tracks on, once, makeFirst, makeLast, and removeListener accurately', async () => {
    const { EventEmitter } = await import('../src/lib/eventemitter.js');
    const previousLocalStorage = globalThis.localStorage;
    globalThis.localStorage = { getItem: () => null };
    try {
        const emitter = new EventEmitter();
        assert.equal(emitter.listenerCount('unregistered'), 0);

        const a = () => {};
        const b = () => {};
        let onceFired = 0;

        emitter.on('evt', a);
        assert.equal(emitter.listenerCount('evt'), 1);

        emitter.once('evt', () => {
            onceFired += 1;
        });
        assert.equal(emitter.listenerCount('evt'), 2);

        emitter.makeFirst('evt', b);
        assert.equal(emitter.listenerCount('evt'), 3);

        emitter.makeLast('evt', b);
        assert.equal(emitter.listenerCount('evt'), 3);

        await emitter.emit('evt');
        assert.equal(onceFired, 1);
        assert.equal(emitter.listenerCount('evt'), 2);

        emitter.removeListener('evt', a);
        assert.equal(emitter.listenerCount('evt'), 1);

        emitter.removeListener('evt', b);
        assert.equal(emitter.listenerCount('evt'), 0);
    } finally {
        if (previousLocalStorage === undefined) delete globalThis.localStorage;
        else globalThis.localStorage = previousLocalStorage;
    }
});
