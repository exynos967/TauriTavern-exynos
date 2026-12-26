import { expect, onTestFinished, test } from '@rstest/core';
import { captureBrowserErrors, createFrontend, createPaginationWaiter } from '../helpers/frontend.mjs';
import { stubWindowInvoke } from '../helpers/ipc-commit-stub.mjs';
import { createMockTauriFixture } from '../helpers/mock-tauri-host/fixture.mjs';

test('idle TTS has no queue timer, resumes pending narration on re-enable and stops on reset', async () => {
    const { settings, theme, extensions } = await (await fetch('/__test/frontend-content.json')).json();
    settings.extension_settings.disabledExtensions = settings.extension_settings.disabledExtensions.filter(name => name !== 'tts');
    const fixture = createMockTauriFixture(settings, theme, extensions);
    const { window, startHost, load, close, waitUntilComplete } = await createFrontend({ fixture });
    onTestFinished(close);
    const timers = new Set();
    const start = window.setInterval.bind(window);
    const stop = window.clearInterval.bind(window);
    window.setInterval = (callback, delay, ...args) => {
        const handle = start(callback, delay, ...args);
        if (delay === 1000) timers.add(handle);
        return handle;
    };
    window.clearInterval = handle => {
        timers.delete(handle);
        stop(handle);
    };
    await startHost();
    await load('script.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const ready = new Promise(resolve => eventSource.once(event_types.CHAT_CHANGED, resolve));
    window.jQuery.holdReady(false);
    await ready;
    await waitUntilComplete();
    const tts = window.SillyTavern.getContext().extensionSettings.tts;
    expect(timers.size).toBe(0);
    tts.enabled = true;
    await window.playFullConversation();
    expect(timers.size).toBe(1);
    tts.enabled = false;
    await eventSource.emit(event_types.SETTINGS_UPDATED);
    expect(timers.size).toBe(0);
    tts.enabled = true;
    await eventSource.emit(event_types.SETTINGS_UPDATED);
    expect(timers.size).toBe(1);
    await eventSource.emit(event_types.MESSAGE_SWIPED, 0);
    expect(timers.size).toBe(0);
});

test('drawer warmup shares an in-flight read without mounting early and recovers from failed hints', async () => {
    const { window, load, close } = await createFrontend();
    onTestFinished(close);
    const requests = [];
    let release;
    const gate = new Promise(resolve => { release = resolve; });
    const original = window.fetch.bind(window);
    window.fetch = async (url, options) => {
        if (!String(url).startsWith('/partials/drawers/test-')) return original(url, options);
        requests.push(url);
        await gate;
        if (url.endsWith('retry.html') && requests.filter(item => item === url).length === 1) {
            return new window.Response('', { status: 503 });
        }
        return new window.Response('<div class="warm-content">Ready</div>');
    };
    const { prefetchDrawerPartials, ensureDrawerHydrated, onDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    const mounted = [];
    for (const id of ['test-shared', 'test-retry']) {
        const el = window.document.createElement('div');
        el.id = id;
        el.dataset.ttLazyDrawer = id;
        window.document.body.append(el);
        onDrawerHydrated(id, () => mounted.push(id));
    }
    prefetchDrawerPartials();
    prefetchDrawerPartials();
    expect(requests).toHaveLength(2);
    expect(mounted).toEqual([]);
    const pending = ['test-shared', 'test-retry'].map(id => ensureDrawerHydrated(id));
    release();
    await Promise.all(pending);
    expect(mounted.sort()).toEqual(['test-retry', 'test-shared']);
    expect(requests.filter(url => url.endsWith('shared.html'))).toHaveLength(1);
    expect(requests.filter(url => url.endsWith('retry.html'))).toHaveLength(2);
});

test('real startup initializes globals, ABI v2, real event order, chat switch, and persistence', async () => {
    const { window, fixture, load, startHost, close } = await createFrontend();
    onTestFinished(close);

    // Seed a second chat on the fixture backend so we can verify real chat switching & rendering.
    const secondChat = [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity: 'review-second-integrity' } },
        { name: 'Review', is_user: false, is_system: false, mes: 'Second chat rendered after switch.', send_date: '2026-01-02T12:00:00Z', extra: {} },
    ];
    fixture.backend.handle({
        method: 'POST',
        url: '/api/chats/save',
        headers: {},
        body: JSON.stringify({ file_name: 'second-chat', chat: secondChat, force: true }),
    });

    const readPersistedSettings = () => JSON.parse(JSON.parse(fixture.backend.handle({
        method: 'POST',
        url: '/api/settings/get',
        headers: {},
        body: '{}',
    }).body).settings);

    const { errors, failed } = captureBrowserErrors(window);

    await startHost();
    await load('script.js');

    // Hook REAL application lifecycle events BEFORE releasing jQuery.holdReady(false).
    const { eventSource, event_types } = await load('scripts/events.js');
    const lifecycleOrder = [];
    const seenInitialized = new Promise(resolve => eventSource.once(event_types.APP_INITIALIZED, () => {
        lifecycleOrder.push('APP_INITIALIZED');
        resolve();
    }));
    const seenReady = new Promise(resolve => eventSource.once(event_types.APP_READY, () => {
        lifecycleOrder.push('APP_READY');
        resolve();
    }));
    const seenExtLoaded = new Promise(resolve => eventSource.once(event_types.EXTENSION_SETTINGS_LOADED, () => {
        lifecycleOrder.push('EXTENSION_SETTINGS_LOADED');
        resolve();
    }));
    const seenInitialChat = new Promise(resolve => eventSource.once(event_types.CHAT_CHANGED, chatId => {
        lifecycleOrder.push(`CHAT_CHANGED:${chatId}`);
        resolve(chatId);
    }));

    // Boot through the real startup entry (no manual initLibraryShims() bypass).
    window.jQuery.holdReady(false);
    await Promise.race([
        Promise.all([seenInitialized, seenReady, seenExtLoaded, seenInitialChat]),
        failed,
    ]);

    // 1. Real startup lifecycle ordering (APP_READY must precede initial chat load)
    expect(lifecycleOrder.indexOf('APP_INITIALIZED')).toBeGreaterThanOrEqual(0);
    expect(lifecycleOrder.indexOf('APP_READY')).toBeGreaterThan(lifecycleOrder.indexOf('APP_INITIALIZED'));
    expect(lifecycleOrder.findIndex(entry => entry.startsWith('CHAT_CHANGED:'))).toBeGreaterThan(lifecycleOrder.indexOf('APP_READY'));
    expect(lifecycleOrder.indexOf('EXTENSION_SETTINGS_LOADED')).toBeGreaterThanOrEqual(0);

    // 2. Host ABI v2 + real startup global library shims (without manual initLibraryShims)
    expect(window.__TAURITAVERN__?.abiVersion).toBe(2);
    expect(window.__TAURITAVERN__?.traceHeader).toBe('x-tauritavern-trace-id');
    expect(typeof window.__TAURITAVERN__?.invoke?.safeInvoke).toBe('function');
    expect(typeof window.__TAURITAVERN__?.invoke?.flushAll).toBe('function');
    expect(typeof window.__TAURITAVERN__?.assets?.thumbnailUrl).toBe('function');
    expect(typeof window.__TAURITAVERN__?.assets?.backgroundPath).toBe('function');
    expect(typeof window.__TAURITAVERN__?.api?.chatSurface).toBe('object');

    expect(typeof window.$).toBe('function');
    expect(window.jQuery).toBe(window.$);
    expect(typeof window._?.merge).toBe('function');
    expect(typeof window.toastr?.info).toBe('function');
    expect(typeof window.Handlebars?.compile).toBe('function');

    // On-demand highlight.js compatibility accessor still binds `window.hljs`
    const { getHljs } = await load('lib.js');
    const hljs = await getHljs();
    expect(typeof hljs?.highlight).toBe('function');
    expect(window.hljs).toBe(hljs);

    // 3. SillyTavern.getContext() + real initial chat DOM render
    const ctx = window.SillyTavern?.getContext?.();
    expect(ctx).toBeTruthy();
    expect(typeof ctx.getRequestHeaders).toBe('function');
    expect(typeof ctx.sendSystemMessage).toBe('function');
    expect(Array.isArray(ctx.chat)).toBe(true);
    expect(ctx.chat.length).toBeGreaterThan(0);
    expect(Array.isArray(ctx.characters)).toBe(true);
    expect(window.document.querySelector('#chat .mes_text')?.textContent).toContain('A chat loaded through Web Host.');

    // 4. Real chat switching via public SillyTavern API triggers CHAT_CHANGED and updates DOM
    const { openCharacterChat } = await load('script.js');
    const switchedToSecond = new Promise(resolve => eventSource.once(event_types.CHAT_CHANGED, resolve));
    await openCharacterChat('second-chat');
    await Promise.race([switchedToSecond, failed]);
    expect(window.document.querySelector('#chat .mes_text')?.textContent).toContain('Second chat rendered after switch.');

    const switchedBack = new Promise(resolve => eventSource.once(event_types.CHAT_CHANGED, resolve));
    await openCharacterChat('review-chat');
    await Promise.race([switchedBack, failed]);
    expect(window.document.querySelector('#chat .mes_text')?.textContent).toContain('A chat loaded through Web Host.');

    // 5. Real extension settings persistence round-trip through saveSettingsDebounced
    ctx.extensionSettings.third_party_compat_smoke = { marker: 'persisted-via-real-startup' };
    const savedSettingsEvent = new Promise(resolve => eventSource.once(event_types.SETTINGS_UPDATED, resolve));
    ctx.saveSettingsDebounced();
    await Promise.race([savedSettingsEvent, failed]);
    const persisted = readPersistedSettings();
    expect(persisted.extension_settings?.third_party_compat_smoke).toEqual({
        marker: 'persisted-via-real-startup',
    });
    expect(errors).toEqual([]);
});

