import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend, createPaginationWaiter } from '../helpers/frontend.mjs';
import { createByteCommitHandlers, createWorldInfoOpenHandlers, stubWindowInvoke } from '../helpers/ipc-commit-stub.mjs';

const encodeJson = value => new TextEncoder().encode(JSON.stringify(value));

// Commit frames are UTF-8 bytes; a character may span two frames.
const decodeFrames = frames => {
    const decoder = new TextDecoder();
    return frames.map(frame => decoder.decode(frame, { stream: true })).join('') + decoder.decode();
};

test('deleting characters keeps a shared lorebook until its last user is deleted', async () => {
    const { window, load, startHost, initializeChatRendering, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const main = await initializeChatRendering();
    const worldInfo = (await load('scripts/world-info.js'));
    main.setAnimationDuration(0);
    (await load('scripts/tauri/setting/settings-persistence.js'))
        .captureSettingsSaveState({}, { token: 'loaded' });

    let characters = ['Alice', 'Bob'].map(name => ({
        name, avatar: `${name}.png`, chat: 'chat', shallow: false,
        data: { extensions: { world: 'Shared' }, tags: [], creator_notes: '', creator: '' },
    }));
    const worlds = new Set(['Shared']);
    // An empty refresh must not make the surviving character's book appear unused.
    let listReads = 0;
    const notices = [];
    window.toastr.success = message => notices.push(message);
    stubWindowInvoke(window, {
        ...createByteCommitHandlers('settings', () => ({ tauritavern_settings_revision: { token: 'saved' } })),
        delete_world_info: ({ dto }) => { worlds.delete(dto.name); },
    });
    window.fetch = async (url, options) => {
        const body = options?.body ? JSON.parse(options.body) : undefined;
        switch (url) {
            case '/api/characters/delete':
                characters = characters.filter(character => character.avatar !== body.avatar_url);
                return window.Response.json({ ok: true });
            case '/api/characters/all':
                return window.Response.json(++listReads === 1 ? [] : characters);
            case '/api/groups/all': return window.Response.json([]);
            case '/api/settings/get': return window.Response.json({ world_names: [...worlds] });
            default: throw new Error(`Unexpected request: ${url}`);
        }
    };
    await worldInfo.updateWorldInfoList();
    worldInfo.world_info.charLore = [{ name: 'Bob', extraBooks: ['Shared'] }];
    main.characters.push(...characters);
    main.setCharacterId(0);

    expect(await main.deleteCharacter('Alice.png', { deleteChats: false })).toBe(true);
    expect(worlds.has('Shared')).toBe(true);
    await main.getCharacters();
    main.setCharacterId(0);
    expect(await main.deleteCharacter('Bob.png', { deleteChats: false })).toBe(true);
    expect(worlds.has('Shared')).toBe(false);
    expect(notices).toEqual(['Also deleted lorebook "Shared"']);
});

test('editing after a backend lorebook update preserves the new document', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = (await load('scripts/world-info.js'));
    const $ = window.jQuery;
    const waitForPagination = createPaginationWaiter(window);

    const entry = (uid, content) => ({ ...structuredClone(worldInfo.newWorldInfoEntryTemplate), uid, content });
    const oldDocument = { entries: { 0: entry(0, 'old content') } };
    const newDocument = { entries: { 0: entry(0, 'new content'), 1: entry(1, 'new entry') } };
    let saved;
    stubWindowInvoke(window, {
        ...createWorldInfoOpenHandlers(() => ({ bytes: encodeJson(newDocument), revision: 2 })),
        ...createByteCommitHandlers('world_info', ({ text }) => { saved = JSON.parse(text).data; return { revision: 3 }; }),
    });
    window.fetch = async (url) => {
        if (url === '/api/settings/get') return new window.Response(JSON.stringify({ world_names: ['Book'] }));
        throw new Error(`Unexpected request: ${url}`);
    };
    await worldInfo.updateWorldInfoList();
    worldInfo.initWorldInfo();
    $('#world_editor_select').val('0');
    worldInfo.worldInfoCache.set('Book', oldDocument);
    await waitForPagination(() => worldInfo.showWorldEditor('Book'));

    await worldInfo.saveWorldInfo('Book', oldDocument);
    await waitForPagination(() => worldInfo.refreshWorldInfoAfterExternalWrite('Book'));
    await worldInfo.flushWorldInfoSaves();
    expect(saved).toBeUndefined();
    const order = window.document.querySelector('#world_popup_entries_list input[name="order"]');
    order.value = '101';
    await $(order).triggerHandler('input');
    await worldInfo.flushWorldInfoSaves();
    expect(saved.entries[0].content).toBe('new content');
    expect(saved.entries[1].content).toBe('new entry');
    expect(saved.entries[0].order).toBe(101);
});

