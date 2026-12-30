import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';
import { createMockTauriFixture } from '../helpers/mock-tauri-host/fixture.mjs';

async function createFixtureWithSettings(mutateSettings) {
    const response = await fetch('/__test/frontend-content.json');
    const { settings, theme, extensions } = await response.json();
    const fixture = createMockTauriFixture(settings, theme, extensions);
    const { payload } = fixture.snapshot();
    const parsed = JSON.parse(payload.settings);
    mutateSettings(parsed, payload);
    payload.settings = JSON.stringify(parsed);
    return fixture;
}

async function bootApp({ mutateSettings, onInvoke, classicChat = false } = {}) {
    const fixture = mutateSettings ? await createFixtureWithSettings(mutateSettings) : undefined;
    const app = await createFrontend({ fixture });
    onTestFinished(() => {
        app.close();
    });

    const { window, load, startHost } = app;
    if (classicChat) {
        await window.__TAURI_INTERNALS__.invoke('update_tauritavern_settings', { dto: { chat_virtualization_enabled: false } });
    }
    await startHost();

    if (onInvoke) {
        const previousInvoke = window.__TAURI_INTERNALS__.invoke;
        window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
            return await onInvoke(command, args, options, previousInvoke);
        };
    }

    const script = await load('script.js');
    const openai = await load('scripts/openai.js');
    const { power_user } = await load('scripts/power-user.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const { ensureDrawerHydrated, isDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    const { getStringHash } = await load('scripts/utils.js');
    const { accountStorage } = await load('scripts/util/AccountStorage.js');

    const started = [
        event_types.APP_READY,
        event_types.SETTINGS_UPDATED,
        event_types.EXTENSION_SETTINGS_LOADED,
        event_types.CHAT_CHANGED,
    ].map(event => new Promise(resolve => eventSource.once(event, resolve)));

    window.jQuery.holdReady(false);
    await Promise.all(started);

    onTestFinished(() => {
        script.cancelPendingSettingsSave();
    });

    return {
        app,
        window,
        $: window.jQuery,
        script,
        openai,
        power_user,
        eventSource,
        event_types,
        ensureDrawerHydrated,
        isDrawerHydrated,
        getStringHash,
        accountStorage,
    };
}