test('PersonaManagement hydration preserves #user_avatar_block identity and pre-attached MutationObserver', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    const preNode = window.document.getElementById('user_avatar_block');
    expect(preNode).not.toBeNull();
    expect(preNode.getAttribute('data-tt-lazy-placeholder')).toBe('preserve');
    expect(preNode.hasAttribute('hidden')).toBe(true);
    preNode.classList.add('gridView');

    const preDesc = window.document.getElementById('persona_description');
    expect(preDesc).not.toBeNull();
    expect(preDesc.parentElement?.id).toBe('persona_management_current_persona');
    const injected = window.document.createElement('div');
    injected.id = 'xdc-persona_color_override';
    preDesc.parentElement.insertAdjacentElement('afterbegin', injected);

    const observed = [];
    const observer = new window.MutationObserver((records) => {
        for (const record of records) {
            observed.push(...Array.from(record.addedNodes, node => node.nodeName));
        }
    });
    observer.observe(preNode, { childList: true });
    onTestFinished(() => observer.disconnect());

    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    await ensureDrawerHydrated('PersonaManagement');

    const postNode = window.document.getElementById('user_avatar_block');
    expect(postNode).toBe(preNode);
    expect(postNode.hasAttribute('data-tt-lazy-placeholder')).toBe(false);
    expect(postNode.hasAttribute('hidden')).toBe(false);
    expect(postNode.getAttribute('role')).toBe('list');
    expect(postNode.classList.contains('gridView')).toBe(true);
    expect(window.document.querySelectorAll('#user_avatar_block')).toHaveLength(1);

    const postDesc = window.document.getElementById('persona_description');
    expect(postDesc).toBe(preDesc);
    expect(postDesc.hasAttribute('hidden')).toBe(false);
    expect(postDesc.getAttribute('rows')).toBe('8');
    expect(window.document.querySelectorAll('#persona_description')).toHaveLength(1);
    const postParent = postDesc.parentElement;
    expect(postParent?.id).toBe('persona_management_current_persona');
    expect(postParent?.classList.contains('persona_management_current_persona')).toBe(true);
    expect(postParent?.hasAttribute('hidden')).toBe(false);
    expect(postParent?.firstElementChild).toBe(injected);
    expect(window.document.querySelectorAll('#persona_management_current_persona')).toHaveLength(1);

    const item = window.document.createElement('div');
    postNode.append(item);
    await Promise.resolve();
    expect(observed).toContain('DIV');
});

