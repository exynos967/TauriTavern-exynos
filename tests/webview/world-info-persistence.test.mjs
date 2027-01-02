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
    const toCharacterDto = character => ({
        ...character,
        extensions: character.data?.extensions,
        json_data: character.json_data ?? null,
    });
    const restoreInvoke = stubWindowInvoke(window, {
        ...createByteCommitHandlers('settings', () => ({ tauritavern_settings_revision: { token: 'saved' } })),
        delete_world_info: ({ dto }) => { worlds.delete(dto.name); },
        delete_character: ({ dto }) => {
            characters = characters.filter(character => character.avatar !== `${dto.name}.png` && character.name !== dto.name);
        },
        get_all_characters: () => (++listReads === 1 ? [] : characters.map(toCharacterDto)),
        group_handle: ({ request }, options, fallback) => {
            if (request?.action === 'get_all') return [];
            return fallback('group_handle', { request }, options);
        },
        get_world_names: () => [...worlds],
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });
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
    const restoreInvoke = stubWindowInvoke(window, {
        ...createWorldInfoOpenHandlers(() => ({ bytes: encodeJson(newDocument), revision: 2 })),
        ...createByteCommitHandlers('world_info', ({ text }) => { saved = JSON.parse(text).data; return { revision: 3 }; }),
        get_world_names: () => ['Book'],
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });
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