test('immediate and debounced world info saves keep their snapshots and later edits', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = (await load('scripts/world-info.js'));
    const { eventSource, event_types } = (await load('scripts/events.js'));
    const started = Promise.withResolvers();
    const release = Promise.withResolvers();
    const saved = [];
    const events = [];
    eventSource.on(event_types.WORLDINFO_UPDATED, async name => {
        events.push(name);
        if (name === 'Book' && events.length === 1) {
            await worldInfo.saveWorldInfo('Derived', { entries: {} }, true);
        }
    });
    stubWindowInvoke(window, createByteCommitHandlers('world_info', async ({ text }) => {
        saved.push(JSON.parse(text));
        if (saved.length === 1) {
            started.resolve();
            await release.promise;
        }
    }));

    const data = { entries: { 0: { content: 'first' } } };
    const immediate = worldInfo.saveWorldInfo('Book', data, true);
    await started.promise;
    expect(events).toEqual([]);
    data.entries[0].content = 'later';
    await worldInfo.saveWorldInfo('Book', data);
    const flushed = worldInfo.flushWorldInfoSaves();
    release.resolve();
    await Promise.all([immediate, flushed]);
    expect(saved.filter(item => item.name === 'Book')
        .map(item => item.data.entries[0].content)).toEqual(['first', 'later']);
    expect(saved.some(item => item.name === 'Derived')).toBeTruthy();
    expect(events.filter(name => name === 'Book').length).toBe(2);
});

test('world info failures stop dependent reads and leave unrelated saves and retries usable', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = (await load('scripts/world-info.js'));
    const saved = new Map();
    let writable = false;
    let readable = false;
    stubWindowInvoke(window, {
        ...createByteCommitHandlers('world_info', ({ text }) => {
            const { name, data } = JSON.parse(text);
            if (name === 'Broken' && !writable) throw { InternalServerError: 'disk error' };
            saved.set(name, data);
        }),
        ...createWorldInfoOpenHandlers(() => {
            if (!readable) throw { InternalServerError: 'invalid JSON' };
            return encodeJson({ entries: { 0: { uid: 0, content: 'recovered read' } } });
        }),
    });

    await worldInfo.saveWorldInfo('Broken', { entries: { 0: { uid: 0, content: 'pending save' } } });
    await worldInfo.saveWorldInfo('Good', { entries: { 0: { uid: 0, content: 'good' } } });
    await expect(worldInfo.flushWorldInfoSaves()).rejects.toThrow(/Broken/);
    expect(saved.get('Good').entries[0].content).toBe('good');
    expect(saved.has('Broken')).toBe(false);

    worldInfo.selected_world_info.push('Good');
    const available = await worldInfo.getSortedEntries();
    expect(available.find(entry => entry.world === 'Good').content).toBe('good');
    worldInfo.selected_world_info.push('Broken');
    await expect(worldInfo.getSortedEntries()).rejects.toThrow(/Broken/);
    writable = true;
    const afterSaveRetry = await worldInfo.getSortedEntries();
    expect(afterSaveRetry.find(entry => entry.world === 'Broken').content).toBe('pending save');
    expect(saved.get('Broken').entries[0].content).toBe('pending save');

    worldInfo.selected_world_info.push('Unreadable');
    await expect(worldInfo.getSortedEntries()).rejects.toThrow(/Unreadable/);
    readable = true;
    const afterReadRetry = await worldInfo.getSortedEntries();
    expect(afterReadRetry.find(entry => entry.world === 'Unreadable').content).toBe('recovered read');
});