test('legacy main_api "textgenerationwebui" silently falls back to openai on startup without warning or DOM crash', async () => {
    const { window, fixture, load, startHost, close } = await createFrontend();
    onTestFinished(close);

    const savedPayload = JSON.parse(fixture.backend.handle({
        method: 'POST',
        url: '/api/settings/get',
        headers: {},
        body: '{}',
    }).body);
    const legacySettings = JSON.parse(savedPayload.settings);
    legacySettings.main_api = 'textgenerationwebui';
    fixture.backend.handle({
        method: 'POST',
        url: '/api/settings/save',
        headers: {},
        body: JSON.stringify(legacySettings),
    });

    const { errors, failed } = captureBrowserErrors(window);

    await startHost();
    await load('script.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const seenReady = new Promise(resolve => eventSource.once(event_types.APP_READY, resolve));

    window.jQuery.holdReady(false);
    await Promise.race([seenReady, failed]);

    const scriptMod = await load('script.js');
    expect(scriptMod.main_api).toBe('openai');
    expect(window.SillyTavern?.getContext?.()?.mainApi).toBe('openai');
    expect(window.document.querySelectorAll('.toast-warning')).toHaveLength(0);
    expect(errors).toEqual([]);
});

test('PromptManager re-renders header, footer, and rows cleanly when an extension replaces #completion_prompt_manager_list inside a wrapper', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const script = await load('script.js');
    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    const openai = await load('scripts/openai.js');
    openai.initOpenAI();
    script.changeMainAPI?.('openai');
    openai.loadOpenAISettings(
        { openai_setting_names: ['Default'], openai_settings: [JSON.stringify({})] },
        { ...openai.oai_settings, preset_settings_openai: 'Default' },
    );
    await ensureDrawerHydrated('left-nav-panel');

    const pm = openai.promptManager;
    pm.activeCharacter = { id: 100001, name: 'Alice' };
    await pm.renderPromptManager();
    await pm.renderPromptManagerListItems();
    const originalList = window.document.getElementById('completion_prompt_manager_list');
    expect(originalList).not.toBeNull();

    // Simulate a third-party extension replacing the prompt list with a fresh empty <ul> inside a host wrapper
    // without touching internal pm.listElement references.
    const wrapper = window.document.createElement('div');
    wrapper.className = 'third-party-list-host';
    originalList.replaceWith(wrapper);
    const wrappedList = window.document.createElement('ul');
    wrappedList.id = 'completion_prompt_manager_list';
    wrapper.append(wrappedList);

    // Remove the existing footer to verify re-insertion anchors after headerDiv, not inside the wrapper.
    const rangeBlock = pm.containerElement.querySelector(':scope > .range-block');
    rangeBlock.querySelector(':scope > .completion_prompt_manager_footer')?.remove();
    pm.error = 'Wrapped render warning';
    await pm.renderPromptManager();
    await pm.renderPromptManagerListItems();

    expect(rangeBlock.querySelector(':scope > .completion_prompt_manager_error')?.textContent).toContain('Wrapped render warning');
    const footer = rangeBlock.querySelector(':scope > .completion_prompt_manager_footer');
    expect(footer).not.toBeNull();
    expect(footer.parentElement).toBe(rangeBlock);
    expect(wrapper.contains(footer)).toBe(false);
    expect(wrapper.contains(wrappedList)).toBe(true);
    expect(wrappedList.querySelector(':scope > .completion_prompt_manager_list_separator')).not.toBeNull();
    expect(wrappedList.querySelectorAll(':scope > .completion_prompt_manager_prompt').length).toBeGreaterThan(0);
    expect(window.jQuery(wrappedList).sortable('instance')).toBeDefined();
});

test('WorldInfo honors deferred $.fn.append capture with jump reveal, ignores pass-through append wrappers, and restores header Select2 lifecycle', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');
    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    const { accountStorage } = await load('scripts/util/AccountStorage.js');
    await ensureDrawerHydrated('WorldInfo');
    const drawer = window.document.getElementById('WorldInfo');
    drawer.classList.replace('closedDrawer', 'openDrawer');
    drawer.style.height = '80px';
    drawer.style.overflow = 'auto';
    wi.initWorldInfo();

    const $ = window.jQuery;
    const editorSelect = window.document.getElementById('world_editor_select');
    const worldInfoSelect = window.document.getElementById('world_info');

    // Extension customizes #world_editor_select Select2 and hides #world_info for a custom display.
    $(editorSelect).select2({
        allowClear: false,
        dropdownCssClass: 'ext-custom-wi-dropdown',
        minimumResultsForSearch: 0,
    });
    worldInfoSelect.style.display = 'none';

    // Desktop first interaction must not overwrite extension Select2 options or mount a duplicate Select2 on hidden #world_info.
    $(editorSelect).trigger('focus');
    expect($(editorSelect).data('select2')?.options?.get('allowClear')).toBe(false);
    expect($(editorSelect).data('select2')?.options?.get('dropdownCssClass')).toBe('ext-custom-wi-dropdown');
    expect($(worldInfoSelect).data('select2')).toBeUndefined();
    expect(window.document.querySelectorAll('#WIMultiSelector .select2-container')).toHaveLength(0);

    const restoreInvoke = stubWindowInvoke(window, {
        get_sillytavern_settings: () => new window.TextEncoder().encode(JSON.stringify({
            world_names: ['CapturedBook', 'VirtualBook'],
        })),
    });
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) restoreInvoke();
    });
    window.__TAURITAVERN__?.invoke?.invalidateAll?.('get_sillytavern_settings');
    await wi.updateWorldInfoList();

    // When the extension later un-hides #world_info, focusing it initializes stock Select2 and quick-select click binding,
    // and destroying/re-focusing re-attaches quick selection to the rebuilt Select2 container.
    worldInfoSelect.style.display = '';
    $(worldInfoSelect).trigger('focus');
    expect($(worldInfoSelect).data('select2')).toBeDefined();
    $(worldInfoSelect).select2('destroy');
    $(worldInfoSelect).trigger('focus');
    expect($(worldInfoSelect).data('select2')).toBeDefined();

    // Select 'VirtualBook' in #world_info and click its Select2 choice chip to verify quick-selection switches #world_editor_select.
    wi.worldInfoCache.set('VirtualBook', { entries: {} });
    $(worldInfoSelect).val(['1']).trigger('change');
    const choiceChip = $(worldInfoSelect).next('span.select2-container').find('.select2-selection__choice__display')[0];
    expect(choiceChip).toBeDefined();
    choiceChip.dispatchEvent(new window.MouseEvent('click', { bubbles: true, cancelable: true }));
    expect($(editorSelect).val()).toBe('1');
    $(editorSelect).val('');

    // 1. Deferred $.fn.append capture during pagination delivers entries and scrolls/highlights jump targets into the drawer viewport.
    const originalPagination = $.fn.pagination;
    let lastPageCalls = [];
    let renderDone = Promise.withResolvers();
    $.fn.pagination = function (options, ...args) {
        if (options && typeof options === 'object' && this[0]?.id === 'world_info_pagination' && typeof options.callback === 'function') {
            const nativeCallback = options.callback;
            options = {
                ...options,
                callback: async function (...cbArgs) {
                    const origAppend = $.fn.append;
                    const list = window.document.getElementById('world_popup_entries_list');
                    const pageCalls = [];
                    $.fn.append = function (...appendArgs) {
                        if (this.length === 1 && this[0] === list) {
                            pageCalls.push(appendArgs);
                            return this;
                        }
                        return origAppend.apply(this, appendArgs);
                    };
                    try {
                        await nativeCallback.apply(this, cbArgs);
                    } finally {
                        $.fn.append = origAppend;
                    }
                    lastPageCalls = pageCalls;
                    // Simulate asynchronous framework mount after nativeCallback resolves.
                    await Promise.resolve();
                    for (const appendArgs of pageCalls) {
                        origAppend.apply($(list), appendArgs);
                    }
                    renderDone.resolve();
                },
            };
        }
        return originalPagination.call(this, options, ...args);
    };
    Object.assign($.fn.pagination, originalPagination);
    onTestFinished(() => { $.fn.pagination = originalPagination; });

    const entries = {};
    for (let i = 0; i < 6; i += 1) {
        entries[i] = { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: i, comment: `Entry ${i}` };
    }
    wi.worldInfoCache.set('CapturedBook', { entries });
    const opened = await wi.openWorldInfoEntry('CapturedBook', 4, { flash: true });
    expect(opened).toBe(true);
    await renderDone.promise;
    await Promise.resolve();

    expect(lastPageCalls.length).toBe(2);
    const jumpedRow = window.document.querySelector('#world_popup_entries_list .world_entry[uid="4"]');
    expect(jumpedRow).not.toBeNull();
    expect(jumpedRow.querySelector('textarea[name="comment"]')?.value).toBe('Entry 4');
    expect(jumpedRow.classList.contains('flash')).toBe(true);
    const drawerRect = drawer.getBoundingClientRect();
    const rowRect = jumpedRow.getBoundingClientRect();
    expect(rowRect.top).toBeGreaterThanOrEqual(drawerRect.top - 1);
    expect(rowRect.top).toBeLessThan(drawerRect.bottom);

    // 2. Removing the deferred capture wrapper restores virtualized mounting (bounded subset of rows),
    // even with a pass-through global $.fn.append wrapper active.
    $.fn.pagination = originalPagination;
    const origGlobalAppend = $.fn.append;
    $.fn.append = function (...args) { return origGlobalAppend.apply(this, args); };
    onTestFinished(() => { $.fn.append = origGlobalAppend; });

    const waitForVirtualRender = createPaginationWaiter(window);
    const bigEntries = {};
    for (let i = 0; i < 60; i += 1) {
        bigEntries[i] = { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: i, comment: `Virtual ${i}` };
    }
    wi.worldInfoCache.set('VirtualBook', { entries: bigEntries });
    accountStorage.setItem('WI_PerPage', '100');
    await waitForVirtualRender(() => wi.showWorldEditor('VirtualBook'));
    const mountedCount = window.document.querySelectorAll('#world_popup_entries_list .world_entry').length;
    expect(mountedCount).toBeGreaterThan(0);
    expect(mountedCount).toBeLessThan(60);
});