test('reverse_proxy survives APP_READY boot + lazy hydration, Save/Delete Proxy buttons work, and explicit None clears it', async () => {
    let onStatusSeen = null;
    const savedProxyUrl = 'https://proxy.example.invalid/v1';
    const savedProxyPassword = 'proxy-password-123';
    const workProxyUrl = 'https://work.proxy.invalid/v1';

    const { $, openai, ensureDrawerHydrated, isDrawerHydrated, getStringHash, accountStorage } = await bootApp({
        mutateSettings(settings) {
            settings.oai_settings.chat_completion_source = 'openai';
            settings.oai_settings.reverse_proxy = savedProxyUrl;
            settings.oai_settings.proxy_password = savedProxyPassword;
            settings.oai_settings.bypass_status_check = true;
            settings.proxies = [{ name: 'None', url: '', password: '' }];
            settings.selected_proxy = { name: 'None', url: '', password: '' };
        },
        async onInvoke(command, args, options, fallback) {
            if (command === 'get_chat_completions_status') {
                const dto = structuredClone(args?.dto ?? {});
                onStatusSeen?.(dto);
                return { bypass: Boolean(dto.bypass_status_check), data: [{ id: 'gpt-4o' }] };
            }
            if (command === 'secret_handle' && args?.request?.action === 'read_state') {
                return {
                    api_key_openai: [{ id: 'oai-1', label: 'test', value: 'sk-test', active: true }],
                };
            }
            return fallback(command, args, options);
        },
    });

    // Skip proxy confirmation popups for the test URLs.
    accountStorage.setItem(`Proxy_SkipConfirm_${getStringHash(savedProxyUrl)}`, 'true');
    accountStorage.setItem(`Proxy_SkipConfirm_${getStringHash(workProxyUrl)}`, 'true');

    // 1. Direct reverse_proxy + proxy_password must survive APP_READY when selected_proxy is empty 'None'.
    expect(openai.oai_settings.reverse_proxy).toBe(savedProxyUrl);
    expect(openai.oai_settings.proxy_password).toBe(savedProxyPassword);
    expect(isDrawerHydrated('rm_api_block')).toBe(false);

    // 2. Lazy hydration of #rm_api_block must populate inputs and keep reverse_proxy intact.
    await ensureDrawerHydrated('rm_api_block');
    expect(openai.oai_settings.reverse_proxy).toBe(savedProxyUrl);
    expect($('#openai_reverse_proxy').val()).toBe(savedProxyUrl);
    expect($('#openai_proxy_access_key').val()).toBe(savedProxyPassword);
    expect($('#openai_proxy_preset').val()).toBe('None');
    expect($('.reverse_proxy_warning').css('display')).not.toBe('none');

    // 3. #save_proxy works after lazy hydration.
    $('#openai_reverse_proxy_name').val('WorkProxy');
    $('#openai_reverse_proxy').val(workProxyUrl);
    $('#openai_proxy_access_key').val('work-secret');
    $('#save_proxy').trigger('click');

    expect(openai.proxies.some(p => p.name === 'WorkProxy' && p.url === workProxyUrl && p.password === 'work-secret')).toBe(true);
    expect(openai.selected_proxy.name).toBe('WorkProxy');
    expect(openai.oai_settings.reverse_proxy).toBe(workProxyUrl);
    expect($('#openai_proxy_preset').val()).toBe('WorkProxy');
    expect($('#openai_proxy_preset option').toArray().filter(opt => opt.value === 'WorkProxy')).toHaveLength(1);

    // 4. Explicitly selecting 'None' from #openai_proxy_preset MUST still clear reverse_proxy.
    $('#openai_proxy_preset').val('None').trigger('change');
    expect(openai.selected_proxy.name).toBe('None');
    expect(openai.oai_settings.reverse_proxy).toBe('');
    expect(openai.oai_settings.proxy_password).toBe('');
    expect($('#openai_reverse_proxy').val()).toBe('');
    expect($('#openai_proxy_access_key').val()).toBe('');

    // 5. #delete_proxy works after lazy hydration.
    $('#openai_proxy_preset').val('WorkProxy').trigger('change');
    expect(openai.oai_settings.reverse_proxy).toBe(workProxyUrl);
    $('#delete_proxy').trigger('click');

    expect(openai.proxies.some(p => p.name === 'WorkProxy')).toBe(false);
    expect($('#openai_proxy_preset option[value="WorkProxy"]')).toHaveLength(0);
    expect(openai.selected_proxy.name).toBe('None');
    expect(openai.oai_settings.reverse_proxy).toBe('');

    // 6. getStatusOpen forwards bypass_status_check based on OpenAI checkbox.
    const nextStatusPayload = () => new Promise(resolve => {
        onStatusSeen = (dto) => {
            onStatusSeen = null;
            resolve(dto);
        };
    });

    const bypassTrueSeen = nextStatusPayload();
    $('#openai_bypass_status_check').prop('checked', true).trigger('input');
    const bypassTruePayload = await bypassTrueSeen;
    expect(bypassTruePayload.chat_completion_source).toBe('openai');
    expect(bypassTruePayload.bypass_status_check).toBe(true);

    const bypassFalseSeen = nextStatusPayload();
    $('#openai_bypass_status_check').prop('checked', false).trigger('input');
    const bypassFalsePayload = await bypassFalseSeen;
    expect(bypassFalsePayload.chat_completion_source).toBe('openai');
    expect(bypassFalsePayload.bypass_status_check).toBe(false);
});