test('performance HUD keeps world info byte commits intact', async () => {
    const { window, load, close } = await createFrontend();
    let hud;
    onTestFinished(async () => {
        hud?.disable();
        close();
    });
    const { createInvokeService } = (await load('tauri/main/services/invokes/invoke-service.js'));
    const { createRouteRegistry } = (await load('tauri/main/router.js'));
    const { jsonResponse } = (await load('tauri/main/http-utils.js'));
    const { registerWorldInfoRoutes } = (await load('tauri/main/routes/worldinfo-routes.js'));
    const { installPerfHud } = (await load('tauri/main/perf/perf-hud.js'));
    const frames = [];
    let saved;
    const service = createInvokeService({
        policies: {},
        async invoke(command, args, options) {
            switch (command) {
                case 'begin_world_info_commit': return { sessionId: 'world', maxFrameBytes: 11 };
                case 'append_world_info_commit_chunk': {
                    frames.push(new Uint8Array(args));
                    return Number(options?.headers?.offset) + args.byteLength;
                }
                case 'finish_world_info_commit': saved = decodeFrames(frames); return;
                default: throw new Error(`Unexpected command ${command}`);
            }
        },
    });
    const router = createRouteRegistry();
    registerWorldInfoRoutes(router, service, { jsonResponse });
    hud = installPerfHud({ context: service });
    hud.enable();
    const body = '{"name":"Book","data":{"entries":{},"text":"你好 👋"}}';
    const response = await router.handle({ method: 'POST', path: '/api/worldinfo/edit', body });
    expect(response.status).toBe(200);
    expect(saved).toBe(body);
});

test('prefetchWorldInfos reads distinct uncached books concurrently and preserves cache clone isolation', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const persistence = await load('scripts/world-info-persistence.js');

    const requested = [];
    const started = new Map();
    const releases = new Map();
    for (const name of ['BookA', 'BookB']) {
        started.set(name, Promise.withResolvers());
        releases.set(name, Promise.withResolvers());
    }

    stubWindowInvoke(window, createWorldInfoOpenHandlers(async ({ dto }) => {
        requested.push(dto.name);
        started.get(dto.name)?.resolve();
        await releases.get(dto.name)?.promise;
        if (dto.name === 'BookA') {
            const rawJson = '{"entries":{"0":{"uid":0,"key":["alpha"],"content":"book-a","__proto__":{"marker":"own"}}}}';
            return { bytes: new TextEncoder().encode(rawJson), revision: 1 };
        }
        return { bytes: encodeJson({ entries: { 0: { uid: 0, key: ['beta'], content: 'book-b' } } }), revision: 1 };
    }));

    const prefetchPromise = persistence.prefetchWorldInfos(['BookA', 'BookA', 'BookB', '']);
    await Promise.all([started.get('BookA').promise, started.get('BookB').promise]);
    expect(requested).toEqual(['BookA', 'BookB']);

    releases.get('BookB').resolve();
    releases.get('BookA').resolve();
    await prefetchPromise;

    const firstA = await persistence.loadWorldInfo('BookA');
    expect(firstA.entries[0].content).toBe('book-a');
    expect(Object.getPrototypeOf(firstA.entries[0])).toBe(window.Object.prototype);
    expect(Object.hasOwn(firstA.entries[0], '__proto__')).toBe(true);
    expect(firstA.entries[0]['__proto__'].marker).toBe('own');

    firstA.entries[0].content = 'mutated';
    firstA.entries[0].key.push('polluted');

    const secondA = await persistence.loadWorldInfo('BookA');
    expect(secondA.entries[0].content).toBe('book-a');
    expect(secondA.entries[0].key).toEqual(['alpha']);

    // Null-prototype objects must match structuredClone semantics (plain Object.prototype).
    const nullProtoEntries = window.Object.assign(window.Object.create(null), {
        0: { uid: 0, key: ['gamma'], content: 'null-proto' },
    });
    persistence.worldInfoCache.set('NullProtoBook', { entries: nullProtoEntries });
    const clonedNullProto = await persistence.loadWorldInfo('NullProtoBook');
    expect(Object.getPrototypeOf(clonedNullProto.entries)).toBe(window.Object.prototype);
    expect(clonedNullProto.entries[0].content).toBe('null-proto');
});