test('applying the current sorting gives every entry of a large lorebook its own Order', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = (await load('scripts/world-info.js'));
    const { Popup } = (await load('scripts/popup.js'));
    const $ = window.jQuery;
    const waitForPagination = createPaginationWaiter(window);

    const entries = Object.fromEntries(Array.from({ length: 102 }, (_, uid) =>
        [uid, { ...structuredClone(worldInfo.newWorldInfoEntryTemplate), uid }]));
    let saved;
    const restoreInvoke = stubWindowInvoke(window, {
        ...createByteCommitHandlers('world_info', ({ text }) => { saved = JSON.parse(text).data; return { revision: 1 }; }),
        get_world_names: () => ['Book'],
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });
    await worldInfo.updateWorldInfoList();
    worldInfo.initWorldInfo();
    $('#world_editor_select').val('0');
    worldInfo.worldInfoCache.set('Book', { entries });
    await waitForPagination(() => worldInfo.showWorldEditor('Book'));

    const applied = $('#world_apply_current_sorting').triggerHandler('click');
    await Promise.all([applied, Popup.util.popups.at(-1).completeAffirmative()]);
    expect(Object.values(saved.entries).map(entry => entry.order))
        .toEqual(Array.from({ length: 102 }, (_, index) => 101 - index));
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
    const { commitWorldInfoText } = (await load('tauri/main/services/world-info/world-info-ipc.js'));
    const { installPerfHud } = (await load('tauri/main/perf/perf-hud.js'));
    const frames = [];
    let saved;
    const service = createInvokeService({
        policies: {},
        async invoke(command, args, options) {
            switch (command) {
                case 'begin_chunked_commit':
                    expect(args?.request?.domain).toBe('world_info');
                    return { sessionId: 'world', maxFrameBytes: 11 };
                case 'append_chunked_commit_chunk': {
                    expect(options?.headers?.['commit-domain']).toBe('world_info');
                    frames.push(new Uint8Array(args));
                    return Number(options?.headers?.offset) + args.byteLength;
                }
                case 'finish_chunked_commit':
                    expect(args?.request?.domain).toBe('world_info');
                    saved = decodeFrames(frames);
                    return;
                default: throw new Error(`Unexpected command ${command}`);
            }
        },
    });
    hud = installPerfHud({ context: service });
    hud.enable();
    const body = '{"name":"Book","data":{"entries":{},"text":"你好 👋"}}';
    await commitWorldInfoText(service.invokeTransport, body);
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
    const restoreInvoke = stubWindowInvoke(window, {
        normalize_world_info_name: ({ dto }) => ({ name: dto.name }),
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
        get_world_names: () => [...books.keys()],
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });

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
    const restoreInvoke = stubWindowInvoke(window, {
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
        get_world_names: () => [...remote.keys()],
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });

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

    const restoreInvoke = stubWindowInvoke(window, {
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
        get_world_names: () => [...remote.keys()],
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });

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

test('C2: incremental single-entry coalescing, delete mutation, chained revisions, and 409 conflict + force overwrite recovery', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const persistence = await load('scripts/world-info-persistence.js');

    const remote = new Map([
        ['IncBook', {
            data: {
                entries: {
                    0: { uid: 0, key: ['a'], comment: 'Alpha', content: 'v1-0', disable: false },
                    1: { uid: 1, key: ['b'], comment: 'Beta', content: 'v1-1', disable: false },
                },
                originalData: {
                    name: 'IncBook',
                    entries: [
                        { uid: 0, keys: ['a'], comment: 'Alpha', content: 'v1-0', enabled: true },
                        { uid: 1, keys: ['b'], comment: 'Beta', content: 'v1-1', enabled: true },
                    ],
                },
            },
            revision: 1,
        }],
    ]);
    const fullCommits = [];
    const engineCalls = [];
    let forceGate = null;

    stubWindowInvoke(window, {
        ...createWorldInfoOpenHandlers(({ dto }) => {
            const book = remote.get(dto.name);
            if (!book) return null;
            return { bytes: encodeJson(book.data), revision: book.revision };
        }),
        ...createByteCommitHandlers('world_info', async ({ metadata, text }) => {
            const { name, data } = JSON.parse(text);
            fullCommits.push({ name, expectedRevision: metadata?.expectedRevision, entries: structuredClone(data.entries) });
            if (forceGate && metadata?.expectedRevision === undefined) {
                const gate = forceGate;
                forceGate = null;
                gate.started.resolve();
                await gate.release.promise;
            }
            const current = remote.get(name)?.revision ?? 0;
            if (metadata?.expectedRevision !== undefined && metadata.expectedRevision !== current) {
                throw { Conflict: `Full commit conflict: expected ${metadata.expectedRevision}, current ${current}` };
            }
            const nextRev = current + 1;
            remote.set(name, { data, revision: nextRev });
            return { revision: nextRev };
        }),
        world_info_engine_handle: ({ request }) => {
            engineCalls.push(structuredClone(request));
            const book = remote.get(request.bookName);
            const current = book?.revision ?? 0;
            if (request.expectedRevision !== undefined && request.expectedRevision !== current) {
                throw { Conflict: `Engine conflict: expected ${request.expectedRevision}, current ${current}` };
            }
            if (request.action === 'upsert_raw_entries') {
                const nextRev = current + 1;
                for (const item of request.entries) {
                    book.data.entries[item.entryKey] = structuredClone(item.rawEntry);
                }
                if (request.originalDataEntries && Array.isArray(book.data.originalData?.entries)) {
                    for (const [key, val] of Object.entries(request.originalDataEntries)) {
                        const idx = book.data.originalData.entries.findIndex(e => String(e.uid) === key);
                        if (idx >= 0) book.data.originalData.entries[idx] = structuredClone(val);
                    }
                }
                book.revision = nextRev;
                return { entries: request.entries.map(i => i.rawEntry), revision: nextRev };
            }
            if (request.action === 'delete_entries') {
                const nextRev = current + 1;
                let deleted = 0;
                for (const uid of request.uids) {
                    if (Object.hasOwn(book.data.entries, String(uid))) {
                        delete book.data.entries[String(uid)];
                        deleted++;
                    }
                    if (request.syncOriginalData && Array.isArray(book.data.originalData?.entries)) {
                        const idx = book.data.originalData.entries.findIndex(e => e.uid === uid);
                        if (idx >= 0) book.data.originalData.entries.splice(idx, 1);
                    }
                }
                book.revision = nextRev;
                return { deleted, revision: nextRev };
            }
            throw { Unsupported: `Unexpected action ${request.action}` };
        },
    });

    // 1. Load book (establishes revision 1) and simulate rapid keystrokes on entry 0 -> coalesces into 1 upsert_raw_entries, 0 full commits!
    const doc = await persistence.loadWorldInfo('IncBook');
    doc.entries[0].content = 'typing-1';
    doc.originalData.entries[0].content = 'typing-1';
    await persistence.saveWorldInfoEntry('IncBook', doc, 0, false);
    doc.entries[0].content = 'typing-12';
    doc.originalData.entries[0].content = 'typing-12';
    await persistence.saveWorldInfoEntry('IncBook', doc, 0, false);
    doc.entries[0].content = 'typing-123';
    doc.originalData.entries[0].content = 'typing-123';
    await persistence.saveWorldInfoEntry('IncBook', doc, 0, false);

    await persistence.flushWorldInfoSaves();
    expect(fullCommits.length).toBe(0);
    expect(engineCalls.length).toBe(1);
    expect(engineCalls[0].action).toBe('upsert_raw_entries');
    expect(engineCalls[0].expectedRevision).toBe(1);
    expect(engineCalls[0].entries).toHaveLength(1);
    expect(engineCalls[0].entries[0].entryKey).toBe('0');
    expect(engineCalls[0].entries[0].rawEntry.content).toBe('typing-123');
    expect(engineCalls[0].originalDataEntries['0'].content).toBe('typing-123');
    expect(remote.get('IncBook').revision).toBe(2);

    // 2. Consecutive edit advances revision 2 -> 3 cleanly with 0 full commits.
    doc.entries[1].comment = 'Beta Updated';
    await persistence.saveWorldInfoEntry('IncBook', doc, 1, true);
    expect(fullCommits.length).toBe(0);
    expect(engineCalls.length).toBe(2);
    expect(engineCalls[1].action).toBe('upsert_raw_entries');
    expect(engineCalls[1].expectedRevision).toBe(2);
    expect(remote.get('IncBook').revision).toBe(3);

    // 3. Edit entry 1 then delete entry 1 before flush: coalesced delete removes pending upsert for uid 1!
    doc.entries[1].content = 'doomed';
    await persistence.saveWorldInfoEntry('IncBook', doc, 1, false);
    delete doc.entries[1];
    doc.originalData.entries = doc.originalData.entries.filter(e => e.uid !== 1);
    await persistence.deleteWorldInfoEntryMutation('IncBook', doc, 1, false);

    await persistence.flushWorldInfoSaves();
    expect(fullCommits.length).toBe(0);
    expect(engineCalls.length).toBe(3);
    expect(engineCalls[2]).toEqual({
        action: 'delete_entries',
        bookName: 'IncBook',
        uids: [1],
        expectedRevision: 3,
        syncOriginalData: true,
    });
    expect(remote.get('IncBook').revision).toBe(4);
    expect(remote.get('IncBook').data.entries[1]).toBeUndefined();
    expect(remote.get('IncBook').data.originalData.entries.map(e => e.uid)).toEqual([0]);

    // 4. 409 conflict on incremental single-entry edit pauses auto-save (NEVER falls back or swallows 409!)
    //    and forceOverwriteWorldInfo preserves in-flight single-entry edits!
    remote.get('IncBook').revision = 5; // external concurrent edit
    doc.entries[0].content = 'conflict-draft-1';
    await expect(persistence.saveWorldInfoEntry('IncBook', doc, 0, true)).rejects.toThrow(/409/);
    expect(fullCommits.length).toBe(0);
    expect(persistence.hasWorldInfoConflict('IncBook')).toBe(true);

    // Single-entry edit while parked updates conflict localData without issuing backend IPC.
    const callsAtConflict = engineCalls.length;
    doc.entries[0].content = 'conflict-draft-2';
    await persistence.saveWorldInfoEntry('IncBook', doc, 0, false);
    await persistence.flushWorldInfoSaves('worldinfo_debounced_save');
    expect(engineCalls.length).toBe(callsAtConflict);
    expect(persistence.getWorldInfoConflict('IncBook').localData.entries[0].content).toBe('conflict-draft-2');

    // Start forceOverwriteWorldInfo (paused in flight), then submit another single-entry edit mid-flight!
    const activeForceGate = { started: Promise.withResolvers(), release: Promise.withResolvers() };
    forceGate = activeForceGate;
    const forcePromise = persistence.forceOverwriteWorldInfo('IncBook');
    await activeForceGate.started.promise;

    doc.entries[0].content = 'in-flight-entry-edit';
    await persistence.saveWorldInfoEntry('IncBook', doc, 0, false);

    activeForceGate.release.resolve();
    const afterForce = await forcePromise;
    expect(afterForce.entries[0].content).toBe('in-flight-entry-edit');
    expect(remote.get('IncBook').revision).toBe(6);
    expect(persistence.hasWorldInfoConflict('IncBook')).toBe(false);

    // Flushing persists the in-flight single-entry edit cleanly onto the new revision 6 -> 7!
    await persistence.flushWorldInfoSaves();
    expect(remote.get('IncBook').data.entries[0].content).toBe('in-flight-entry-edit');
    expect(remote.get('IncBook').revision).toBe(7);

    // 5. Mixed delete + upsert in the SAME debounced window chains returned revisions (7 -> 8 -> 9) with 0 full commits!
    const fullBeforeMixed = fullCommits.length;
    const engineBeforeMixed = engineCalls.length;
    doc.entries[2] = { uid: 2, key: ['c'], comment: 'Gamma', content: 'gamma-body', disable: false };
    await persistence.saveWorldInfoEntry('IncBook', doc, 2, false);
    delete doc.entries[0];
    await persistence.deleteWorldInfoEntryMutation('IncBook', doc, 0, false);
    await persistence.flushWorldInfoSaves();
    expect(fullCommits.length).toBe(fullBeforeMixed);
    expect(engineCalls.slice(engineBeforeMixed)).toEqual([
        {
            action: 'delete_entries',
            bookName: 'IncBook',
            uids: [0],
            expectedRevision: 7,
            syncOriginalData: true,
        },
        {
            action: 'upsert_raw_entries',
            bookName: 'IncBook',
            entries: [{ entryKey: '2', rawEntry: { uid: 2, key: ['c'], comment: 'Gamma', content: 'gamma-body', disable: false } }],
            expectedRevision: 8,
        },
    ]);
    expect(remote.get('IncBook').revision).toBe(9);

    // 6. Pending whole-book saveWorldInfo is NOT downgraded by a subsequent saveWorldInfoEntry,
    //    and a subsequent whole-book saveWorldInfo promotes pending incremental edits to full commit!
    doc.entries[2].content = 'via-full';
    await persistence.saveWorldInfo('IncBook', doc, false);
    doc.entries[2].comment = 'Gamma Full+Inc';
    await persistence.saveWorldInfoEntry('IncBook', doc, 2, false);
    await persistence.flushWorldInfoSaves();
    expect(fullCommits.length).toBe(fullBeforeMixed + 1);
    expect(fullCommits.at(-1).expectedRevision).toBe(9);
    expect(remote.get('IncBook').revision).toBe(10);

    doc.entries[2].content = 'promoted-to-full';
    await persistence.saveWorldInfoEntry('IncBook', doc, 2, false);
    await persistence.saveWorldInfo('IncBook', doc, false);
    await persistence.flushWorldInfoSaves();
    expect(fullCommits.length).toBe(fullBeforeMixed + 2);
    expect(fullCommits.at(-1).expectedRevision).toBe(10);
    expect(remote.get('IncBook').revision).toBe(11);
});