test('lazy vendor stylesheets insert before app styles so WorldInfo Select2 dropdown layers above the open drawer', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    window.frameElement.style.width = '1280px';
    window.frameElement.style.height = '800px';
    await startHost();
    await load('script.js');
    const hydrator = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    const wi = await load('scripts/world-info.js');
    const lib = await load('lib.js');

    await hydrator.ensureDrawerHydrated('WorldInfo');
    await lib.getHljs();

    const stylesheetPaths = Array.from(window.document.head.querySelectorAll('link[rel="stylesheet"]'))
        .map((link) => new URL(link.href, window.document.baseURI).pathname);
    const appStylesIndex = stylesheetPaths.findIndex((path) => path.endsWith('/dist/app-styles.bundle.css'));
    const select2Index = stylesheetPaths.findIndex((path) => path.endsWith('/css/select2.min.css'));
    const hljsIndex = stylesheetPaths.findIndex((path) => path.endsWith('/css/bright.min.css'));
    const lateWorldInfoIndex = stylesheetPaths.findIndex((path) => path.endsWith('/css/world-info.css'));

    expect(appStylesIndex).toBeGreaterThan(-1);
    expect(select2Index).toBeGreaterThan(-1);
    expect(hljsIndex).toBeGreaterThan(-1);
    expect(select2Index).toBeLessThan(appStylesIndex);
    expect(hljsIndex).toBeLessThan(appStylesIndex);
    expect(lateWorldInfoIndex).toBe(-1);

    const drawer = window.document.getElementById('WorldInfo');
    window.document.getElementById('preloader')?.style.setProperty('display', 'none');
    drawer.classList.replace('closedDrawer', 'openDrawer');
    wi.initWorldInfo();

    const $ = window.jQuery;
    const editorSelect = window.document.getElementById('world_editor_select');
    for (let i = 0; i < 6; i += 1) {
        const option = window.document.createElement('option');
        option.value = String(i);
        option.textContent = `Lorebook ${i}`;
        editorSelect.appendChild(option);
    }

    $(editorSelect).select2({ width: '100%' });
    $(editorSelect).select2('open');

    const holder = window.document.getElementById('top-settings-holder');
    const dropdown = window.document.querySelector('.select2-container--open .select2-dropdown');
    expect(dropdown).not.toBeNull();
    const holderZ = Number.parseInt(window.getComputedStyle(holder).zIndex, 10);
    const dropdownZ = Number.parseInt(window.getComputedStyle(dropdown).zIndex, 10);
    expect(dropdownZ).toBeGreaterThan(holderZ);
    expect(dropdownZ).toBeGreaterThanOrEqual(40000);

    const rect = dropdown.getBoundingClientRect();
    expect(rect.width).toBeGreaterThan(0);
    expect(rect.height).toBeGreaterThan(0);
    const hit = window.document.elementFromPoint(rect.left + rect.width / 2, rect.top + Math.min(20, rect.height / 2));
    expect(hit).not.toBeNull();
    expect(dropdown.contains(hit)).toBe(true);
    $(editorSelect).select2('close');
});