test('A-04: createNewWorldInfo passes expectedRevision=0 and rejects concurrent duplicate creation with 409', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = await load('scripts/world-info.js');

    const books = new Map();
    const seenExpected = [];
    stubWindowInvoke(window, {
        ...createByteCommitHandlers('world_info', ({ metadata, text }) => {
            seenExpected.push(metadata?.expectedRevision);
            const { name, data } = JSON.parse(text);
            const current = books.get(name)?.revision ?? 0;
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== current) {
                throw { Conflict: `World book "${name}" already exists at revision ${current}` };
            }
            const nextRevision = current + 1;
            books.set(name, { data, revision: nextRevision });
            return { revision: nextRevision };
        }),
    });
    window.fetch = async (url, init) => {
        if (url === '/api/worldinfo/sanitize-name') {
            const body = JSON.parse(init?.body ?? '{}');
            return window.Response.json({ name: body.name });
        }
        if (url === '/api/settings/get') {
            return window.Response.json({ world_names: [...books.keys()] });
        }
        throw new Error(`Unexpected request: ${url}`);
    };

    await worldInfo.updateWorldInfoList();
    const first = await worldInfo.createNewWorldInfo('RaceBook');
    expect(first).toBe(true);
    expect(seenExpected[0]).toBe(0);
    expect(books.get('RaceBook').revision).toBe(1);

    // Simulate a second window racing with a stale world_names list (does not yet know 'RaceBook' exists).
    const existingIndex = worldInfo.world_names.indexOf('RaceBook');
    if (existingIndex !== -1) worldInfo.world_names.splice(existingIndex, 1);

    await expect(worldInfo.createNewWorldInfo('RaceBook')).rejects.toThrow(/409/);
    expect(seenExpected).toEqual([0, 0]);
    expect(books.get('RaceBook').revision).toBe(1);
    expect(worldInfo.hasWorldInfoConflict('RaceBook')).toBe(false);
});

test('A-05: stale deleteWorldInfo passes tracked revision, rejects 409, and keeps book intact until reloaded', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = await load('scripts/world-info.js');

    const remote = new Map([
        ['GuardedDelete', { data: { entries: { 0: { uid: 0, content: 'v1' } } }, revision: 1 }],
    ]);
    const deleteAttempts = [];
    stubWindowInvoke(window, {
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const book = remote.get(dto.name);
            if (!book) return null;
            return { bytes: encodeJson(book.data), revision: book.revision };
        }),
        delete_world_info: ({ dto }) => {
            deleteAttempts.push(dto);
            const book = remote.get(dto.name);
            if (!book) throw { NotFound: 'missing' };
            if (dto.expectedRevision !== undefined && dto.expectedRevision !== book.revision) {
                throw { Conflict: `Expected ${dto.expectedRevision}, current ${book.revision}` };
            }
            remote.delete(dto.name);
        },
    });
    window.fetch = async (url) => {
        if (url === '/api/settings/get') return window.Response.json({ world_names: [...remote.keys()] });
        throw new Error(`Unexpected request: ${url}`);
    };

    await worldInfo.updateWorldInfoList();
    worldInfo.selected_world_info.push('GuardedDelete');
    const loaded = await worldInfo.loadWorldInfo('GuardedDelete');
    expect(loaded.entries[0].content).toBe('v1');

    // Concurrent external write bumps revision 1 -> 2 before delete executes.
    remote.set('GuardedDelete', { data: { entries: { 0: { uid: 0, content: 'v2 external' } } }, revision: 2 });

    const staleDeleted = await worldInfo.deleteWorldInfo('GuardedDelete');
    expect(staleDeleted).toBe(false);
    expect(deleteAttempts[0]).toEqual({ name: 'GuardedDelete', expectedRevision: 1 });
    expect(remote.has('GuardedDelete')).toBe(true);
    expect(worldInfo.selected_world_info).toContain('GuardedDelete');
    expect(worldInfo.hasWorldInfoConflict('GuardedDelete')).toBe(true);

    // Reload establishes revision 2 baseline; deleting now succeeds cleanly.
    const refreshed = await worldInfo.reloadWorldInfoAfterConflict('GuardedDelete');
    expect(refreshed.entries[0].content).toBe('v2 external');
    expect(worldInfo.hasWorldInfoConflict('GuardedDelete')).toBe(false);

    const deleted = await worldInfo.deleteWorldInfo('GuardedDelete');
    expect(deleted).toBe(true);
    expect(deleteAttempts[1]).toEqual({ name: 'GuardedDelete', expectedRevision: 2 });
    expect(remote.has('GuardedDelete')).toBe(false);
});

