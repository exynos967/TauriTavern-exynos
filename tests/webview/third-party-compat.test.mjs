import { expect, onTestFinished, test } from '@rstest/core';
import { captureBrowserErrors, createFrontend, createPaginationWaiter } from '../helpers/frontend.mjs';

function jqueryAjax(window, options) {
    return new Promise(resolve => {
        window.jQuery.ajax({
            ...options,
            success: (data, _status, xhr) => resolve({ status: xhr.status, data }),
            error: xhr => resolve({
                status: xhr.status,
                data: xhr.responseJSON ?? (() => {
                    try { return JSON.parse(xhr.responseText); } catch { return xhr.responseText; }
                })(),
            }),
        });
    });
}

test('real startup initializes third-party globals, ABI v2, real event order, deferred extension activation, chat switch, and persistence', async () => {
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

    // 1. Real startup lifecycle ordering & deferred third-party module activation
    expect(lifecycleOrder.indexOf('APP_INITIALIZED')).toBeGreaterThanOrEqual(0);
    expect(lifecycleOrder.indexOf('APP_READY')).toBeGreaterThan(lifecycleOrder.indexOf('APP_INITIALIZED'));
    expect(lifecycleOrder.indexOf('EXTENSION_SETTINGS_LOADED')).toBeGreaterThanOrEqual(0);
    expect(window.webHostFixtureActivated).toBe(true);
    // Snapshot captured synchronously inside the deferred third-party module proves drawers were hydrated BEFORE it evaluated.
    expect(window.webHostFixtureDomSnapshot).toEqual({
        remainingLazyDrawers: 0,
        hasOpenAiSettings: true,
        hasWorldEditorSelect: true,
        hasCustomCss: true,
    });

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

test('/api/extensions/data-migration/* thin shims preserve fetch and $.ajax method, args, status, and response contracts', async () => {
    const { window, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    const invokeCalls = [];
    let exportJobIdToReturn = 'job-exp-42';
    const originalInvoke = window.__TAURI__.core.invoke;
    window.__TAURI__.core.invoke = async (command, args, options) => {
        invokeCalls.push({ command, args });
        switch (command) {
            case 'import_data_archive_from_picker':
                return { job_id: 'job-imp-1', picked: true };
            case 'start_export_data_archive':
                return exportJobIdToReturn;
            case 'save_export_data_archive':
                return { delivered: true };
            case 'get_data_archive_job_status':
                return { job_id: args?.job_id, status: 'running', progress: 55 };
            case 'cancel_data_archive_job':
                return null;
            default:
                return originalInvoke(command, args, options);
        }
    };

    // 1. POST /api/extensions/data-migration/import (fetch + $.ajax)
    const impFetch = await window.fetch('/api/extensions/data-migration/import', { method: 'POST' });
    expect(impFetch.status).toBe(200);
    expect(await impFetch.json()).toEqual({ ok: true, job_id: 'job-imp-1', picked: true });

    const impAjax = await jqueryAjax(window, { url: '/api/extensions/data-migration/import', method: 'POST' });
    expect(impAjax.status).toBe(200);
    expect(impAjax.data).toEqual({ ok: true, job_id: 'job-imp-1', picked: true });

    // 2. POST /api/extensions/data-migration/export (200 via fetch & $.ajax, 500 when empty job id)
    const expFetch = await window.fetch('/api/extensions/data-migration/export', { method: 'POST' });
    expect(expFetch.status).toBe(200);
    expect(await expFetch.json()).toEqual({ ok: true, job_id: 'job-exp-42' });

    const expAjax = await jqueryAjax(window, { url: '/api/extensions/data-migration/export', method: 'POST' });
    expect(expAjax.status).toBe(200);
    expect(expAjax.data).toEqual({ ok: true, job_id: 'job-exp-42' });

    exportJobIdToReturn = '   ';
    const expMissing = await window.fetch('/api/extensions/data-migration/export', { method: 'POST' });
    expect(expMissing.status).toBe(500);
    expect(await expMissing.json()).toEqual({ error: 'Export job id is missing' });
    exportJobIdToReturn = 'job-exp-42';

    // 3. POST /api/extensions/data-migration/export/save (200 via fetch & $.ajax, 400 when missing job_id)
    const saveFetch = await window.fetch('/api/extensions/data-migration/export/save', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ job_id: 'job-exp-42' }),
    });
    expect(saveFetch.status).toBe(200);
    expect(await saveFetch.json()).toEqual({ ok: true, delivered: true });

    const saveAjax = await jqueryAjax(window, {
        url: '/api/extensions/data-migration/export/save',
        method: 'POST',
        contentType: 'application/json',
        data: JSON.stringify({ job_id: 'job-exp-42' }),
    });
    expect(saveAjax.status).toBe(200);
    expect(saveAjax.data).toEqual({ ok: true, delivered: true });

    const saveBad = await window.fetch('/api/extensions/data-migration/export/save', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
    });
    expect(saveBad.status).toBe(400);
    expect(await saveBad.json()).toEqual({ error: 'Missing job id' });

    // 4. GET /api/extensions/data-migration/job?id=... (200 via fetch & $.ajax, 400 when missing id)
    const jobFetch = await window.fetch('/api/extensions/data-migration/job?id=job-exp-42', { method: 'GET' });
    expect(jobFetch.status).toBe(200);
    expect(await jobFetch.json()).toEqual({ job_id: 'job-exp-42', status: 'running', progress: 55 });

    const jobAjax = await jqueryAjax(window, {
        url: '/api/extensions/data-migration/job?id=job-exp-42',
        method: 'GET',
    });
    expect(jobAjax.status).toBe(200);
    expect(jobAjax.data).toEqual({ job_id: 'job-exp-42', status: 'running', progress: 55 });

    const jobBad = await window.fetch('/api/extensions/data-migration/job', { method: 'GET' });
    expect(jobBad.status).toBe(400);
    expect(await jobBad.json()).toEqual({ error: 'Missing job id' });

    // 5. POST /api/extensions/data-migration/job/cancel (200 via fetch & $.ajax, 400 when missing job_id)
    const cancelFetch = await window.fetch('/api/extensions/data-migration/job/cancel', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ job_id: 'job-exp-42' }),
    });
    expect(cancelFetch.status).toBe(200);
    expect(await cancelFetch.json()).toEqual({ ok: true });

    const cancelAjax = await jqueryAjax(window, {
        url: '/api/extensions/data-migration/job/cancel',
        method: 'POST',
        contentType: 'application/json',
        data: JSON.stringify({ job_id: 'job-exp-42' }),
    });
    expect(cancelAjax.status).toBe(200);
    expect(cancelAjax.data).toEqual({ ok: true });

    const cancelBad = await window.fetch('/api/extensions/data-migration/job/cancel', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
    });
    expect(cancelBad.status).toBe(400);
    expect(await cancelBad.json()).toEqual({ error: 'Missing job id' });

    // Verify exact IPC commands and payload arguments dispatched by the restored thin shims.
    expect(invokeCalls.filter(c => c.command === 'import_data_archive_from_picker')).toHaveLength(2);
    expect(invokeCalls.filter(c => c.command === 'start_export_data_archive')).toHaveLength(3);
    expect(invokeCalls.filter(c => c.command === 'save_export_data_archive')).toEqual([
        { command: 'save_export_data_archive', args: expect.objectContaining({ job_id: 'job-exp-42', jobId: 'job-exp-42' }) },
        { command: 'save_export_data_archive', args: expect.objectContaining({ job_id: 'job-exp-42', jobId: 'job-exp-42' }) },
    ]);
    expect(invokeCalls.filter(c => c.command === 'get_data_archive_job_status')).toEqual([
        { command: 'get_data_archive_job_status', args: expect.objectContaining({ job_id: 'job-exp-42', jobId: 'job-exp-42' }) },
        { command: 'get_data_archive_job_status', args: expect.objectContaining({ job_id: 'job-exp-42', jobId: 'job-exp-42' }) },
    ]);
    expect(invokeCalls.filter(c => c.command === 'cancel_data_archive_job')).toEqual([
        { command: 'cancel_data_archive_job', args: expect.objectContaining({ job_id: 'job-exp-42', jobId: 'job-exp-42' }) },
        { command: 'cancel_data_archive_job', args: expect.objectContaining({ job_id: 'job-exp-42', jobId: 'job-exp-42' }) },
    ]);
});

