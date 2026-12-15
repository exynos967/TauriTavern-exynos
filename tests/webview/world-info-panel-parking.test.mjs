import { expect, onTestFinished, test } from '@rstest/core';
import { EditorView } from '@codemirror/view';
import { createFrontend, createPaginationWaiter } from '../helpers/frontend.mjs';

test('editing a reattached lorebook does not overwrite changes made while detached', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = (await load('scripts/world-info.js'));
    const $ = window.jQuery;

    const waitForPagination = createPaginationWaiter(window);

    let saved;
    window.fetch = async (url, init) => {
        if (url !== '/api/worldinfo/edit') throw new Error(`Unexpected request: ${url}`);
        saved = JSON.parse(init.body).data;
        return new window.Response('{}');
    };
    const data = {
        entries: { 0: { ...structuredClone(worldInfo.newWorldInfoEntryTemplate), uid: 0, content: 'original', position: 4, role: 2, probability: 120 } },
        originalData: { entries: [{ uid: 0, extensions: { custom: true } }] },
    };
    worldInfo.worldInfoCache.set('Book', data);
    await waitForPagination(() => worldInfo.showWorldEditor('Book'));

    const list = window.document.getElementById('world_popup_entries_list');
    const parent = list.parentNode;
    list.remove();
    const updated = structuredClone(data);
    updated.entries[0].content = 'external update';
    await worldInfo.saveWorldInfo('Book', updated, true);
    await waitForPagination(() => worldInfo.showWorldEditor('Book'));
    parent.appendChild(list);

    const position = list.querySelector('select[name="position"]');
    expect(position.selectedOptions[0].dataset.role).toBe('2');
    expect(list.querySelector('input[name="probability"]').value).toBe('100');
    await $(position).val('0').triggerHandler('input');
    expect(list.querySelector('input[name="depth"]').disabled).toBe(true);
    await $(list).find('select[name="entryStateSelector"]').val('vectorized').triggerHandler('input');
    const order = window.document.querySelector('#world_popup_entries_list input[name="order"]');
    order.value = '101';
    await $(order).triggerHandler('input');
    await worldInfo.flushWorldInfoSaves();
    expect(saved.entries[0].content).toBe('external update');
    expect(saved.entries[0].order).toBe(101);
    expect(saved.originalData.entries[0]).toMatchObject({
        insertion_order: 101, position: 'before_char', constant: false,
        extensions: { custom: true, position: 0, role: null, probability: 100, vectorized: true },
    });
});

test('a programmatically opened book releases its page and restores without a dropdown selection', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');
    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    await ensureDrawerHydrated('WorldInfo');
    const render = createPaginationWaiter(window);
    const drawer = window.document.getElementById('WorldInfo');
    const list = window.document.getElementById('world_popup_entries_list');
    drawer.classList.replace('closedDrawer', 'openDrawer');
    wi.initWorldInfo();
    wi.worldInfoCache.set('Preview', { entries: {
        0: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 0, comment: 'Preview title' },
    } });
    await render(() => wi.showWorldEditor('Preview'));
    expect(list.querySelector('.world_entry')).not.toBeNull();
    const pagination = window.jQuery('#world_info_pagination');
    let extensionEvents = 0;
    pagination.on('click.extension', () => extensionEvents++);
    drawer.classList.replace('openDrawer', 'closedDrawer');
    await new Promise(resolve => window.queueMicrotask(resolve));
    expect(list.childElementCount).toBe(0);
    expect(pagination.data('pagination')?.currentPageData).toBeUndefined();
    pagination.triggerHandler('click');
    expect(extensionEvents).toBe(1);
    await render(() => drawer.classList.replace('closedDrawer', 'openDrawer'));
    expect(list.querySelector('textarea[name="comment"]').value).toBe('Preview title');
});

function waitForContentEditor(window, drawer, getMountedCodeMirrorEditor) {
    return new Promise(resolve => {
        const observer = new window.MutationObserver(() => {
            const editor = getMountedCodeMirrorEditor(drawer.querySelector('textarea[name="content"]'));
            if (editor) {
                observer.disconnect();
                resolve(editor);
            }
        });
        observer.observe(drawer, { childList: true, subtree: true });
    });
}