test('clicking #send_but normalizes dirty extension_prompts & reasoningMaxAdditions, passes live limits, and toasts CommandError rejections', async () => {
    const capturedDtos = [];
    let compileError = null;

    const { window, $, script, openai, power_user } = await bootApp({
        async onInvoke(command, args, options, fallback) {
            if (command === 'compile_chat_context') {
                capturedDtos.push(structuredClone(args?.dto ?? {}));
                if (compileError) {
                    throw compileError;
                }
            }
            return fallback(command, args, options);
        },
    });

    const toastrErrors = [];
    const prevToastrError = window.toastr.error;
    window.toastr.error = (...args) => {
        toastrErrors.push(args);
    };

    const unexpectedRejections = [];
    const onUnhandledRejection = (event) => {
        unexpectedRejections.push(event.reason);
    };
    window.addEventListener('unhandledrejection', onUnhandledRejection);

    const prevMaxContext = openai.oai_settings.openai_max_context;
    const prevMaxTokens = openai.oai_settings.openai_max_tokens;
    const prevReasoningMaxAdditions = power_user.reasoning.max_additions;
    try {
        script.setOnlineStatus('connected');
        openai.oai_settings.openai_max_context = 65536;
        openai.oai_settings.openai_max_tokens = 2048;

        // Dirty third-party extension prompts that would previously fail Rust ExtensionPromptDto deserialization.
        script.extension_prompts['third_party_dirty'] = {
            identifier: 'third_party_dirty',
            value: 'Dirty prompt payload',
            position: undefined,
            depth: '4',
            role: null,
            scan: 1,
        };
        script.extension_prompts['third_party_clamped'] = {
            identifier: 'third_party_clamped',
            value: 'Clamped prompt payload',
            position: '2',
            depth: -3,
            role: 999,
            scan: 0,
        };

        // 1. Negative reasoning.max_additions (-1) + Rust CommandError rejection surfaced via toastr.error.
        power_user.reasoning.max_additions = -1;
        compileError = { BadRequest: 'context_compiler.invalid_preset_document: bad field' };
        capturedDtos.length = 0;
        toastrErrors.length = 0;

        $('#send_textarea').val('Hello from send button');
        const clickEvent = $.Event('click');
        $('#send_but').trigger(clickEvent);
        await expect(clickEvent.result).rejects.toEqual(compileError);

        expect(capturedDtos).toHaveLength(1);
        expect(capturedDtos[0].maxContext).toBe(65536);
        expect(capturedDtos[0].maxResponseTokens).toBe(2048);
        expect(capturedDtos[0].reasoningMaxAdditions).toBeNull();
        expect(capturedDtos[0].extensionPrompts).toEqual(
            expect.arrayContaining([
                {
                    identifier: 'third_party_dirty',
                    value: 'Dirty prompt payload',
                    position: 0,
                    depth: 4,
                    role: 0,
                    scan: true,
                },
                {
                    identifier: 'third_party_clamped',
                    value: 'Clamped prompt payload',
                    position: 2,
                    depth: 0,
                    role: 255,
                    scan: false,
                },
            ]),
        );

        expect(toastrErrors).toHaveLength(1);
        expect(toastrErrors[0][0]).toContain('context_compiler.invalid_preset_document: bad field');
        expect(toastrErrors[0][1]).toBe('Generation Failed');
        expect(unexpectedRejections).toEqual([]);

        // 2. Empty string reasoning.max_additions ("") must also normalize to null (not 0),
        //    and a Cancelled CommandError must NOT show an error toast.
        power_user.reasoning.max_additions = '';
        compileError = { Cancelled: 'Generation cancelled by user' };
        capturedDtos.length = 0;
        toastrErrors.length = 0;

        $('#send_textarea').val('Cancelled turn');
        await expect(script.sendTextareaMessage()).rejects.toEqual(compileError);

        expect(capturedDtos).toHaveLength(1);
        expect(capturedDtos[0].reasoningMaxAdditions).toBeNull();
        expect(toastrErrors).toHaveLength(0);
        expect(unexpectedRejections).toEqual([]);
    } finally {
        delete script.extension_prompts['third_party_dirty'];
        delete script.extension_prompts['third_party_clamped'];
        openai.oai_settings.openai_max_context = prevMaxContext;
        openai.oai_settings.openai_max_tokens = prevMaxTokens;
        power_user.reasoning.max_additions = prevReasoningMaxAdditions;
        window.toastr.error = prevToastrError;
        window.removeEventListener('unhandledrejection', onUnhandledRejection);
    }
});