test('eventSource.emit yields after slow bursts, preserves once/autoFire semantics, and ignores async I/O waits', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const { EventEmitter } = await load('lib/eventemitter.js');

    const origNow = window.performance.now.bind(window.performance);
    let clock = 100;
    window.performance.now = () => clock;
    onTestFinished(() => { window.performance.now = origNow; });

    const emitter = new EventEmitter(['lifecycle_ready', 'lifecycle_sync']);

    // 1. Slow synchronous listener yields a macrotask turn before the next listener;
    //    re-entrant emit during that yield must not execute a `once` listener twice.
    const slowOrder = [];
    let onceCalls = 0;
    let reentrantScheduled = false;
    let reentrantPromise = null;
    emitter.on('slow_reentrant', () => {
        slowOrder.push('slow_1');
        if (!reentrantScheduled) {
            reentrantScheduled = true;
            window.setTimeout(() => {
                slowOrder.push('ui_reentrant');
                reentrantPromise = emitter.emit('slow_reentrant');
            }, 0);
        }
        clock += 20;
    });
    emitter.once('slow_reentrant', () => {
        onceCalls += 1;
        slowOrder.push('once_listener');
    });
    await emitter.emit('slow_reentrant');
    await reentrantPromise;
    expect(onceCalls).toBe(1);
    expect(slowOrder.indexOf('ui_reentrant')).toBeGreaterThan(slowOrder.indexOf('slow_1'));
    expect(slowOrder.indexOf('ui_reentrant')).toBeLessThan(slowOrder.indexOf('once_listener'));

    // 2. Fast listeners do not yield a macrotask turn.
    const fastOrder = [];
    let fastUiDone;
    const fastUiPromise = new Promise((resolve) => { fastUiDone = resolve; });
    emitter.on('fast_event', () => {
        fastOrder.push('fast_1');
        window.setTimeout(() => {
            fastOrder.push('fast_ui_task');
            fastUiDone();
        }, 0);
        clock += 1;
    });
    emitter.on('fast_event', () => {
        fastOrder.push('fast_2');
    });
    await emitter.emit('fast_event');
    await fastUiPromise;
    expect(fastOrder).toEqual(['fast_1', 'fast_2', 'fast_ui_task']);

    // 3. Cumulative synchronous work across multiple listeners yields once the shared budget is reached.
    const cumulativeOrder = [];
    let cumulativeUiDone;
    const cumulativeUiPromise = new Promise((resolve) => { cumulativeUiDone = resolve; });
    emitter.on('cumulative_event', () => {
        cumulativeOrder.push('c1');
        window.setTimeout(() => {
            cumulativeOrder.push('c_ui');
            cumulativeUiDone();
        }, 0);
        clock += 7;
    });
    emitter.on('cumulative_event', () => {
        cumulativeOrder.push('c2');
        clock += 7;
    });
    emitter.on('cumulative_event', () => {
        cumulativeOrder.push('c3');
    });
    await emitter.emit('cumulative_event');
    await cumulativeUiPromise;
    expect(cumulativeOrder).toEqual(['c1', 'c2', 'c_ui', 'c3']);

    // 4. Async I/O wait (wall time advancing while parked on the event loop) must not trigger an extra yield.
    const ioOrder = [];
    let ioUiDone;
    const ioUiPromise = new Promise((resolve) => { ioUiDone = resolve; });
    emitter.on('async_io_event', async () => {
        ioOrder.push('io_start');
        await new Promise((resolve) => window.setTimeout(() => {
            clock += 50;
            resolve();
        }, 0));
        window.setTimeout(() => {
            ioOrder.push('after_io_ui');
            ioUiDone();
        }, 0);
        ioOrder.push('io_end');
    });
    emitter.on('async_io_event', () => {
        ioOrder.push('after_io_listener');
    });
    await emitter.emit('async_io_event');
    await ioUiPromise;
    expect(ioOrder).toEqual(['io_start', 'io_end', 'after_io_listener', 'after_io_ui']);

    // 5. autoFireAfterEmit: late subscriptions arriving during an in-flight emit fire once after
    //    initial listeners finish, reordering an already-registered listener does not duplicate it,
    //    and duplicate registration/single removal follows array semantics.
    const lifecycleOrder = [];
    const initTwo = () => {
        lifecycleOrder.push('init_2');
    };
    const duplicateLate = (payload) => {
        lifecycleOrder.push(`dup:${payload}`);
    };
    emitter.on('lifecycle_ready', () => {
        lifecycleOrder.push('init_1');
        emitter.makeLast('lifecycle_ready', initTwo);
        emitter.makeFirst('lifecycle_ready', initTwo);
        window.setTimeout(() => {
            emitter.once('lifecycle_ready', (payload) => {
                lifecycleOrder.push(`late_once:${payload}`);
            });
            emitter.makeFirst('lifecycle_ready', (payload) => {
                lifecycleOrder.push(`late_first:${payload}`);
            });
            emitter.on('lifecycle_ready', duplicateLate);
            emitter.on('lifecycle_ready', duplicateLate);
            emitter.removeListener('lifecycle_ready', duplicateLate);
        }, 0);
        clock += 20;
    });
    emitter.on('lifecycle_ready', initTwo);
    await emitter.emit('lifecycle_ready', 'ok');
    expect(lifecycleOrder).toEqual(['init_1', 'init_2', 'late_first:ok', 'late_once:ok', 'dup:ok']);

    // 6. Synchronous emitAndWait preserves reorder and shared-callback duplicate registration/removal semantics:
    //    when an initial callback is also re-registered during emit, removing the first registration
    //    must keep the surviving late registration pending rather than dropping it.
    const syncLifecycleOrder = [];
    const syncInitTwo = () => {
        syncLifecycleOrder.push('sync_init_2');
    };
    const sharedCallback = (payload) => {
        syncLifecycleOrder.push(`shared:${payload}`);
    };
    emitter.on('lifecycle_sync', () => {
        syncLifecycleOrder.push('sync_init_1');
        emitter.makeLast('lifecycle_sync', syncInitTwo);
        emitter.on('lifecycle_sync', sharedCallback);
        emitter.removeListener('lifecycle_sync', sharedCallback);
        emitter.on('lifecycle_sync', (payload) => {
            syncLifecycleOrder.push(`sync_late:${payload}`);
        });
    });
    emitter.on('lifecycle_sync', syncInitTwo);
    emitter.on('lifecycle_sync', sharedCallback);
    emitter.emitAndWait('lifecycle_sync', 'ok');
    expect(syncLifecycleOrder).toEqual(['sync_init_1', 'sync_init_2', 'shared:ok', 'shared:ok', 'sync_late:ok']);
});

