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