test('same-name preset import only replaces the revision confirmed by the user', async () => {
    const name = 'Import_3.0_test';
    let revision = 2;
    let stored = { name, temperature: 0.5, extensions: { old: true } };
    const attempts = [];
    const { $, app, openai, window, ensureDrawerHydrated } = await bootApp({
        mutateSettings(settings, payload) {
            settings.oai_settings.preset_settings_openai = name;
            payload.openai_setting_names = [name];
            payload.openai_settings = [JSON.stringify(stored)];
            payload.preset_revisions = { openai: { [name]: 1 } };
        },
        async onInvoke(command, args, options, fallback) {
            if (command === 'get_preset_revision') {
                expect(args).toMatchObject({ name, apiId: 'openai' });
                return revision;
            }
            if (command !== 'save_preset') return fallback(command, args, options);
            attempts.push(args.dto.expected_revision);
            if (args.dto.expected_revision !== revision) {
                throw { Conflict: `Preset revision conflict: current revision ${revision}` };
            }
            stored = JSON.parse(args.dto.preset_json);
            return { name, revision: ++revision };
        },
    });
    await ensureDrawerHydrated('left-nav-panel');
    const { Popup, POPUP_RESULT } = await app.load('scripts/popup.js');
    const { getPresetRevision } = await app.load('scripts/util/preset-revision-store.js');
    const confirmations = [];
    let conflicts = 0;
    let confirm = () => POPUP_RESULT.NEGATIVE;
    const show = Popup.prototype.show;
    const resolveConflict = Popup.show.confirm;
    Popup.prototype.show = async function () {
        confirmations.push(this.content.textContent);
        return confirm();
    };
    Popup.show.confirm = async () => { conflicts++; return POPUP_RESULT.NEGATIVE; };
    const importFile = async (temperature) => {
        const input = $('#openai_preset_import_file');
        const file = new window.File([JSON.stringify({ name, temperature })], name + '.json');
        Object.defineProperty(input[0], 'files', { configurable: true, value: [file] });
        await input.triggerHandler('input');
    };
    try {
        await importFile(0.7);
        expect(confirmations[0]).toContain(name);
        expect(attempts).toEqual([]);
        expect(getPresetRevision('openai', name)).toBe(1);

        confirm = () => POPUP_RESULT.AFFIRMATIVE;
        await importFile(0.8);
        expect(attempts).toEqual([2]);
        expect(conflicts).toBe(0);
        await openai.getPresetApplicationPromise();
        expect(getPresetRevision('openai', name)).toBe(3);
        expect(stored.temperature).toBe(0.8);
        expect(openai.openai_settings[openai.openai_setting_names[name]].extensions?.old).not.toBe(true);

        confirm = () => {
            stored = { name, temperature: 1.2 };
            revision++;
            return POPUP_RESULT.AFFIRMATIVE;
        };
        await importFile(0.9);
        expect(confirmations).toHaveLength(3);
        expect(confirmations[2]).not.toBe(confirmations[0]);
        expect(conflicts).toBe(1);
        expect(attempts).toEqual([2, 3]);
        expect(stored.temperature).toBe(1.2);
        expect(getPresetRevision('openai', name)).toBe(3);
    } finally {
        Popup.prototype.show = show;
        Popup.show.confirm = resolveConflict;
    }
});