test('A-08: 409 conflict pauses auto-save retries without livelock and recovers via reload or explicit force overwrite', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = await load('scripts/world-info.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const $ = window.jQuery;
    const waitForPagination = createPaginationWaiter(window);

    const entry = (uid, content) => ({ ...structuredClone(worldInfo.newWorldInfoEntryTemplate), uid, content });
    const remote = new Map([
        ['ConflictBook', { data: { entries: { 0: entry(0, 'v1 initial') } }, revision: 1 }],
        ['HealthyBook', { data: { entries: { 0: entry(0, 'healthy v1') } }, revision: 1 }],
    ]);
    const commitCalls = [];
    const openCalls = [];

    stubWindowInvoke(window, {
        ...createWorldInfoOpenHandlers(({ dto }) => {
            openCalls.push(dto.name);
            const book = remote.get(dto.name);
            if (!book) return null;
            return { bytes: encodeJson(book.data), revision: book.revision };
        }),
        ...createByteCommitHandlers('world_info', ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            commitCalls.push({ name, expectedRevision: metadata?.expectedRevision, content: data?.entries?.[0]?.content });
            const current = remote.get(name)?.revision ?? 0;
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== current) {
                throw { Conflict: `World book "${name}" revision conflict: expected ${metadata.expectedRevision}, current ${current}` };
            }
            const nextRevision = current + 1;
            remote.set(name, { data, revision: nextRevision });
            return { revision: nextRevision };
        }),
    });
    window.fetch = async (url) => {
        if (url === '/api/settings/get') return window.Response.json({ world_names: [...remote.keys()] });
        throw new Error(`Unexpected request: ${url}`);
    };

    await worldInfo.updateWorldInfoList();
    worldInfo.initWorldInfo();
    $('#world_editor_select').val('0');
    await waitForPagination(() => worldInfo.showWorldEditor('ConflictBook'));
    await worldInfo.loadWorldInfo('HealthyBook');

    // External writer bumps ConflictBook revision 1 -> 2.
    remote.set('ConflictBook', { data: { entries: { 0: entry(0, 'v2 remote') } }, revision: 2 });

    // Local save carrying expectedRevision=1 hits 409 Conflict and enters conflict state.
    await expect(
        worldInfo.saveWorldInfo('ConflictBook', { entries: { 0: entry(0, 'local draft 1') } }, true),
    ).rejects.toThrow(/409/);

    expect(worldInfo.hasWorldInfoConflict('ConflictBook')).toBe(true);
    expect(worldInfo.getWorldInfoConflict('ConflictBook').localData.entries[0].content).toBe('local draft 1');
    const banner = window.document.getElementById('world_info_conflict_banner');
    expect(banner).not.toBeNull();
    expect(banner.querySelector('button[data-action="reload"]')).not.toBeNull();
    expect(banner.querySelector('button[data-action="force"]')).not.toBeNull();

    const callsAfterFirstConflict = commitCalls.filter(c => c.name === 'ConflictBook').length;
    expect(callsAfterFirstConflict).toBe(1);

    // Further debounced edits, passive flushes, and generation-start flushes must NEVER re-submit stale revision to backend.
    await worldInfo.saveWorldInfo('ConflictBook', { entries: { 0: entry(0, 'local draft 2') } }, false);
    await worldInfo.saveWorldInfo('HealthyBook', { entries: { 0: entry(0, 'healthy v2') } }, false);
    await worldInfo.flushWorldInfoSaves('worldinfo_debounced_save');
    // Unrelated HealthyBook still saves cleanly while ConflictBook is paused!
    expect(remote.get('HealthyBook').data.entries[0].content).toBe('healthy v2');
    expect(remote.get('HealthyBook').revision).toBe(2);
    expect(commitCalls.filter(c => c.name === 'ConflictBook').length).toBe(1);

    // Explicit flush / generation boundary rejects with conflict error without issuing another stale IPC commit.
    await expect(worldInfo.flushWorldInfoSaves('worldinfo_read', ['ConflictBook'])).rejects.toThrow(/409/);
    await eventSource.emit(event_types.GENERATION_STARTED);
    expect(commitCalls.filter(c => c.name === 'ConflictBook').length).toBe(1);
    expect(worldInfo.getWorldInfoConflict('ConflictBook').localData.entries[0].content).toBe('local draft 2');

    // Recovery Path 1: Reload latest remote version clears conflict state and establishes revision 2 baseline.
    const reloaded = await worldInfo.reloadWorldInfoAfterConflict('ConflictBook');
    expect(reloaded.entries[0].content).toBe('v2 remote');
    expect(worldInfo.hasWorldInfoConflict('ConflictBook')).toBe(false);
    expect(window.document.getElementById('world_info_conflict_banner')).toBeNull();

    // Normal edit after reload succeeds cleanly with expectedRevision=2 -> revision 3.
    await worldInfo.saveWorldInfo('ConflictBook', { entries: { 0: entry(0, 'v3 after reload') } }, true);
    expect(remote.get('ConflictBook').revision).toBe(3);
    expect(commitCalls.at(-1)).toEqual({ name: 'ConflictBook', expectedRevision: 2, content: 'v3 after reload' });

    // Trigger a second conflict (remote bumps 3 -> 4), then test Recovery Path 2: explicit force overwrite.
    remote.set('ConflictBook', { data: { entries: { 0: entry(0, 'v4 remote') } }, revision: 4 });
    await expect(
        worldInfo.saveWorldInfo('ConflictBook', { entries: { 0: entry(0, 'local force draft') } }, true),
    ).rejects.toThrow(/409/);
    expect(worldInfo.hasWorldInfoConflict('ConflictBook')).toBe(true);

    const openCallsBeforeForce = openCalls.length;
    await worldInfo.forceOverwriteWorldInfoAfterConflict('ConflictBook');
    // Must NEVER silently re-read remote revision to replay stale data; must explicitly force overwrite.
    expect(openCalls.length).toBe(openCallsBeforeForce);
    expect(commitCalls.at(-1)).toEqual({ name: 'ConflictBook', expectedRevision: undefined, content: 'local force draft' });
    expect(remote.get('ConflictBook').revision).toBe(5);
    expect(remote.get('ConflictBook').data.entries[0].content).toBe('local force draft');
    expect(worldInfo.hasWorldInfoConflict('ConflictBook')).toBe(false);

    // Subsequent regular save resumes normal CAS at revision 5 -> 6.
    await worldInfo.saveWorldInfo('ConflictBook', { entries: { 0: entry(0, 'v6 normal cas') } }, true);
    expect(commitCalls.at(-1)).toEqual({ name: 'ConflictBook', expectedRevision: 5, content: 'v6 normal cas' });
    expect(remote.get('ConflictBook').revision).toBe(6);
});

