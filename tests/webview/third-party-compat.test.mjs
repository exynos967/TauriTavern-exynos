import { expect, onTestFinished, test } from '@rstest/core';
import { captureBrowserErrors, createFrontend } from '../helpers/frontend.mjs';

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