test('renaming an imported preset into a plugin-deleted name preserves the imported data and guards against recreation', async () => {
    const oldName = 'Series_3.0_3_1';
    const rows = new Map([[oldName, { revision: 7, preset: { temperature: 0.2 } }]]);
    let watermark = 7;
    const attempts = [];
    const { $, app, openai, window, ensureDrawerHydrated } = await bootApp({
        mutateSettings(settings, payload) {
            settings.oai_settings.preset_settings_openai = oldName;
            payload.openai_setting_names = [oldName];
            payload.openai_settings = [JSON.stringify(rows.get(oldName).preset)];
            payload.preset_revisions = { openai: { [oldName]: 7 } };
        },
        async onInvoke(command, args, options, fallback) {
            if (command === 'get_preset_revision') return rows.get(args.name)?.revision ?? null;
            if (command === 'delete_preset') {
                rows.delete(args.dto.name);
                return null;
            }
            if (command === 'retarget_skill_scope' || args?.request?.action === 'retarget_preset_refs') return [];
            if (command !== 'save_preset') return fallback(command, args, options);
            const { name, preset_json, expected_revision } = args.dto;
            attempts.push([name, expected_revision]);
            const current = rows.get(name)?.revision ?? 0;
            if (expected_revision !== undefined && expected_revision !== current) {
                throw { Conflict: `Preset revision conflict: expected revision ${expected_revision}, current revision ${current}` };
            }
            const revision = ++watermark;
            rows.set(name, { preset: JSON.parse(preset_json), revision });
            return { name, revision };
        },
    });
    await ensureDrawerHydrated('left-nav-panel');
    const { Popup, POPUP_RESULT } = await app.load('scripts/popup.js');
    const { getPresetManager } = await app.load('scripts/preset-manager.js');
    const pm = getPresetManager('openai');
    const imported = { temperature: 0.8, extensions: { tavern_helper: { variables: { marker: 'new' } } } };
    const input = $('#openai_preset_import_file');
    Object.defineProperty(input[0], 'files', { configurable: true, value: [new window.File([JSON.stringify(imported)], '_.json')] });
    await input.triggerHandler('input');
    await openai.getPresetApplicationPromise();
    await pm.selectPreset(pm.findPreset(oldName));
    // A plugin owns the selector and uses the compatibility route, not pm.deletePreset().
    $('#settings_preset_openai option:selected').remove();
    delete openai.openai_setting_names[oldName];
    await pm.selectPreset(pm.findPreset('_'));
    const deleted = await window.fetch('/api/presets/delete', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ apiId: 'openai', name: oldName }),
    });
    expect(deleted.ok).toBe(true);
    expect(rows.has(oldName)).toBe(false);
    expect(pm.getTrackedPresetRevision(oldName)).toBe(0);
    expect(pm.getTrackedPresetRevision('_')).toBe(8);
    const original = Popup.show.confirm;
    Popup.show.confirm = async () => POPUP_RESULT.NEGATIVE;
    try {
        rows.set(oldName, { revision: ++watermark, preset: { temperature: 1.1 } });
        await expect(pm.renamePreset(oldName)).rejects.toMatchObject({ status: 409, expectedRevision: 0 });
        expect(rows.get(oldName).preset.temperature).toBe(1.1);
        expect(rows.has('_')).toBe(true);
        rows.delete(oldName);
        await pm.renamePreset(oldName);
        await openai.getPresetApplicationPromise();
        expect(attempts).toEqual([['_', 0], [oldName, 0], [oldName, 0]]);
        expect(rows.get(oldName).preset).toMatchObject(imported);
        expect(rows.has('_')).toBe(false);
        expect(pm.getSelectedPresetName()).toBe(oldName);
    } finally {
        Popup.show.confirm = original;
    }
});