test('a same-book entry jump keeps unflushed CodeMirror edits on the next save', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');
    const { setInlineDrawerOpen } = await load('scripts/drawers.js');
    const cm = await load('scripts/tauri/codemirror-editor.js');
    cm.initializeCodeMirrorEditor({ codemirror_editor_enabled: true });
    const render = createPaginationWaiter(window);
    let saved;
    window.fetch = async (url, init) => {
        if (url === '/api/settings/get') return new window.Response(JSON.stringify({ world_names: ['Book'] }));
        if (url !== '/api/worldinfo/edit') throw new Error(`Unexpected request: ${url}`);
        saved = JSON.parse(init.body).data;
        return new window.Response('{}');
    };
    await wi.updateWorldInfoList();
    const entry = uid => ({ ...structuredClone(wi.newWorldInfoEntryTemplate), uid, content: 'Lore' });
    wi.worldInfoCache.set('Book', { entries: { 0: entry(0), 1: entry(1) } });
    await render(() => wi.showWorldEditor('Book'));
    const list = window.document.getElementById('world_popup_entries_list');
    const drawer = list.querySelector('[uid="0"] .inline-drawer');
    const mounted = waitForContentEditor(window, drawer, cm.getMountedCodeMirrorEditor);
    setInlineDrawerOpen(drawer, true);
    const { wrapper } = await mounted;
    const view = EditorView.findFromDOM((wrapper.shadowRoot ?? wrapper).querySelector('.cm-editor'));
    view.dispatch({ changes: { from: 4, insert: ' edited' } });
    expect(drawer.querySelector('textarea[name="content"]').value).toBe('Lore');
    await render(() => wi.openWorldInfoEntry('Book', 1, { flash: false }));
    await window.jQuery(list).find('[uid="1"] input[name="order"]').val('101').triggerHandler('input');
    await wi.flushWorldInfoSaves();
    expect(saved.entries[1].order).toBe(101);
    expect(saved.entries[0].content).toBe('Lore edited');
});

test('reversing a close keeps the live lore editor and a completed close releases it', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');
    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    await ensureDrawerHydrated('WorldInfo');
    const { setInlineDrawerOpen, toggleInlineDrawer } = await load('scripts/drawers.js');
    const { initializeCodeMirrorEditor, getMountedCodeMirrorEditor } = await load('scripts/tauri/codemirror-editor.js');
    initializeCodeMirrorEditor({ codemirror_editor_enabled: true });
    const entry = { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 0, content: 'Lore' };
    const row = await wi.getWorldEntry('Book', { entries: { 0: entry } }, entry);
    window.document.getElementById('world_popup_entries_list').append(row[0]);
    const drawer = row[0].querySelector('.inline-drawer');
    const mounted = waitForContentEditor(window, drawer, getMountedCodeMirrorEditor);
    setInlineDrawerOpen(drawer, true);
    const editor = await mounted;
    await Promise.resolve();
    toggleInlineDrawer(drawer, 160);
    toggleInlineDrawer(drawer, 160);
    expect(editor.wrapper.isConnected).toBe(true);
    const closed = new Promise(resolve => drawer.addEventListener('inline-drawer-motion-complete', resolve, { once: true }));
    toggleInlineDrawer(drawer, 0);
    await closed;
    expect(editor.wrapper.isConnected).toBe(false);
    expect(drawer.querySelector('.world_entry_edit')).toBeNull();
    setInlineDrawerOpen(drawer, true);
    expect(drawer.querySelector('textarea[name="content"]').value).toBe('Lore');
    setInlineDrawerOpen(drawer, false);
    expect(drawer.querySelector('.world_entry_edit')).toBeNull();
});