test('openai.js restores public Chat Completion prompt-building API alongside syncPromptManagerFromProvenance', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    const script = await load('script.js');
    const openai = await load('scripts/openai.js');
    const { Prompt } = await load('scripts/PromptManager.js');

    openai.initOpenAI();
    script.changeMainAPI?.('openai');
    openai.loadOpenAISettings(
        { openai_setting_names: ['Default'], openai_settings: [JSON.stringify({})] },
        { ...openai.oai_settings, preset_settings_openai: 'Default', openai_max_context: 4096, openai_max_tokens: 512 },
    );

    const pm = openai.promptManager;
    pm.activeCharacter = { id: 100001, name: 'Alice' };

    // 1. setOpenAIMessages & setOpenAIMessageExamples
    const userName = script.name1 || 'User';
    const charName = script.name2 || 'Review';
    const rawChat = [
        { name: userName, is_user: true, mes: 'Hello Alice\r\n' },
        { name: charName, is_user: false, mes: 'Hello User' },
    ];
    const formattedMessages = openai.setOpenAIMessages(rawChat);
    expect(formattedMessages).toHaveLength(2);
    expect(formattedMessages[0]).toMatchObject({ role: 'assistant', content: 'Hello User', name: charName });
    expect(formattedMessages[1]).toMatchObject({ role: 'user', content: 'Hello Alice\n', name: userName });

    const examples = openai.setOpenAIMessageExamples([
        `<START>\n${userName}: Hi there\n${charName}: Welcome!`,
    ]);
    expect(examples).toHaveLength(1);
    expect(examples[0]).toEqual([
        { role: 'system', content: 'Hi there', name: 'example_user' },
        { role: 'system', content: 'Welcome!', name: 'example_assistant' },
    ]);

    // 2. Message.createAsync, Message.fromPromptAsync, MessageCollection.flatten, ChatCompletion
    const tokenCounter = new openai.TokenHandler(async (msgs) => msgs.map((m) => Math.max(1, String(m.content ?? '').length)));
    const created = await openai.Message.createAsync('system', 'System instruction', 'sys1', tokenCounter);
    expect(created.getTokens()).toBeGreaterThan(0);

    const fromPrompt = await openai.Message.fromPromptAsync(
        new Prompt({ identifier: 'sys2', role: 'system', content: 'Extra instruction' }),
        tokenCounter,
    );
    expect(fromPrompt.getTokens()).toBeGreaterThan(0);

    const nested = new openai.MessageCollection('outer', new openai.MessageCollection('inner', created, fromPrompt));
    expect(nested.flatten()).toEqual([created, fromPrompt]);

    const completion = new openai.ChatCompletion();
    completion.setTokenBudget(1000, 100);
    completion.add(new openai.MessageCollection('sys', created, fromPrompt));
    const userMsg = await openai.Message.createAsync('user', 'Hi', 'u1', tokenCounter);
    completion.add(new openai.MessageCollection('chat', userMsg));
    await completion.squashSystemMessages(tokenCounter);
    expect(completion.getChat()).toEqual([
        { role: 'system', content: 'System instruction\nExtra instruction' },
        { role: 'user', content: 'Hi' },
    ]);

    // 3. prepareOpenAIMessages builds messages and updates PromptManager cleanly
    const [preparedChat, tokenCounts] = await openai.prepareOpenAIMessages({
        name2: 'Alice',
        charDescription: 'A helpful assistant.',
        charPersonality: 'Kind',
        scenario: 'Testing',
        worldInfoBefore: 'Lore before',
        worldInfoAfter: 'Lore after',
        bias: '',
        type: 'normal',
        quietPrompt: '',
        quietImage: null,
        extensionPrompts: {},
        cyclePrompt: '',
        systemPromptOverride: '',
        jailbreakPromptOverride: '',
        messages: openai.setOpenAIMessages(rawChat),
        messageExamples: examples,
    }, true);
    expect(Array.isArray(preparedChat)).toBe(true);
    expect(preparedChat.some((msg) => msg.role === 'user' && String(msg.content).includes('Hello Alice'))).toBe(true);
    expect(typeof tokenCounts).toBe('object');

    // 4. syncPromptManagerFromProvenance still projects Rust compiler provenance cleanly
    openai.syncPromptManagerFromProvenance({
        messages: [
            { role: 'system', content: 'System prompt' },
            { role: 'user', content: 'User turn' },
        ],
        provenance: {
            totalTokens: 25,
            pieces: [
                { sourceKind: 'char', identifier: 'char_system_prompt', label: 'Main Prompt', messageIndex: 0, tokens: 15 },
                { sourceKind: 'chat', identifier: 'chat_0', label: 'User turn', messageIndex: 1, tokens: 10 },
            ],
        },
    }, { render: false });
    expect(pm.tokenUsage).toBe(25);
    expect(pm.tokenHandler.getTokensForIdentifier('main')).toBe(15);
    expect(pm.tokenHandler.getTokensForIdentifier('chatHistory')).toBe(10);
    expect(pm.messages.getItemByIdentifier('main')?.getTokens()).toBe(15);
});

test('retired Text Completion stubs fail fast and lib.js exports yaml', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    const script = await load('script.js');
    const nai = await load('scripts/nai-settings.js');
    const horde = await load('scripts/horde.js');
    const textgen = await load('scripts/textgen-settings.js');
    const lib = await load('lib.js');

    // Retired placeholders on script.js
    expect(script.novelai_settings).toEqual([]);
    expect(Object.isFrozen(script.novelai_settings)).toBe(true);
    expect(script.novelai_setting_names).toEqual({});
    expect(Object.isFrozen(script.novelai_setting_names)).toBe(true);
    expect(script.nai_settings).toEqual({});
    expect(Object.isFrozen(script.nai_settings)).toBe(true);

    // Retired Text Completion stubs
    expect(nai.nai_settings).toEqual({});
    expect(Object.isFrozen(nai.nai_settings)).toBe(true);
    expect(() => nai.getNovelGenerationData()).toThrow(/NovelAI Text Completion backend has been retired/);
    expect(() => nai.generateNovelWithStreaming()).toThrow(/NovelAI Text Completion backend has been retired/);

    expect(horde.MIN_LENGTH).toBe(1);
    expect(() => horde.generateHorde()).toThrow(/AI Horde Text Completion backend has been retired/);

    expect(textgen.textgenerationwebui_settings).toEqual({});
    expect(Object.isFrozen(textgen.textgenerationwebui_settings)).toBe(true);
    expect(() => textgen.getTextGenGenerationData()).toThrow(/Text Completion WebUI backend has been retired/);
    expect(() => textgen.generateTextGenWithStreaming()).toThrow(/Text Completion WebUI backend has been retired/);

    // lib.js yaml export
    expect(typeof lib.yaml?.parse).toBe('function');
    expect(typeof lib.yaml?.stringify).toBe('function');
    const serialized = lib.yaml.stringify({ prompt: 'hello', tags: ['a', 'b'] });
    expect(lib.yaml.parse(serialized)).toEqual({ prompt: 'hello', tags: ['a', 'b'] });
});

