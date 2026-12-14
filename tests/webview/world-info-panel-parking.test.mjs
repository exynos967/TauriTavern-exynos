import { expect, onTestFinished, test } from '@rstest/core';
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
    const data = { entries: { 0: { ...structuredClone(worldInfo.newWorldInfoEntryTemplate), uid: 0, content: 'original' } } };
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

    const order = window.document.querySelector('#world_popup_entries_list input[name="order"]');
    order.value = '101';
    await $(order).triggerHandler('input');
    await worldInfo.flushWorldInfoSaves();
    expect(saved.entries[0].content).toBe('external update');
    expect(saved.entries[0].order).toBe(101);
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

    // Close again, shrink the lorebook to 10 entries (only 1 page), then reopen -> page clamps safely to 1.
    const emptiedSecond = waitForEmptyList();
    drawer.classList.remove('openDrawer');
    drawer.classList.add('closedDrawer');
    await emptiedSecond;
    worldInfo.worldInfoCache.set(bookName, makeBook(10));

    await waitForPagination(() => {
        drawer.classList.remove('closedDrawer');
        drawer.classList.add('openDrawer');
    });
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
    await waitForPagination(() => worldInfo.showWorldEditor(bookB));
    delayedSwitchA.resolve();
    await staleSwitchA;
    await new Promise(resolve => window.queueMicrotask(resolve));

    const renderedTitles = Array.from(
        window.document.querySelectorAll('#world_popup_entries_list .world_entry textarea[name="comment"]'),
    ).map(el => el.value);
    expect(renderedTitles.length).toBe(4);
    expect(renderedTitles.every(title => title.startsWith('Beta '))).toBe(true);
});