test('closing and reopening the WorldInfo drawer restores the selected page and clamps when entries shrink', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = await load('scripts/world-info.js');
    const $ = window.jQuery;
    const waitForPagination = createPaginationWaiter(window);

    const makeBook = (count) => {
        const entries = {};
        for (let i = 0; i < count; i += 1) {
            entries[i] = {
                ...structuredClone(worldInfo.newWorldInfoEntryTemplate),
                uid: i,
                displayIndex: i,
                comment: `Entry ${i}`,
                content: `Body ${i}`,
            };
        }
        return { entries };
    };

    const bookName = 'PagedBook';
    window.fetch = async (url) => {
        if (url === '/api/settings/get') {
            return new window.Response(JSON.stringify({ world_names: [bookName] }), {
                headers: { 'Content-Type': 'application/json' },
            });
        }
        throw new Error(`Unexpected request: ${url}`);
    };
    await worldInfo.updateWorldInfoList();
    worldInfo.worldInfoCache.set(bookName, makeBook(30));

    const select = $('#world_editor_select');
    select.val('0');

    const drawer = window.document.getElementById('WorldInfo');
    drawer.classList.remove('closedDrawer');
    drawer.classList.add('openDrawer');
    worldInfo.initWorldInfo();

    await waitForPagination(() => worldInfo.showWorldEditor(bookName));
    expect($('#world_info_pagination').pagination('getSelectedPageNum')).toBe(1);

    // Move to page 2 (entries 25..29).
    await waitForPagination(() => {
        $('#world_info_pagination').pagination('go', 2);
    });
    expect($('#world_info_pagination').pagination('getSelectedPageNum')).toBe(2);
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(5);

    const waitForEmptyList = () => new Promise((resolve, reject) => {
        const listEl = window.document.getElementById('world_popup_entries_list');
        if (listEl.childElementCount === 0) {
            resolve();
            return;
        }
        const observer = new window.MutationObserver(() => {
            if (listEl.childElementCount === 0) {
                observer.disconnect();
                resolve();
            }
        });
        observer.observe(listEl, { childList: true });
        window.queueMicrotask(() => {
            if (listEl.childElementCount === 0) {
                observer.disconnect();
                resolve();
            }
        });
        void reject;
    });

    // Close the real WorldInfo drawer -> entries are parked/cleared.
    const emptiedFirst = waitForEmptyList();
    drawer.classList.remove('openDrawer');
    drawer.classList.add('closedDrawer');
    await emptiedFirst;
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    // Reopen the real WorldInfo drawer -> page 2 is restored intact.
    await waitForPagination(() => {
        drawer.classList.remove('closedDrawer');
        drawer.classList.add('openDrawer');
    });
    expect($('#world_info_pagination').pagination('getSelectedPageNum')).toBe(2);
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(5);

    // Close again, type an uncommitted narrow search while on page 2 -> reopen clamps page to 1 and applies the visible search.
    await waitForPagination(() => {
        $('#world_info_pagination').pagination('go', 2);
    });
    expect($('#world_info_pagination').pagination('getSelectedPageNum')).toBe(2);
    $('#world_info_search').val('Entry 29').trigger('input');
    const emptiedSearchClose = waitForEmptyList();
    drawer.classList.remove('openDrawer');
    drawer.classList.add('closedDrawer');
    await emptiedSearchClose;
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    await waitForPagination(() => {
        drawer.classList.remove('closedDrawer');
        drawer.classList.add('openDrawer');
    });
    expect($('#world_info_search').val()).toBe('Entry 29');
    expect($('#world_info_pagination').pagination('getSelectedPageNum')).toBe(1);
    const filteredOnReopen = Array.from(
        window.document.querySelectorAll('#world_popup_entries_list .world_entry textarea[name="comment"]'),
    ).map(el => el.value);
    expect(filteredOnReopen).toEqual(['Entry 29']);

    // Clear the applied search before shrinking, close, shrink to 10 entries (only 1 page), then reopen -> page clamps safely to 1 and all 10 entries render.
    $('#world_info_search').val('').trigger('input');
    const emptiedSecond = waitForEmptyList();
    drawer.classList.remove('openDrawer');
    drawer.classList.add('closedDrawer');
    await emptiedSecond;
    worldInfo.worldInfoCache.set(bookName, makeBook(10));

    await waitForPagination(() => {
        drawer.classList.remove('closedDrawer');
        drawer.classList.add('openDrawer');
    });
    expect($('#world_info_search').val()).toBe('');
    expect($('#world_info_pagination').pagination('getSelectedPageNum')).toBe(1);
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(10);
});