test('stale preset_settings_openai reconciles on boot and PresetManager rename/delete keeps active OpenAI preset in sync', async () => {
    const capturedDtos = [];
    const savedPresets = [];
    const deletedPresets = [];

    const { $, app, script, openai, ensureDrawerHydrated, isDrawerHydrated } = await bootApp({
        mutateSettings(settings, payload) {
            // Simulate a synced/stale active preset `_Gemini_4CN` that no longer exists in SQLite presets.
            settings.oai_settings.preset_settings_openai = '_Gemini_4CN';
            payload.openai_setting_names = ['_Gemini_NC_', 'Default'];
            payload.openai_settings = [
                JSON.stringify({ name: '_Gemini_NC_', temperature: 1 }),
                JSON.stringify({ name: 'Default', temperature: 1 }),
            ];
        },
        async onInvoke(command, args, options, fallback) {
            if (command === 'compile_chat_context') {
                capturedDtos.push(structuredClone(args?.dto ?? {}));
                throw { Cancelled: 'stop after compile capture' };
            }
            if (command === 'save_preset') {
                savedPresets.push(args?.dto?.name);
                return { name: args?.dto?.name, revision: savedPresets.length + 10 };
            }
            if (command === 'delete_preset') {
                deletedPresets.push(args?.dto?.name);
                return null;
            }
            return fallback(command, args, options);
        },
    });

    const { getPresetManager } = await app.load('scripts/preset-manager.js');
    const pm = getPresetManager('openai');

    // 1. Before lazy hydration, stale `_Gemini_4CN` must already reconcile to `Default`.
    expect(isDrawerHydrated('left-nav-panel')).toBe(false);
    expect(openai.oai_settings.preset_settings_openai).toBe('Default');
    expect(pm.getSelectedPresetName()).toBe('Default');

    // 2. Sending uses the reconciled preset name (`Default`), never stale `_Gemini_4CN`.
    script.setOnlineStatus('connected');
    $('#send_textarea').val('Check reconciled preset');
    await expect(script.sendTextareaMessage()).rejects.toEqual({ Cancelled: 'stop after compile capture' });
    expect(capturedDtos).toHaveLength(1);
    expect(capturedDtos[0].presetName).toBe('Default');

    // 3. Unhydrated updateList + deletePreset must keep oai_settings.preset_settings_openai synchronized.
    pm.updateList('_Temp_Unhydrated_', { name: '_Temp_Unhydrated_', temperature: 0.9 });
    expect(openai.oai_settings.preset_settings_openai).toBe('_Temp_Unhydrated_');
    await pm.deletePreset('_Temp_Unhydrated_');
    expect(deletedPresets).toContain('_Temp_Unhydrated_');
    expect(openai.oai_settings.preset_settings_openai).not.toBe('_Temp_Unhydrated_');
    expect(Object.prototype.hasOwnProperty.call(openai.openai_setting_names, openai.oai_settings.preset_settings_openai)).toBe(true);

    // 4. Hydrating #left-nav-panel selects the matching preset option and deleting by explicit name switches cleanly.
    await ensureDrawerHydrated('left-nav-panel');
    expect($('#settings_preset_openai option:selected').text()).toBe(openai.oai_settings.preset_settings_openai);

    pm.updateList('_Temp_Hydrated_', { name: '_Temp_Hydrated_', temperature: 0.8 });
    expect($('#settings_preset_openai option:selected').text()).toBe('_Temp_Hydrated_');
    expect(openai.oai_settings.preset_settings_openai).toBe('_Temp_Hydrated_');

    await pm.deletePreset('_Temp_Hydrated_');
    expect(deletedPresets).toContain('_Temp_Hydrated_');
    expect(openai.oai_settings.preset_settings_openai).not.toBe('_Temp_Hydrated_');
    expect($('#settings_preset_openai option:selected').text()).toBe(openai.oai_settings.preset_settings_openai);

    // 5. Deleting all remaining presets leaves 0 <option> elements in the connected <select>;
    //    subsequent updateList() must still append and select the new <option> in the live dropdown.
    const remainingNames = Object.keys(openai.openai_setting_names);
    for (const remaining of remainingNames) {
        await pm.deletePreset(remaining);
    }
    expect($('#settings_preset_openai option').length).toBe(0);
    pm.updateList('_Recovered_After_Empty_', { name: '_Recovered_After_Empty_', temperature: 0.7 });
    expect($('#settings_preset_openai option').length).toBe(1);
    expect($('#settings_preset_openai option:selected').text()).toBe('_Recovered_After_Empty_');
    expect(openai.oai_settings.preset_settings_openai).toBe('_Recovered_After_Empty_');
});