test('lazy cold /api/* routes preserve 404 and 400 contracts via fetch and $.ajax', async () => {
    const { window, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    const unknownResp = await window.fetch('/api/nonexistent-endpoint-check', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
    });
    expect(unknownResp.status).toBe(404);
    expect(typeof (await unknownResp.json()).error).toBe('string');

    const vectorUnknown = await window.fetch('/api/vector/unsupported-probe', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
    });
    expect(vectorUnknown.status).toBe(404);
    expect(await vectorUnknown.json()).toMatchObject({ error: expect.stringContaining('Unsupported vector endpoint') });

    const spritesBad = await window.fetch('/api/sprites/get', { method: 'GET' });
    expect(spritesBad.status).toBe(400);

    const translateMissing = await window.fetch('/api/translate/', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
    });
    expect(translateMissing.status).toBe(404);

    const ajaxResult = await jqueryAjax(window, {
        url: '/api/vector/unsupported-probe',
        method: 'POST',
        contentType: 'application/json',
        data: '{}',
    });
    expect(ajaxResult.status).toBe(404);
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

test('NovelAI compatibility shim links for third-party imports and fails fast on generation', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    const naiMod = await load('scripts/nai-settings.js');
    const scriptMod = await load('script.js');

    expect(naiMod.nai_settings).toEqual({});
    expect(naiMod.novelai_settings).toEqual([]);
    expect(naiMod.novelai_setting_names).toEqual([]);
    expect(scriptMod.nai_settings).toBe(naiMod.nai_settings);
    expect(scriptMod.novelai_settings).toBe(naiMod.novelai_settings);
    expect(scriptMod.novelai_setting_names).toBe(naiMod.novelai_setting_names);
    expect(() => naiMod.getNovelGenerationData()).toThrow(/NovelAI/i);
    await expect(naiMod.generateNovelWithStreaming()).rejects.toThrow(/NovelAI/i);
});