test('closing drawer or switching books mid-render cancels stale commits and preserves pending page on reopen', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = await load('scripts/world-info.js');
    const $ = window.jQuery;

    const makeBook = (prefix, count) => {
        const entries = {};
        for (let i = 0; i < count; i += 1) {
            entries[i] = {
                ...structuredClone(worldInfo.newWorldInfoEntryTemplate),
                uid: i,
                displayIndex: i,
                comment: `${prefix} Entry ${i}`,
                content: `${prefix} Body ${i}`,
            };
        }
        return { entries };
    };

    const bookA = 'BookAlpha';
    const bookB = 'BookBeta';
    const templateEntered = Promise.withResolvers();
    const templateRelease = Promise.withResolvers();
    const origFetch = window.fetch.bind(window);
    const origInvoke = window.__TAURI__.core.invoke.bind(window.__TAURI__.core);
    let delayTemplateOnce = true;

    window.__TAURI__.core.invoke = async (cmd, args, options) => {
        if (delayTemplateOnce && cmd === 'read_frontend_template' && JSON.stringify(args).includes('worldInfoKeywordHeaders')) {
            delayTemplateOnce = false;
            templateEntered.resolve();
            await templateRelease.promise;
        }
        return origInvoke(cmd, args, options);
    };

    window.fetch = async (url, init) => {
        if (url === '/api/settings/get') {
            return new window.Response(JSON.stringify({ world_names: [bookA, bookB] }), {
                headers: { 'Content-Type': 'application/json' },
            });
        }
        if (url === '/api/worldinfo/get') {
            const { name } = JSON.parse(init.body);
            if (name === bookB) {
                return new window.Response(JSON.stringify(makeBook('Beta', 4)), {
                    headers: { 'Content-Type': 'application/json' },
                });
            }
        }
        return origFetch(url, init);
    };

    await worldInfo.updateWorldInfoList();
    worldInfo.worldInfoCache.set(bookA, makeBook('Alpha', 30));
    const drawer = window.document.getElementById('WorldInfo');
    drawer.classList.remove('closedDrawer');
    drawer.classList.add('openDrawer');
    worldInfo.initWorldInfo();

    // 1. Closing #WorldInfo AFTER clearEntryList while pagination callback awaits renderTemplateAsync
    //    (childElementCount === 0 at close time): late template resolution must NOT append into the
    //    closed drawer, and reopening must restore the interrupted book at page 2.
    $('#world_editor_select').val('0');
    const midRenderShow = worldInfo.showWorldEditor(bookA, { pageNumber: 2 });
    await templateEntered.promise;
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    drawer.classList.remove('openDrawer');
    drawer.classList.add('closedDrawer');
    await new Promise(resolve => window.queueMicrotask(resolve));

    templateRelease.resolve();
    await midRenderShow;
    await new Promise(resolve => window.queueMicrotask(resolve));
    await new Promise(resolve => window.requestAnimationFrame(resolve));
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    // Reopen #WorldInfo -> BookAlpha restores directly to page 2!
    const waitForPagination = createPaginationWaiter(window);
    await waitForPagination(() => {
        drawer.classList.remove('closedDrawer');
        drawer.classList.add('openDrawer');
    });
    expect($('#world_info_pagination').pagination('getSelectedPageNum')).toBe(2);
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(5);

    // 2. Switching from BookAlpha (delayed) to BookBeta mid-load: late BookAlpha response must never overwrite BookBeta.
    worldInfo.worldInfoCache.delete(bookA);
    worldInfo.worldInfoCache.delete(bookB);
    const delayedSwitchA = Promise.withResolvers();
    window.fetch = async (url, init) => {
        if (url === '/api/worldinfo/get') {
            const { name } = JSON.parse(init.body);
            if (name === bookA) {
                await delayedSwitchA.promise;
                return new window.Response(JSON.stringify(makeBook('Alpha', 3)), {
                    headers: { 'Content-Type': 'application/json' },
                });
            }
            if (name === bookB) {
                return new window.Response(JSON.stringify(makeBook('Beta', 4)), {
                    headers: { 'Content-Type': 'application/json' },
                });
            }
        }
        return origFetch(url, init);
    };

    const staleSwitchA = worldInfo.showWorldEditor(bookA);
    const staleEntryA = worldInfo.openWorldInfoEntry(bookA, 0);
    await waitForPagination(() => worldInfo.showWorldEditor(bookB));
    delayedSwitchA.resolve();
    await staleSwitchA;
    expect(await staleEntryA).toBe(false);
    await new Promise(resolve => window.queueMicrotask(resolve));

    const renderedTitles = Array.from(
        window.document.querySelectorAll('#world_popup_entries_list .world_entry textarea[name="comment"]'),
    ).map(el => el.value);
    expect(renderedTitles.length).toBe(4);
    expect(renderedTitles.every(title => title.startsWith('Beta '))).toBe(true);

    await waitForPagination(async () => {
        expect(await worldInfo.openWorldInfoEntry(bookA, 1, { flash: false })).toBe(true);
    });
    expect($('#world_editor_select').val()).toBe('0');
    expect($('#world_popup_entries_list [uid="1"] textarea[name="comment"]').val()).toBe('Alpha Entry 1');
});