test('managed ChatSurface defers runtime activation until after APP_READY, CHAT_CHANGED, and CHAT_LOADED', async () => {
    const { window, fixture, load, startHost, close } = await createFrontend();
    onTestFinished(close);

    const runtimeChat = [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity: 'runtime-order-integrity' } },
        { name: 'Review', is_user: false, is_system: false, mes: '```html\n<div>initial-runtime</div>\n```', send_date: '2026-01-01T12:00:00Z', extra: {} },
    ];
    const secondRuntimeChat = [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity: 'runtime-order-second-integrity' } },
        { name: 'Review', is_user: false, is_system: false, mes: '```html\n<div>second-runtime</div>\n```', send_date: '2026-01-02T12:00:00Z', extra: {} },
    ];
    for (const [file_name, chat] of [['review-chat', runtimeChat], ['second-runtime-chat', secondRuntimeChat]]) {
        fixture.backend.handle({
            method: 'POST',
            url: '/api/chats/save',
            headers: {},
            body: JSON.stringify({ file_name, chat, force: true }),
        });
    }

    const { errors, failed } = captureBrowserErrors(window);
    await startHost();
    await load('script.js');

    const { eventSource, event_types } = await load('scripts/events.js');
    const timeline = [];
    let activatedResolve = null;
    const waitForActivation = () => new Promise(resolve => { activatedResolve = resolve; });

    window.__TAURITAVERN__.api.chatSurface.registerParticipant({
        id: 'test/chat-open-runtime-order',
        protocolVersion: 1,
        prepareContent({ content }, claims) {
            const source = content.querySelector('pre');
            if (source) {
                claims.claim(source, () => {
                    const label = source.textContent?.includes('second-runtime') ? 'second' : 'initial';
                    timeline.push(`RUNTIME_ACTIVATE:${label}`);
                    activatedResolve?.(label);
                    return () => {};
                });
            }
        },
    });

    eventSource.on(event_types.APP_READY, () => { timeline.push('APP_READY'); });
    eventSource.on(event_types.CHAT_CHANGED, async (chatId) => {
        // Yield across two animation frames while CHAT_CHANGED is in flight to prove
        // managed runtime admission stays suspended even across frames until CHAT_LOADED.
        await new Promise(resolve => window.requestAnimationFrame(() => window.requestAnimationFrame(resolve)));
        timeline.push(`CHAT_CHANGED:${chatId}`);
    });
    eventSource.on(event_types.CHAT_LOADED, async () => {
        await new Promise(resolve => window.requestAnimationFrame(() => window.requestAnimationFrame(resolve)));
        timeline.push('CHAT_LOADED');
    });

    const firstActivated = waitForActivation();
    window.jQuery.holdReady(false);
    await Promise.race([firstActivated, failed]);

    const appReadyIdx = timeline.indexOf('APP_READY');
    const firstChangedIdx = timeline.indexOf('CHAT_CHANGED:review-chat');
    const firstLoadedIdx = timeline.indexOf('CHAT_LOADED');
    const firstRuntimeIdx = timeline.indexOf('RUNTIME_ACTIVATE:initial');
    expect(appReadyIdx).toBeGreaterThanOrEqual(0);
    expect(firstChangedIdx).toBeGreaterThan(appReadyIdx);
    expect(firstLoadedIdx).toBeGreaterThan(firstChangedIdx);
    expect(firstRuntimeIdx).toBeGreaterThan(firstLoadedIdx);

    const secondActivated = waitForActivation();
    const { openCharacterChat } = await load('script.js');
    await openCharacterChat('second-runtime-chat');
    await Promise.race([secondActivated, failed]);

    const secondChangedIdx = timeline.indexOf('CHAT_CHANGED:second-runtime-chat');
    const secondLoadedIdx = timeline.lastIndexOf('CHAT_LOADED');
    const secondRuntimeIdx = timeline.indexOf('RUNTIME_ACTIVATE:second');
    expect(secondChangedIdx).toBeGreaterThan(firstRuntimeIdx);
    expect(secondLoadedIdx).toBeGreaterThan(secondChangedIdx);
    expect(secondRuntimeIdx).toBeGreaterThan(secondLoadedIdx);
    await new Promise(resolve => window.requestAnimationFrame(resolve));
    expect(errors).toEqual([]);
});

test('managed ChatSurface keeps runtime admission suspended until all APP_READY listeners finish when a startup listener opens a chat', async () => {
    const { window, fixture, load, startHost, close } = await createFrontend();
    onTestFinished(close);

    const startupOpenedChat = [
        { user_name: 'User', character_name: 'Review', chat_metadata: { integrity: 'startup-listener-chat' } },
        { name: 'Review', is_user: false, is_system: false, mes: '```html\n<div>startup-listener-runtime</div>\n```', send_date: '2026-01-03T12:00:00Z', extra: {} },
    ];
    fixture.backend.handle({
        method: 'POST',
        url: '/api/chats/save',
        headers: {},
        body: JSON.stringify({ file_name: 'startup-listener-chat', chat: startupOpenedChat, force: true }),
    });

    const { errors, failed } = captureBrowserErrors(window);
    await startHost();
    const { selectCharacterById } = await load('script.js');
    const { eventSource, event_types } = await load('scripts/events.js');

    const timeline = [];
    let activatedResolve = null;
    const activated = new Promise(resolve => { activatedResolve = resolve; });

    window.__TAURITAVERN__.api.chatSurface.registerParticipant({
        id: 'test/startup-listener-chat-open',
        protocolVersion: 1,
        prepareContent({ content }, claims) {
            const source = content.querySelector('pre');
            if (source && source.textContent?.includes('startup-listener-runtime')) {
                claims.claim(source, () => {
                    timeline.push('RUNTIME_ACTIVATE:startup-listener');
                    activatedResolve?.();
                    return () => {};
                });
            }
        },
    });

    // Simulate an extension (e.g. QuickReply executeOnStartup) opening a chat inside APP_READY
    // while a subsequent APP_READY listener still spans multiple animation frames.
    eventSource.on(event_types.APP_READY, async () => {
        timeline.push('APP_READY:open-chat:start');
        await selectCharacterById(0, { chatFile: 'startup-listener-chat' });
        timeline.push('APP_READY:open-chat:done');
    });
    eventSource.on(event_types.APP_READY, async () => {
        await new Promise(resolve => window.requestAnimationFrame(() => window.requestAnimationFrame(resolve)));
        timeline.push('APP_READY:late-listener:done');
    });

    window.jQuery.holdReady(false);
    await Promise.race([activated, failed]);
    await new Promise(resolve => window.requestAnimationFrame(resolve));

    const openDoneIdx = timeline.indexOf('APP_READY:open-chat:done');
    const lateListenerIdx = timeline.indexOf('APP_READY:late-listener:done');
    const runtimeIdx = timeline.indexOf('RUNTIME_ACTIVATE:startup-listener');
    expect(openDoneIdx).toBeGreaterThanOrEqual(0);
    expect(lateListenerIdx).toBeGreaterThan(openDoneIdx);
    expect(runtimeIdx).toBeGreaterThan(lateListenerIdx);
    expect(errors).toEqual([]);
});