test('C2-R1-07: world-info.js originalData helpers maintain object, numeric uid, string uid, and id-only arrays consistently', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = await load('scripts/world-info.js');

    const cases = [
        {
            name: 'DomOrigObj',
            originalEntries: {
                17: { uid: 17, content: 'old-17', enabled: true },
                18: { uid: 18, content: 'old-18', enabled: true },
            },
            verifyEdited(doc) {
                expect(Array.isArray(doc.originalData.entries)).toBe(false);
                expect(doc.originalData.entries['17'].content).toBe('new-17');
                expect(doc.originalData.entries['17'].enabled).toBe(false);
            },
            verifyDeleted(doc) {
                expect(Array.isArray(doc.originalData.entries)).toBe(false);
                expect(Object.hasOwn(doc.originalData.entries, '17')).toBe(false);
                expect(doc.originalData.entries['18'].content).toBe('old-18');
            },
        },
        {
            name: 'DomOrigArrNumUid',
            originalEntries: [
                { uid: 17, content: 'old-17', enabled: true },
                { uid: 18, content: 'old-18', enabled: true },
            ],
            verifyEdited(doc) {
                expect(Array.isArray(doc.originalData.entries)).toBe(true);
                expect(doc.originalData.entries[0].content).toBe('new-17');
                expect(doc.originalData.entries[0].enabled).toBe(false);
            },
            verifyDeleted(doc) {
                expect(doc.originalData.entries.map(e => e.uid)).toEqual([18]);
            },
        },
        {
            name: 'DomOrigArrStrUid',
            originalEntries: [
                { uid: '17', content: 'old-17', enabled: true },
                { uid: '18', content: 'old-18', enabled: true },
            ],
            verifyEdited(doc) {
                expect(Array.isArray(doc.originalData.entries)).toBe(true);
                expect(doc.originalData.entries[0].content).toBe('new-17');
                expect(doc.originalData.entries[0].enabled).toBe(false);
            },
            verifyDeleted(doc) {
                expect(doc.originalData.entries.map(e => e.uid)).toEqual(['18']);
            },
        },
        {
            name: 'DomOrigArrNumId',
            originalEntries: [
                { id: 17, content: 'old-17', enabled: true },
                { id: 18, content: 'old-18', enabled: true },
            ],
            verifyEdited(doc) {
                expect(Array.isArray(doc.originalData.entries)).toBe(true);
                expect(doc.originalData.entries[0].content).toBe('new-17');
                expect(doc.originalData.entries[0].enabled).toBe(false);
            },
            verifyDeleted(doc) {
                expect(doc.originalData.entries.map(e => e.id)).toEqual([18]);
            },
        },
    ];

    const engineCalls = [];
    stubWindowInvoke(window, {
        world_info_engine_handle: ({ request }) => {
            engineCalls.push(structuredClone(request));
            return { entries: request.entries ?? [], deleted: request.uids?.length ?? 0, revision: engineCalls.length + 1 };
        },
    });

    for (const item of cases) {
        const doc = {
            entries: {
                17: { uid: 17, key: ['a'], content: 'old-17', disable: false },
                18: { uid: 18, key: ['b'], content: 'old-18', disable: false },
            },
            originalData: {
                name: item.name,
                entries: structuredClone(item.originalEntries),
            },
        };

        doc.entries[17].content = 'new-17';
        doc.entries[17].disable = true;
        worldInfo.setWIOriginalDataValue(doc, 17, 'content', 'new-17');
        worldInfo.setWIOriginalDataValue(doc, '17', 'enabled', false);
        item.verifyEdited(doc);

        await worldInfo.saveWorldInfoEntry(item.name, doc, 17, true);
        const upsertCall = engineCalls.at(-1);
        expect(upsertCall.action).toBe('upsert_raw_entries');
        expect(upsertCall.originalDataEntries['17'].content).toBe('new-17');
        expect(upsertCall.originalDataEntries['17'].enabled).toBe(false);

        delete doc.entries[17];
        worldInfo.deleteWIOriginalDataValue(doc, 17);
        item.verifyDeleted(doc);

        await worldInfo.deleteWorldInfoEntryMutation(item.name, doc, 17, true);
        const deleteCall = engineCalls.at(-1);
        expect(deleteCall.action).toBe('delete_entries');
        expect(deleteCall.uids).toEqual([17]);
        expect(deleteCall.syncOriginalData).toBe(true);
    }
});