test('pending debounced search is cancelled on drawer close and slow book switch so stale book never remounts or hijacks edits', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const worldInfo = await load('scripts/world-info.js');
    const $ = window.jQuery;

    const makeBook = (prefix, count) => {
        const entries = {};
        for (let i = 0; i < count; i += 1) {
            entries[i] = {
                ...structuredClone(worldInfo.newWorldInfoEntryTemplate),
                uid: i,
                displayIndex: i,
                comment: `${prefix} Entry ${i}`,
                content: `${prefix} Body ${i}`,
            };
        }
        return { entries };
    };

    const bookA = 'BookAlpha';
    const bookB = 'BookBeta';
    const savedRecords = [];
    let slowBookBLoad = null;
    let bookBMode = 'ok';
    const toastrErrors = [];

    const origFetch = window.fetch.bind(window);
    window.fetch = async (url, init) => {
        if (url === '/api/settings/get') {
            return new window.Response(JSON.stringify({ world_names: [bookA, bookB] }), {
                headers: { 'Content-Type': 'application/json' },
            });
        }
        if (url === '/api/worldinfo/get') {
            const { name } = JSON.parse(init.body);
            if (name === bookA) {
                return new window.Response(JSON.stringify(makeBook('Alpha', 4)), {
                    headers: { 'Content-Type': 'application/json' },
                });
            }
            if (name === bookB) {
                if (slowBookBLoad) {
                    const gate = slowBookBLoad;
                    slowBookBLoad = null;
                    await gate.promise;
                }
                if (bookBMode === 'fail') {
                    return new window.Response(JSON.stringify({ error: 'simulated BookBeta read failure' }), {
                        status: 500,
                        headers: { 'Content-Type': 'application/json' },
                    });
                }
                return new window.Response(JSON.stringify(makeBook('Beta', 3)), {
                    headers: { 'Content-Type': 'application/json' },
                });
            }
        }
        if (url === '/api/worldinfo/edit') {
            const payload = JSON.parse(init.body);
            savedRecords.push({
                name: payload.name,
                comment0: payload.data?.entries?.[0]?.comment,
                disable0: payload.data?.entries?.[0]?.disable,
                entryCount: Object.keys(payload.data?.entries ?? {}).length,
            });
            return new window.Response(JSON.stringify({ ok: true }), {
                headers: { 'Content-Type': 'application/json' },
            });
        }
        return origFetch(url, init);
    };

    const origToastrError = window.toastr.error.bind(window.toastr);
    window.toastr.error = (...args) => {
        toastrErrors.push(args.map(arg => String(arg ?? '')).join(' '));
        return origToastrError(...args);
    };

    // Intercept 300ms debounce timers deterministically without wall-clock sleeps.
    const capturedSearchTimers = [];
    const origSetTimeout = window.setTimeout.bind(window);
    const origClearTimeout = window.clearTimeout.bind(window);
    let fakeTimerId = 900000;
    window.setTimeout = (fn, delay, ...args) => {
        if (delay === 300) {
            const id = ++fakeTimerId;
            capturedSearchTimers.push({ id, fn, args, cleared: false });
            return id;
        }
        return origSetTimeout(fn, delay, ...args);
    };
    window.clearTimeout = (id) => {
        const record = capturedSearchTimers.find(t => t.id === id);
        if (record) {
            record.cleared = true;
            return;
        }
        return origClearTimeout(id);
    };

    await worldInfo.updateWorldInfoList();
    const drawer = window.document.getElementById('WorldInfo');
    drawer.classList.remove('closedDrawer');
    drawer.classList.add('openDrawer');
    worldInfo.initWorldInfo();
    const waitForPagination = createPaginationWaiter(window);

    // Load Book A initially.
    $('#world_editor_select').val('0');
    await waitForPagination(() => worldInfo.showWorldEditor(bookA));
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(4);

    // 1a. Type a new uncommitted search term in Book A (queues 300ms debounced callback), then close drawer before 300ms.
    $('#world_info_search').val('Alpha Entry 1').trigger('input');
    expect(capturedSearchTimers.length).toBe(1);
    const closeNewSearchTimer = capturedSearchTimers[0];
    expect(closeNewSearchTimer.cleared).toBe(false);

    drawer.classList.remove('openDrawer');
    drawer.classList.add('closedDrawer');
    await new Promise(resolve => window.queueMicrotask(resolve));
    expect(closeNewSearchTimer.cleared).toBe(true);
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    // Even if the stale timer callback somehow fired after close, session invalidation must block remounting.
    closeNewSearchTimer.fn(...closeNewSearchTimer.args);
    await new Promise(resolve => window.queueMicrotask(resolve));
    await new Promise(resolve => window.requestAnimationFrame(resolve));
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    // Reopen drawer -> visible input and applied filter stay unified: only matching entry renders.
    await waitForPagination(() => {
        drawer.classList.remove('closedDrawer');
        drawer.classList.add('openDrawer');
    });
    expect($('#world_info_search').val()).toBe('Alpha Entry 1');
    expect(worldInfo.worldInfoFilter.getFilterData('world_info_search')).toBe('Alpha Entry 1');
    const filteredAlphaTitles = Array.from(
        window.document.querySelectorAll('#world_popup_entries_list .world_entry textarea[name="comment"]'),
    ).map(el => el.value);
    expect(filteredAlphaTitles).toEqual(['Alpha Entry 1']);

    // 1b. With filter 'Alpha Entry 1' applied, clear search input to '' and close drawer within <300ms.
    $('#world_info_search').val('').trigger('input');
    expect(capturedSearchTimers.length).toBe(2);
    const closeClearSearchTimer = capturedSearchTimers[1];
    expect(closeClearSearchTimer.cleared).toBe(false);

    drawer.classList.remove('openDrawer');
    drawer.classList.add('closedDrawer');
    await new Promise(resolve => window.queueMicrotask(resolve));
    expect(closeClearSearchTimer.cleared).toBe(true);
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    closeClearSearchTimer.fn(...closeClearSearchTimer.args);
    await new Promise(resolve => window.queueMicrotask(resolve));
    await new Promise(resolve => window.requestAnimationFrame(resolve));
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    // Reopen drawer -> input is '' and applied filter is also '', so all 4 Book A entries are visible again.
    await waitForPagination(() => {
        drawer.classList.remove('closedDrawer');
        drawer.classList.add('openDrawer');
    });
    expect($('#world_info_search').val()).toBe('');
    expect(worldInfo.worldInfoFilter.getFilterData('world_info_search')).toBe('');
    const restoredAlphaTitles = Array.from(
        window.document.querySelectorAll('#world_popup_entries_list .world_entry textarea[name="comment"]'),
    ).map(el => el.value);
    expect(restoredAlphaTitles).toEqual(['Alpha Entry 0', 'Alpha Entry 1', 'Alpha Entry 2', 'Alpha Entry 3']);

    // 2. Edit Book A (dirty, not yet flushed), type a search term, then switch via #world_editor_select
    //    to slow-loading Book B before 300ms.
    const alphaCommentBeforeSwitch = window.document.querySelector('#world_popup_entries_list .world_entry textarea[name="comment"]');
    expect(alphaCommentBeforeSwitch).not.toBeNull();
    alphaCommentBeforeSwitch.value = 'Alpha PreSwitch Edit';
    $(alphaCommentBeforeSwitch).trigger('input');

    worldInfo.worldInfoCache.delete(bookB);
    bookBMode = 'fail';
    const failingBookBGate = Promise.withResolvers();
    slowBookBLoad = failingBookBGate;
    $('#world_info_search').val('Alpha Entry 2').trigger('input');
    expect(capturedSearchTimers.length).toBe(3);
    const switchTimer = capturedSearchTimers[2];
    expect(switchTimer.cleared).toBe(false);

    $('#world_editor_select').val('1').trigger('change');
    expect(switchTimer.cleared).toBe(true);

    // 2a. Pending state: Book A's DOM list and toolbar are torn down synchronously at switch start,
    //     while Book A's pre-switch edit flushes cleanly to Book A.
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(0);
    await worldInfo.flushWorldInfoSaves();
    expect(savedRecords).toEqual([
        { name: bookA, comment0: 'Alpha PreSwitch Edit', disable0: false, entryCount: 4 },
    ]);

    // While Book B is still pending, stale inputs, toolbar clicks, and stale debounce callbacks
    // must NOT write to Book A or remount Book A.
    alphaCommentBeforeSwitch.value = 'Alpha Mutated During Pending';
    $(alphaCommentBeforeSwitch).trigger('input');
    $('#world_popup_new').trigger('click');
    $('#world_backfill_memos').trigger('click');
    switchTimer.fn(...switchTimer.args);
    await new Promise(resolve => window.queueMicrotask(resolve));
    await worldInfo.flushWorldInfoSaves();
    expect(savedRecords.length).toBe(1);
    expect(worldInfo.worldInfoCache.get(bookA).entries[0].comment).toBe('Alpha PreSwitch Edit');
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    // 2b. Failure state: Book B load fails (HTTP 500) -> busy state clears, explicit error is shown,
    //     Book A is never writable, and closing/reopening the drawer does not stay stuck or resurrect Book A.
    failingBookBGate.resolve();
    await new Promise(resolve => window.queueMicrotask(resolve));
    await new Promise(resolve => window.requestAnimationFrame(resolve));
    expect(toastrErrors.some(msg => msg.includes('simulated BookBeta read failure'))).toBe(true);
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);
    $('#world_popup_new').trigger('click');
    await worldInfo.flushWorldInfoSaves();
    expect(savedRecords.length).toBe(1);

    drawer.classList.remove('openDrawer');
    drawer.classList.add('closedDrawer');
    await new Promise(resolve => window.queueMicrotask(resolve));
    drawer.classList.remove('closedDrawer');
    drawer.classList.add('openDrawer');
    await new Promise(resolve => window.queueMicrotask(resolve));
    await new Promise(resolve => window.requestAnimationFrame(resolve));
    expect(window.document.getElementById('world_popup_entries_list').childElementCount).toBe(0);

    // Stale failing load from an older session must NOT clobber or toast over a newer valid session.
    const errorCountBeforeStaleFail = toastrErrors.length;
    const staleFailGate = Promise.withResolvers();
    bookBMode = 'fail';
    slowBookBLoad = staleFailGate;
    const staleFailPromise = worldInfo.showWorldEditor(bookB);
    $('#world_editor_select').val('0');
    await waitForPagination(() => worldInfo.showWorldEditor(bookA));
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(4);
    staleFailGate.resolve();
    await staleFailPromise;
    await new Promise(resolve => window.queueMicrotask(resolve));
    expect(toastrErrors.length).toBe(errorCountBeforeStaleFail);
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(4);

    // 2c. Success state: switching to Book B succeeds -> renders Book B and edits save strictly to Book B.
    worldInfo.worldInfoCache.delete(bookB);
    bookBMode = 'ok';
    const succeedingBookBGate = Promise.withResolvers();
    slowBookBLoad = succeedingBookBGate;
    $('#world_editor_select').val('1').trigger('change');
    expect(window.document.querySelectorAll('#world_popup_entries_list .world_entry').length).toBe(0);

    await waitForPagination(() => {
        succeedingBookBGate.resolve();
    });

    const betaTitles = Array.from(
        window.document.querySelectorAll('#world_popup_entries_list .world_entry textarea[name="comment"]'),
    ).map(el => el.value);
    expect(betaTitles.length).toBe(3);
    expect(betaTitles.every(title => title.startsWith('Beta '))).toBe(true);

    // Editing title and toggling an entry in the rendered editor must save strictly to Book B, never Book A.
    const betaComment = window.document.querySelector('#world_popup_entries_list .world_entry textarea[name="comment"]');
    expect(betaComment).not.toBeNull();
    betaComment.value = 'Beta Edited';
    $(betaComment).trigger('input');
    const killSwitch = window.document.querySelector('#world_popup_entries_list .world_entry .killSwitch');
    expect(killSwitch).not.toBeNull();
    $(killSwitch).trigger('click');
    await worldInfo.flushWorldInfoSaves();
    expect(savedRecords.slice(1)).toEqual([
        { name: bookB, comment0: 'Beta Edited', disable0: true, entryCount: 3 },
    ]);
    expect(worldInfo.worldInfoCache.get(bookB).entries[0].comment).toBe('Beta Edited');
    expect(worldInfo.worldInfoCache.get(bookB).entries[0].disable).toBe(true);
    expect(worldInfo.worldInfoCache.get(bookA).entries[0].comment).toBe('Alpha PreSwitch Edit');
    expect(worldInfo.worldInfoCache.get(bookA).entries[0].disable).toBe(false);
});