test('getContext returns isolated shallow-copied static sub-objects while preserving shared method references', async () => {
    const frontend = await createFrontend();
    onTestFinished(frontend.close);
    await frontend.startHost();
    const { getContext } = await frontend.load('scripts/st-context.js');

    const first = getContext();
    const second = getContext();
    expect(first.swipe).not.toBe(second.swipe);
    expect(first.variables).not.toBe(second.variables);
    expect(first.variables.local).not.toBe(second.variables.local);
    expect(first.variables.global).not.toBe(second.variables.global);
    expect(first.symbols).not.toBe(second.symbols);
    expect(first.constants).not.toBe(second.constants);

    // Underlying bound functions and method references remain shared without per-call re-allocation.
    expect(first.registerMacro).toBe(second.registerMacro);
    expect(first.registerFunctionTool).toBe(second.registerFunctionTool);
    expect(first.swipe.left).toBe(second.swipe.left);
    expect(first.swipe.state).toBe(second.swipe.state);
    expect(first.variables.local.get).toBe(second.variables.local.get);
    expect(first.variables.local.has).toBe(second.variables.local.has);
    expect(first.variables.global.set).toBe(second.variables.global.set);
    expect(first.symbols.ignore).toBe(second.symbols.ignore);
    expect(first.constants.unset).toBe(second.constants.unset);

    // Strict-mode writes/extensions from third-party scripts must not throw TypeError or leak across callers.
    const originalSwipeLeft = second.swipe.left;
    const originalLocalGet = second.variables.local.get;
    const originalGlobalSet = second.variables.global.set;
    const originalIgnoreSymbol = second.symbols.ignore;
    const originalUnset = second.constants.unset;

    expect(() => {
        first.swipe.left = () => 'custom-left';
        first.swipe.customHook = true;
        first.variables.local.has ??= () => false;
        first.variables.local.get = () => 'hijacked';
        first.variables.local.customHelper = 'local-only';
        first.variables.global.set = () => {};
        first.variables.global.customHelper = 'global-only';
        first.variables.customNamespace = { ok: true };
        first.symbols.ignore = Symbol('local-override');
        first.symbols.custom = Symbol('custom');
        first.constants.unset = 'local-override';
        first.constants.custom = 'extra';
    }).not.toThrow();

    const third = getContext();
    for (const other of [second, third]) {
        expect(other.swipe.left).toBe(originalSwipeLeft);
        expect(other.swipe.customHook).toBeUndefined();
        expect(other.variables.local.get).toBe(originalLocalGet);
        expect(other.variables.local.customHelper).toBeUndefined();
        expect(other.variables.global.set).toBe(originalGlobalSet);
        expect(other.variables.global.customHelper).toBeUndefined();
        expect(other.variables.customNamespace).toBeUndefined();
        expect(other.symbols.ignore).toBe(originalIgnoreSymbol);
        expect(other.symbols.custom).toBeUndefined();
        expect(other.constants.unset).toBe(originalUnset);
        expect(other.constants.custom).toBeUndefined();
    }
});

test('templates finalized cache skips oversized dynamic outputs and clears via clearFinalizedTemplateCache', async () => {
    const frontend = await createFrontend();
    onTestFinished(frontend.close);
    await frontend.startHost();
    const origInvoke = frontend.window.__TAURI_INTERNALS__.invoke;
    frontend.window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'read_frontend_template' && args?.name === '__perf_cache_cap_test__.html') {
            return '<div class="probe">{{body}}</div>';
        }
        return origInvoke(command, args, options);
    };
    const { DOMPurify } = await frontend.load('lib.js');
    const { renderTemplateAsync, clearFinalizedTemplateCache } = await frontend.load('scripts/templates.js');

    let sanitizeCalls = 0;
    const origSanitize = DOMPurify.sanitize;
    DOMPurify.sanitize = function (...args) {
        sanitizeCalls += 1;
        return origSanitize.apply(this, args);
    };
    try {
        clearFinalizedTemplateCache();
        const smallFirst = await renderTemplateAsync('__perf_cache_cap_test__', { body: 'hello' }, true, false);
        const smallSecond = await renderTemplateAsync('__perf_cache_cap_test__', { body: 'hello' }, true, false);
        expect(smallFirst).toBe('<div class="probe">hello</div>');
        expect(smallSecond).toBe(smallFirst);
        expect(sanitizeCalls).toBe(1);

        clearFinalizedTemplateCache();
        const smallThird = await renderTemplateAsync('__perf_cache_cap_test__', { body: 'hello' }, true, false);
        expect(smallThird).toBe(smallFirst);
        expect(sanitizeCalls).toBe(2);

        // Oversized dynamic template (> 64 KiB) must not enter FINALIZED_TEMPLATE_CACHE.
        const huge = 'x'.repeat(65 * 1024);
        const hugeFirst = await renderTemplateAsync('__perf_cache_cap_test__', { body: huge }, true, false);
        const hugeSecond = await renderTemplateAsync('__perf_cache_cap_test__', { body: huge }, true, false);
        expect(hugeFirst).toBe(`<div class="probe">${huge}</div>`);
        expect(hugeSecond).toBe(hugeFirst);
        expect(sanitizeCalls).toBe(4);
    } finally {
        DOMPurify.sanitize = origSanitize;
        clearFinalizedTemplateCache();
    }
});