test('classic chat follows late theme and card reflows but releases the reader before media settles', async () => {
    const { app, window, script, power_user } = await bootApp({ classicChat: true });
    await app.waitUntilComplete();
    power_user.auto_scroll_chat_to_bottom = true;
    power_user.waifuMode = false;
    const root = window.document.getElementById('chat');
    root.style.cssText = 'height: 300px; max-height: 300px; overflow: auto; scroll-behavior: smooth;';
    const settle = () => new Promise(resolve => window.requestAnimationFrame(() => window.requestAnimationFrame(resolve)));
    script.resetChatSurfaceView({ includeAuxiliary: true });
    script.chat.length = 0;
    script.chat.push({ name: 'Alice', mes: 'Late embed', is_user: false, is_system: false, extra: {} });
    await script.printMessages();
    const embed = window.document.createElement('div');
    root.querySelector('.mes_text').append(embed);
    for (const height of [900, 1400, 740, 1200]) {
        embed.style.height = height + 'px';
        await settle();
        expect(root.scrollTop).toBeGreaterThan(300);
        expect(Math.abs(root.scrollHeight - root.clientHeight - root.scrollTop)).toBeLessThan(2);
    }
    const video = window.document.createElement('video');
    embed.append(video);
    script.scrollOnMediaLoad();
    root.dispatchEvent(new window.WheelEvent('wheel', { deltaY: -300, bubbles: true }));
    root.scrollTo({ top: 125, behavior: 'instant' });
    await settle();
    const reading = root.scrollTop;
    video.dispatchEvent(new window.Event('error'));
    embed.style.height = '1650px';
    await settle();
    expect(Math.abs(root.scrollTop - reading)).toBeLessThan(2);
});

test('Waifu opening alignment survives its own scroll event until media settles', async () => {
    const { app, window, script, power_user } = await bootApp({ classicChat: true });
    await app.waitUntilComplete();
    power_user.auto_scroll_chat_to_bottom = true;
    power_user.waifuMode = true;
    script.resetChatSurfaceView({ includeAuxiliary: true });
    const root = window.document.getElementById('chat');
    root.style.cssText = 'height: 250px; display: block; position: relative; overflow: auto; overflow-anchor: none;';
    root.innerHTML = '<div class="mes_block" style="height:600px"><video></video></div><div class="mes last_mes" style="height:500px"></div>';
    const settle = () => new Promise(resolve => window.requestAnimationFrame(() => window.requestAnimationFrame(resolve)));
    script.scrollOnMediaLoad();
    script.scrollChatToBottom();
    await settle();
    const initialTop = root.scrollTop;
    expect(initialTop).toBeGreaterThan(0);
    root.firstElementChild.style.height = '850px';
    root.querySelector('video').dispatchEvent(new window.Event('loadeddata'));
    await settle();
    expect(Math.abs(root.scrollTop - initialTop - 250)).toBeLessThan(2);
});