test('large lorebook pages mount a bounded virtual window and keep expanded rows pinned across scroll', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');
    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    await ensureDrawerHydrated('WorldInfo');
    const { setInlineDrawerOpen } = await load('scripts/drawers.js');
    const { accountStorage } = await load('scripts/util/AccountStorage.js');
    const render = createPaginationWaiter(window);

    // Select page size 100 so a 100-entry book renders on a single virtualized page.
    accountStorage.setItem('WI_PerPage', '100');
    const drawer = window.document.getElementById('WorldInfo');
    drawer.classList.replace('closedDrawer', 'openDrawer');
    drawer.style.height = '600px';
    drawer.style.overflowY = 'auto';
    wi.initWorldInfo();

    const entries = {};
    for (let i = 0; i < 100; i += 1) {
        entries[i] = {
            ...structuredClone(wi.newWorldInfoEntryTemplate),
            uid: i,
            displayIndex: i,
            order: 100 - i,
            comment: `Virtual Entry ${i}`,
            content: `Body ${i}`,
        };
    }
    wi.worldInfoCache.set('BigBook', { entries });
    await render(() => wi.showWorldEditor('BigBook'));

    const list = window.document.getElementById('world_popup_entries_list');
    const initialMounted = list.querySelectorAll('.world_entry');
    expect(initialMounted.length).toBeGreaterThan(0);
    expect(initialMounted.length).toBeLessThan(35);

    // Expand entry 0, then scroll far down: entry 0 remains pinned and later entries materialize.
    const firstRow = list.querySelector('.world_entry[uid="0"]');
    expect(firstRow).not.toBeNull();
    setInlineDrawerOpen(firstRow.querySelector('.inline-drawer'), true);
    expect(firstRow.querySelector('.world_entry_edit')).not.toBeNull();

    drawer.scrollTop = drawer.scrollHeight;
    drawer.dispatchEvent(new window.Event('scroll'));
    await new Promise(resolve => window.requestAnimationFrame(resolve));

    expect(list.querySelector('.world_entry[uid="0"] .world_entry_edit')).not.toBeNull();
    const afterScrollUids = Array.from(list.querySelectorAll('.world_entry')).map(el => Number(el.getAttribute('uid')));
    expect(afterScrollUids.some(uid => uid > 50)).toBe(true);
    expect(afterScrollUids.length).toBeLessThan(40);
});