test('R3-07: newer edits submitted via different object references during a 409 wait survive flush and force overwrite', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const persistence = await load('scripts/world-info-persistence.js');

    const remote = new Map([
        ['RaceBook', { data: { entries: { 0: { uid: 0, content: 'v1 initial' } } }, revision: 1 }],
    ]);
    const commitCalls = [];
    const firstCommitStarted = Promise.withResolvers();
    const releaseFirstConflict = Promise.withResolvers();

    stubWindowInvoke(window, {
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const book = remote.get(dto.name);
            if (!book) return null;
            return { bytes: encodeJson(book.data), revision: book.revision };
        }),
        ...createByteCommitHandlers('world_info', async ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            commitCalls.push({
                name,
                expectedRevision: metadata?.expectedRevision,
                content: data?.entries?.[0]?.content,
            });
            if (commitCalls.length === 1) {
                firstCommitStarted.resolve();
                await releaseFirstConflict.promise;
            }
            const current = remote.get(name)?.revision ?? 0;
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== current) {
                throw { Conflict: `World book "${name}" revision conflict: expected ${metadata.expectedRevision}, current ${current}` };
            }
            const nextRevision = current + 1;
            remote.set(name, { data, revision: nextRevision });
            return { revision: nextRevision };
        }),
    });

    // Establish local revision 1 baseline, then simulate an external write advancing remote to 2.
    const initial = await persistence.loadWorldInfo('RaceBook');
    expect(initial.entries[0].content).toBe('v1 initial');
    remote.set('RaceBook', { data: { entries: { 0: { uid: 0, content: 'v2 remote' } } }, revision: 2 });

    // Start save A with object reference A; hold its 409 response in flight.
    const docA = { entries: { 0: { uid: 0, content: 'stale edit A' } } };
    const saveA = persistence.saveWorldInfo('RaceBook', docA, true);
    await firstCommitStarted.promise;

    // While save A is awaiting 409, submit newer edit B through a DIFFERENT object reference.
    const docB = { entries: { 0: { uid: 0, content: 'newer edit B' } } };
    await persistence.saveWorldInfo('RaceBook', docB, false);

    // Release save A's 409 failure.
    releaseFirstConflict.resolve();
    await expect(saveA).rejects.toThrow(/409/);

    // Parked conflict MUST preserve newer edit B (not stale A) while tracking original expectedRevision=1.
    expect(persistence.hasWorldInfoConflict('RaceBook')).toBe(true);
    const conflictAfterA = persistence.getWorldInfoConflict('RaceBook');
    expect(conflictAfterA.expectedRevision).toBe(1);
    expect(conflictAfterA.localData.entries[0].content).toBe('newer edit B');

    // Passive and explicit flushes MUST NOT drop edit B or auto-retry against backend.
    await persistence.flushWorldInfoSaves('worldinfo_debounced_save');
    await expect(persistence.flushWorldInfoSaves('worldinfo_flush', ['RaceBook'])).rejects.toThrow(/409/);
    expect(commitCalls.length).toBe(1);
    expect(persistence.getWorldInfoConflict('RaceBook').localData.entries[0].content).toBe('newer edit B');

    // Force overwrite MUST submit newer edit B (never stale copy A).
    const forcedB = await persistence.forceOverwriteWorldInfo('RaceBook');
    expect(commitCalls.at(-1)).toEqual({
        name: 'RaceBook',
        expectedRevision: undefined,
        content: 'newer edit B',
    });
    expect(remote.get('RaceBook').data.entries[0].content).toBe('newer edit B');
    expect(remote.get('RaceBook').revision).toBe(3);
    expect(forcedB.entries[0].content).toBe('newer edit B');
    expect(persistence.hasWorldInfoConflict('RaceBook')).toBe(false);

    // Verify edits via another object reference while already parked in 409 also win on Force Overwrite.
    remote.set('RaceBook', { data: { entries: { 0: { uid: 0, content: 'v4 remote' } } }, revision: 4 });
    const docC1 = { entries: { 0: { uid: 0, content: 'parked edit C1' } } };
    await expect(persistence.saveWorldInfo('RaceBook', docC1, true)).rejects.toThrow(/409/);
    const commitsAfterSecondConflict = commitCalls.length;

    const docC2 = { entries: { 0: { uid: 0, content: 'latest edit C2' } } };
    await persistence.saveWorldInfo('RaceBook', docC2, false);
    await persistence.flushWorldInfoSaves('worldinfo_debounced_save');
    expect(commitCalls.length).toBe(commitsAfterSecondConflict);
    expect(persistence.getWorldInfoConflict('RaceBook').localData.entries[0].content).toBe('latest edit C2');

    await persistence.forceOverwriteWorldInfo('RaceBook');
    expect(commitCalls.at(-1)).toEqual({
        name: 'RaceBook',
        expectedRevision: undefined,
        content: 'latest edit C2',
    });
    expect(remote.get('RaceBook').data.entries[0].content).toBe('latest edit C2');
    expect(remote.get('RaceBook').revision).toBe(5);
});