test('updateWorldInfoList reports get_world_names failures to its caller', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = await load('scripts/world-info.js');

    const restoreInvoke = stubWindowInvoke(window, {
        get_world_names: () => {
            throw new Error('Failed to get world names');
        },
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });

    await expect(worldInfo.updateWorldInfoList()).rejects.toThrow(/Failed to get world names/);
});

test('deleteWorldInfo still cleans and persists character, persona, and world settings when get_world_names fails after commit', async () => {
    const { window, load, startHost, initializeChatRendering, waitUntilComplete, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const main = await initializeChatRendering();
    const worldInfo = await load('scripts/world-info.js');
    const { power_user } = await load('scripts/power-user.js');
    const personas = await load('scripts/personas.js');
    const $ = window.jQuery;
    const waitForPagination = createPaginationWaiter(window);

    main.setAnimationDuration(0);

    const worlds = new Set(['KeepBook', 'DoomedBook']);
    let failWorldListRefresh = false;
    const deletedNames = [];
    const savedSettingsPayloads = [];
    const savedCharacterCards = [];
    let settingsSaveSeq = 0;

    const aliceCharacter = {
        name: 'Alice',
        avatar: 'Alice.png',
        chat: 'Alice - chat',
        shallow: false,
        description: 'Alice description',
        personality: '',
        first_mes: 'Hello',
        scenario: '',
        mes_example: '',
        creatorcomment: '',
        create_date: '2026-01-01T00:00:00.000Z',
        json_data: '',
        data: {
            name: 'Alice',
            extensions: { world: 'DoomedBook' },
            tags: [],
            creator_notes: '',
            creator: '',
            alternate_greetings: [],
        },
    };

    const restoreInvoke = stubWindowInvoke(window, {
        ...createByteCommitHandlers('settings', ({ text }) => {
            savedSettingsPayloads.push(JSON.parse(text));
            return { tauritavern_settings_revision: { token: `saved-${++settingsSaveSeq}` } };
        }),
        delete_world_info: ({ dto }) => {
            deletedNames.push(dto.name);
            worlds.delete(dto.name);
            failWorldListRefresh = true;
        },
        get_world_names: () => {
            if (failWorldListRefresh) {
                throw new Error('Failed to get world names after delete');
            }
            return [...worlds];
        },
        update_character_card_data: ({ name, dto }) => {
            const card = JSON.parse(dto.card_json);
            savedCharacterCards.push({ name, card });
            aliceCharacter.data.extensions.world = card?.data?.extensions?.world ?? '';
        },
        get_character: () => ({
            ...aliceCharacter,
            extensions: aliceCharacter.data.extensions,
        }),
        get_all_characters: () => [{
            ...aliceCharacter,
            extensions: aliceCharacter.data.extensions,
        }],
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });

    await main.getSettings();
    const settingsPersistence = await load('scripts/tauri/setting/settings-persistence.js');
    $('#form_create').on('submit', (e) => main.createOrEditCharacter(e.originalEvent));

    await worldInfo.updateWorldInfoList();
    worldInfo.initWorldInfo();
    worldInfo.worldInfoCache.set('DoomedBook', {
        entries: { 0: { ...structuredClone(worldInfo.newWorldInfoEntryTemplate), uid: 0, content: 'doomed' } },
    });
    await waitForPagination(() => worldInfo.showWorldEditor('DoomedBook'));

    worldInfo.selected_world_info.splice(0, worldInfo.selected_world_info.length, 'KeepBook', 'DoomedBook');
    worldInfo.world_info.charLore = [
        { name: 'Alice', extraBooks: ['DoomedBook'] },
        { name: 'Bob', extraBooks: ['KeepBook', 'DoomedBook'] },
    ];

    main.characters.splice(0, main.characters.length, aliceCharacter);
    main.setCharacterId(0);
    main.select_selected_character(0, { switchMenu: false });
    expect($('#character_world').val()).toBe('DoomedBook');
    expect($('#set_character_world').hasClass('world_set')).toBe(true);
    expect($('#world_button').hasClass('world_set')).toBe(true);

    const avatarKey = personas.user_avatar || 'user-default.png';
    power_user.personas[avatarKey] = 'Hero';
    power_user.persona_descriptions[avatarKey] = {
        ...(power_user.persona_descriptions[avatarKey] ?? {}),
        description: 'Hero description',
        lorebook: 'DoomedBook',
    };
    power_user.persona_description_lorebook = 'DoomedBook';
    $('#persona_lore_button').toggleClass('world_set', true);

    settingsPersistence.captureSettingsSaveState({
        power_user: {
            personas: { [avatarKey]: 'Hero' },
            persona_descriptions: {
                [avatarKey]: structuredClone(power_user.persona_descriptions[avatarKey]),
            },
        },
    }, { token: 'loaded' });
    savedSettingsPayloads.length = 0;

    await expect(worldInfo.deleteWorldInfo('DoomedBook')).rejects.toThrow(/Failed to get world names after delete/);
    await waitUntilComplete();

    expect(deletedNames).toEqual(['DoomedBook']);
    expect(worlds.has('DoomedBook')).toBe(false);
    expect(worldInfo.worldInfoCache.has('DoomedBook')).toBe(false);

    // Local world list and editor DOM stay consistent with the committed deletion.
    expect(worldInfo.world_names).toEqual(['KeepBook']);
    expect(Array.from(window.document.querySelectorAll('#world_info option:not([value=""])')).map(el => el.textContent))
        .toEqual(['KeepBook']);
    expect(Array.from(window.document.querySelectorAll('#world_editor_select option:not([value=""])')).map(el => el.textContent))
        .toEqual(['KeepBook']);
    expect($('#world_editor_select').val()).toBe('');

    // Character lorebook link is cleared in DOM and persisted via character save.
    expect($('#character_world').val()).toBe('');
    expect($('#set_character_world').hasClass('world_set')).toBe(false);
    expect($('#world_button').hasClass('world_set')).toBe(false);
    expect(savedCharacterCards.length).toBeGreaterThanOrEqual(1);
    expect(savedCharacterCards.at(-1).card?.data?.extensions?.world).toBe('');

    // Global select, charLore, and Persona lorebook link are cleared and persisted to settings.
    expect(worldInfo.selected_world_info).toEqual(['KeepBook']);
    expect(worldInfo.world_info.charLore).toEqual([{ name: 'Bob', extraBooks: ['KeepBook'] }]);
    expect(power_user.persona_description_lorebook).toBe('');
    expect(power_user.persona_descriptions[avatarKey].lorebook).toBe('');
    expect($('#persona_lore_button').hasClass('world_set')).toBe(false);
    expect(savedSettingsPayloads.length).toBeGreaterThanOrEqual(1);
    const latestSettings = savedSettingsPayloads.at(-1);
    const latestPersonaCommit = savedSettingsPayloads.findLast(
        payload => Object.hasOwn(payload.power_user?.persona_descriptions ?? {}, avatarKey),
    );
    expect(latestSettings.power_user?.persona_description_lorebook).toBe('');
    expect(latestPersonaCommit?.power_user?.persona_descriptions?.[avatarKey]?.lorebook).toBe('');
    expect(latestSettings.world_info_settings?.world_info?.globalSelect).toEqual(['KeepBook']);
    expect(latestSettings.world_info_settings?.world_info?.charLore).toEqual([{ name: 'Bob', extraBooks: ['KeepBook'] }]);
});