test('PromptManager re-renders header, footer, and rows cleanly when an extension replaces #completion_prompt_manager_list inside a wrapper', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const script = await load('script.js');
    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    const openai = await load('scripts/openai.js');
    openai.initOpenAI();
    script.changeMainAPI('openai');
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

    const origFetch = window.fetch.bind(window);
    window.fetch = async (url, options) => {
        if (String(url) === '/api/settings/get') {
            return window.Response.json({ world_names: ['CapturedBook', 'VirtualBook'] });
        }
        return origFetch(url, options);
    };
    onTestFinished(() => { window.fetch = origFetch; });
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

test('Route 1 delegation dynamically toggles native ScopedScriptRuntime, code-render, and prompt-template EJS for JS-Slash-Runner and ST-Prompt-Template', async () => {
    const { createMockTauriFixture } = await import('../helpers/mock-tauri-host/fixture.mjs');
    const contentResp = await fetch('/__test/frontend-content.json');
    const { settings, theme, extensions: baseExtensions } = await contentResp.json();
    const delegatedSettings = structuredClone(settings);
    delegatedSettings.extension_settings ??= {};
    delegatedSettings.extension_settings.disabledExtensions = [
        ...(delegatedSettings.extension_settings.disabledExtensions ?? []),
        'third-party/JS-Slash-Runner',
        'third-party/ST-Prompt-Template',
    ];
    const fixture = createMockTauriFixture(delegatedSettings, theme, [
        ...baseExtensions,
        { name: 'third-party/JS-Slash-Runner', type: 'local' },
        { name: 'third-party/ST-Prompt-Template', type: 'local' },
    ]);

    const { window, load, startHost, close } = await createFrontend({ fixture });
    onTestFinished(close);

    // Serve minimal manifests (no js/css asset) so third-party discovery/activation succeeds without network 404s.
    const originalFetch = window.fetch.bind(window);
    window.fetch = async (input, init) => {
        const href = typeof input === 'string' ? input : (input instanceof window.Request ? input.url : String(input));
        if (href.endsWith('/scripts/extensions/third-party/JS-Slash-Runner/manifest.json')) {
            return window.Response.json({ display_name: 'JS-Slash-Runner' });
        }
        if (href.endsWith('/scripts/extensions/third-party/ST-Prompt-Template/manifest.json')) {
            return window.Response.json({ display_name: 'ST-Prompt-Template' });
        }
        return originalFetch(input, init);
    };

    const { errors, failed } = captureBrowserErrors(window);
    await startHost();
    await load('script.js');

    const { eventSource, event_types } = await load('scripts/events.js');
    const extensions = await load('scripts/extensions.js');
    const hostRuntimeGate = await load('tauri/main/services/tavern-helper/host-runtime-gate.js');
    const { buildCompilePreviewDto } = await load('tauri/main/services/dev-logging/compile-preview-context.js');

    const seenReady = new Promise(resolve => eventSource.once(event_types.APP_READY, resolve));
    const seenChat = new Promise(resolve => eventSource.once(event_types.CHAT_CHANGED, resolve));
    window.jQuery.holdReady(false);
    await Promise.race([Promise.all([seenReady, seenChat]), failed]);
    await hostRuntimeGate.awaitScopedScriptRuntimeReconcile({ resetRetries: true });

    // 1. Both third-party extensions are disabled -> native runtime, code-render, and native EJS are active.
    expect(extensions.isCodeRenderDelegatedToThirdPartyRenderer()).toBe(false);
    expect(extensions.isPromptTemplateDelegatedToThirdParty()).toBe(false);
    expect(window.SillyTavern.getContext().isPromptTemplateDelegatedToThirdParty()).toBe(false);
    expect(await hostRuntimeGate.resolveScopedScriptRuntimeGateState()).toBe('native');
    expect(window.__tauritavernScopedScriptRuntime).toBeTruthy();
    expect(window.document.getElementById('tt-scoped-script-host')).not.toBeNull();
    expect((await buildCompilePreviewDto({
        chatRef: { kind: 'character', characterId: 'Review', fileName: 'review-chat.jsonl' },
        stableChatId: 'review-integrity',
    })).evaluateEjs).toBe(true);

    // 2. Enable JS-Slash-Runner and ST-Prompt-Template -> native runtime tears down & delegation flips to true.
    extensions.extension_settings.disabledExtensions = extensions.extension_settings.disabledExtensions.filter(
        name => name !== 'third-party/JS-Slash-Runner' && name !== 'third-party/ST-Prompt-Template',
    );
    await eventSource.emit(event_types.SETTINGS_UPDATED);
    await hostRuntimeGate.awaitScopedScriptRuntimeReconcile({ resetRetries: true });

    expect(extensions.isCodeRenderDelegatedToThirdPartyRenderer()).toBe(true);
    expect(extensions.isPromptTemplateDelegatedToThirdParty()).toBe(true);
    expect(window.SillyTavern.getContext().isPromptTemplateDelegatedToThirdParty()).toBe(true);
    expect(await hostRuntimeGate.resolveScopedScriptRuntimeGateState()).toBe('delegated');
    expect(window.__tauritavernScopedScriptRuntime).toBeUndefined();
    expect(window.__TAURITAVERN__.services.scopedScriptRuntime).toBeNull();
    expect(window.document.getElementById('tt-scoped-script-host')).toBeNull();
    expect((await buildCompilePreviewDto({
        chatRef: { kind: 'character', characterId: 'Review', fileName: 'review-chat.jsonl' },
        stableChatId: 'review-integrity',
    })).evaluateEjs).toBe(false);

    // 3. Per-extension inner switches disable delegation while the extension remains installed.
    extensions.extension_settings.tavern_helper = { render: { enabled: false } };
    extensions.extension_settings['ST-Prompt-Template'] = { enabled: false };
    expect(extensions.isCodeRenderDelegatedToThirdPartyRenderer()).toBe(false);
    expect(extensions.isPromptTemplateDelegatedToThirdParty()).toBe(false);
    expect((await buildCompilePreviewDto({
        chatRef: { kind: 'character', characterId: 'Review', fileName: 'review-chat.jsonl' },
        stableChatId: 'review-integrity',
    })).evaluateEjs).toBe(true);

    // 4. Disabling JS-Slash-Runner again cleanly restores the native ScopedScriptRuntime.
    extensions.extension_settings.disabledExtensions.push('third-party/JS-Slash-Runner');
    await eventSource.emit(event_types.SETTINGS_UPDATED);
    await hostRuntimeGate.awaitScopedScriptRuntimeReconcile({ resetRetries: true });

    expect(await hostRuntimeGate.resolveScopedScriptRuntimeGateState()).toBe('native');
    expect(window.__tauritavernScopedScriptRuntime).toBeTruthy();
    expect(window.document.getElementById('tt-scoped-script-host')).not.toBeNull();
    expect(errors).toEqual([]);
});