test('P1-R3-02: edits made while forceOverwriteWorldInfo is in flight are preserved and flushed on the new revision', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const persistence = await load('scripts/world-info-persistence.js');

    const remote = new Map([
        ['ForceRaceBook', { data: { entries: { 0: { uid: 0, content: 'v1 initial' } } }, revision: 1 }],
    ]);
    const commitCalls = [];
    let activeGate = null;

    stubWindowInvoke(window, {
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const book = remote.get(dto.name);
            if (!book) return null;
            return { bytes: encodeJson(book.data), revision: book.revision };
        }),
        ...createByteCommitHandlers('world_info', async ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            const content = data?.entries?.[0]?.content;
            commitCalls.push({
                name,
                expectedRevision: metadata?.expectedRevision,
                content,
            });
            if (activeGate && activeGate.match(content, metadata?.expectedRevision)) {
                const gate = activeGate;
                activeGate = null;
                gate.started.resolve();
                await gate.release.promise;
            }
            const current = remote.get(name)?.revision ?? 0;
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== current) {
                throw { Conflict: `World book "${name}" revision conflict: expected ${metadata.expectedRevision}, current ${current}` };
            }
            const nextRevision = current + 1;
            remote.set(name, { data, revision: nextRevision });
            return { revision: nextRevision };
        }),
    });

    // Establish revision 1 baseline, then simulate an external write advancing remote to revision 2.
    const initial = await persistence.loadWorldInfo('ForceRaceBook');
    expect(initial.entries[0].content).toBe('v1 initial');
    remote.set('ForceRaceBook', { data: { entries: { 0: { uid: 0, content: 'v2 remote' } } }, revision: 2 });

    // T1: Save A encounters 409 Conflict and parks the conflict.
    const docA = { entries: { 0: { uid: 0, content: 'edit A' } } };
    await expect(persistence.saveWorldInfo('ForceRaceBook', docA, true)).rejects.toThrow(/409/);
    expect(persistence.hasWorldInfoConflict('ForceRaceBook')).toBe(true);
    expect(persistence.getWorldInfoConflict('ForceRaceBook').localVersion).toBe(1);

    // T2: User edits B while parked in conflict state.
    const docB = { entries: { 0: { uid: 0, content: 'edit B' } } };
    await persistence.saveWorldInfo('ForceRaceBook', docB, false);
    expect(persistence.getWorldInfoConflict('ForceRaceBook').localData.entries[0].content).toBe('edit B');
    expect(persistence.getWorldInfoConflict('ForceRaceBook').localVersion).toBe(2);

    // T3: Start forceOverwriteWorldInfo sending B, paused while in flight.
    const forceBGate = {
        match: (content, expectedRevision) => content === 'edit B' && expectedRevision === undefined,
        started: Promise.withResolvers(),
        release: Promise.withResolvers(),
    };
    activeGate = forceBGate;
    const forceBPromise = persistence.forceOverwriteWorldInfo('ForceRaceBook');
    await forceBGate.started.promise;

    // T4: While force overwrite B is in flight, submit newer edit C via a different object reference.
    const docC = { entries: { 0: { uid: 0, content: 'edit C' } } };
    await persistence.saveWorldInfo('ForceRaceBook', docC, false);
    expect(persistence.getWorldInfoConflict('ForceRaceBook').localData.entries[0].content).toBe('edit C');
    expect(persistence.getWorldInfoConflict('ForceRaceBook').localVersion).toBe(3);

    // T5: Release force overwrite B -> succeeds with authoritative revision 3 and re-queues edit C.
    forceBGate.release.resolve();
    const afterForceB = await forceBPromise;
    expect(afterForceB.entries[0].content).toBe('edit C');
    expect(persistence.hasWorldInfoConflict('ForceRaceBook')).toBe(false);
    expect(remote.get('ForceRaceBook').revision).toBe(3);
    expect(remote.get('ForceRaceBook').data.entries[0].content).toBe('edit B');

    // T6: Flush persists edit C using the new authoritative expectedRevision=3, leaving no conflict.
    await persistence.flushWorldInfoSaves();
    expect(commitCalls.at(-1)).toEqual({
        name: 'ForceRaceBook',
        expectedRevision: 3,
        content: 'edit C',
    });
    expect(remote.get('ForceRaceBook').data.entries[0].content).toBe('edit C');
    expect(remote.get('ForceRaceBook').revision).toBe(4);
    expect(persistence.hasWorldInfoConflict('ForceRaceBook')).toBe(false);

    // A subsequent flush is a clean no-op with no stale dirty or conflict entries left behind.
    const commitsAfterC = commitCalls.length;
    await persistence.flushWorldInfoSaves();
    expect(commitCalls.length).toBe(commitsAfterC);

    // Second interleaving: queued second force overwrite + additional in-flight edit never regress to older snapshots.
    remote.set('ForceRaceBook', { data: { entries: { 0: { uid: 0, content: 'v5 remote' } } }, revision: 5 });
    await expect(
        persistence.saveWorldInfo('ForceRaceBook', { entries: { 0: { uid: 0, content: 'edit D' } } }, true),
    ).rejects.toThrow(/409/);

    const forceDGate = {
        match: (content, expectedRevision) => content === 'edit D' && expectedRevision === undefined,
        started: Promise.withResolvers(),
        release: Promise.withResolvers(),
    };
    activeGate = forceDGate;
    const forceDPromise = persistence.forceOverwriteWorldInfo('ForceRaceBook');
    await forceDGate.started.promise;

    await persistence.saveWorldInfo('ForceRaceBook', { entries: { 0: { uid: 0, content: 'edit E' } } }, false);
    const queuedForceE = persistence.forceOverwriteWorldInfo('ForceRaceBook');
    await persistence.saveWorldInfo('ForceRaceBook', { entries: { 0: { uid: 0, content: 'edit F' } } }, false);

    forceDGate.release.resolve();
    await Promise.all([forceDPromise, queuedForceE]);
    await persistence.flushWorldInfoSaves();

    expect(remote.get('ForceRaceBook').data.entries[0].content).toBe('edit F');
    expect(persistence.hasWorldInfoConflict('ForceRaceBook')).toBe(false);
});