test('streaming scrollChatToBottom cancels queued rAF and yields immediately on upward wheel, touch swipe, or <5px upward scroll', async () => {
    const { app, window, script, power_user } = await bootApp();
    // Finish startup work before measuring the synthetic chat, not during the gesture.
    await app.waitUntilComplete();
    const chat = window.document.getElementById('chat');
    const prevAutoScroll = power_user.auto_scroll_chat_to_bottom;
    const prevWaifuMode = power_user.waifuMode;
    const prevCssText = chat.style.cssText;
    const filler = window.document.createElement('div');
    filler.style.cssText = 'flex: 0 0 auto; height: 2400px;';
    chat.appendChild(filler);
    chat.style.cssText = 'height: 400px; max-height: 400px; overflow-y: scroll;';

    const nextFrame = () => new Promise(resolve => window.requestAnimationFrame(() => resolve()));
    const dispatchTouch = (type, clientY, activeCount) => {
        const event = new window.Event(type, { bubbles: true, cancelable: true });
        Object.defineProperty(event, 'touches', {
            value: activeCount > 0 ? [{ clientY }] : [],
        });
        chat.dispatchEvent(event);
    };

    try {
        power_user.auto_scroll_chat_to_bottom = true;
        power_user.waifuMode = false;

        // Start parked at the bottom.
        chat.scrollTop = chat.scrollHeight - chat.clientHeight;
        chat.dispatchEvent(new window.Event('scroll'));
        await nextFrame();
        const bottom = chat.scrollTop;
        expect(bottom).toBeGreaterThan(500);

        // 1. Streaming schedules waitForFrame scroll, then user scrolls up by just 3px (<5px threshold)
        //    before rAF runs: queued frame must be cancelled and must NOT snap back to bottom.
        script.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
        const slightUp = bottom - 3;
        chat.scrollTop = slightUp;
        chat.dispatchEvent(new window.Event('scroll'));
        await nextFrame();
        await nextFrame();
        expect(Math.abs(chat.scrollTop - slightUp)).toBeLessThan(2);

        // Further streaming scrollChatToBottom calls must stay locked while user is scrolled up.
        filler.style.height = '2800px';
        script.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
        await nextFrame();
        expect(Math.abs(chat.scrollTop - slightUp)).toBeLessThan(2);

        // 2. User scrolls back down to bottom -> streaming auto-scroll resumes cleanly.
        chat.scrollTop = chat.scrollHeight - chat.clientHeight;
        chat.dispatchEvent(new window.Event('scroll'));
        filler.style.height = '3100px';
        script.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
        await nextFrame();
        expect(Math.abs((chat.scrollHeight - chat.clientHeight) - chat.scrollTop)).toBeLessThan(5);

        // 3. Upward wheel cancels queued streaming rAF even before scrollTop moves.
        const beforeWheel = chat.scrollTop;
        filler.style.height = '3400px';
        script.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
        chat.dispatchEvent(new window.WheelEvent('wheel', { deltaY: -40, bubbles: true, cancelable: true }));
        await nextFrame();
        expect(Math.abs(chat.scrollTop - beforeWheel)).toBeLessThan(2);

        // Wheel down at bottom resumes auto-scroll once back at bottom.
        chat.scrollTop = chat.scrollHeight - chat.clientHeight;
        chat.dispatchEvent(new window.Event('scroll'));
        chat.dispatchEvent(new window.WheelEvent('wheel', { deltaY: 40, bubbles: true, cancelable: true }));
        filler.style.height = '3700px';
        script.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
        await nextFrame();
        expect(Math.abs((chat.scrollHeight - chat.clientHeight) - chat.scrollTop)).toBeLessThan(5);

        // 4. Touch hold and downward finger drag (scrolling up) prevent streaming snap-back.
        const beforeTouch = chat.scrollTop;
        dispatchTouch('touchstart', 300, 1);
        filler.style.height = '4000px';
        script.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
        await nextFrame();
        expect(Math.abs(chat.scrollTop - beforeTouch)).toBeLessThan(2);

        dispatchTouch('touchmove', 325, 1);
        dispatchTouch('touchend', 325, 0);
        filler.style.height = '4300px';
        script.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
        await nextFrame();
        expect(Math.abs(chat.scrollTop - beforeTouch)).toBeLessThan(2);
    } finally {
        filler.remove();
        chat.style.cssText = prevCssText;
        power_user.auto_scroll_chat_to_bottom = prevAutoScroll;
        power_user.waifuMode = prevWaifuMode;
    }
});
