import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

function waitForEvent(eventSource, eventName, predicate = () => true) {
    return new Promise((resolve) => {
        const handler = (payload) => {
            if (!predicate(payload)) return;
            eventSource.removeListener(eventName, handler);
            resolve(payload);
        };
        eventSource.on(eventName, handler);
    });
}

async function bootOpenAI(overrides, { presets = [], secrets = {}, onStatusRequest } = {}) {
    const app = await createFrontend();
    const { window, load, startHost } = app;
    await startHost();
    const originalFetch = window.fetch.bind(window);
    window.fetch = async (url, options) => {
        const href = String(url);
        if (href.startsWith('/api/secrets/read')) {
            return window.Response.json(secrets);
        }
        if (href.startsWith('/api/backends/chat-completions/status')) {
            const body = options?.body ? JSON.parse(String(options.body)) : {};
            const payload = onStatusRequest ? await onStatusRequest(body) : { data: [] };
            return window.Response.json(payload);
        }
        return originalFetch(url, options);
    };
    const script = await load('script.js');
    const domHandlers = await load('scripts/dom-handlers.js');
    domHandlers.initDomHandlers();
    const { ensureDrawerHydrated, isDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    const hostAvailability = await load('tauri/main/adapters/st/host-availability.js');
    hostAvailability.chatCompletionSources.install('all');
    const openai = await load('scripts/openai.js');
    openai.initOpenAI();
    script.changeMainAPI('openai');
    const presetNames = ['Default', ...presets.map(p => p.name)];
    const presetBodies = [
        JSON.stringify({}),
        ...presets.map(p => JSON.stringify(p.body)),
    ];
    openai.loadOpenAISettings(
        { openai_setting_names: presetNames, openai_settings: presetBodies },
        { ...openai.oai_settings, preset_settings_openai: 'Default', ...overrides },
    );
    return { app, window, $: window.jQuery, script, openai, ensureDrawerHydrated, isDrawerHydrated };
}

test('hydrating left-nav-panel before rm_api_block applies bounds, unlock/prompt refresh, validation cleanup, and bound presets', async () => {
    const { app, $, script, openai, ensureDrawerHydrated, isDrawerHydrated } = await bootOpenAI(
        {
            chat_completion_source: 'openai',
            openai_model: 'gpt-4o',
            openai_max_context: 128000,
            max_context_unlocked: false,
            function_calling: true,
            bind_preset_to_connection: false,
        },
        {
            presets: [
                { name: 'LongUnlocked', body: { max_context_unlocked: true, openai_max_context: 300000 } },
                {
                    name: 'BoundOpenRouter',
                    body: {
                        chat_completion_source: 'openrouter',
                        openrouter_model: 'google/gemini-2.5-pro',
                        max_context_unlocked: false,
                        openai_max_context: 500000,
                    },
                },
            ],
        },
    );
    try {
        expect(isDrawerHydrated('rm_api_block')).toBe(false);
        await ensureDrawerHydrated('left-nav-panel');

        const range = $('#openai_max_context')[0];
        const counter = $('#openai_max_context_counter')[0];
        expect(range.max).toBe('128000');
        expect(counter.max).toBe('128000');
        expect(range.value).toBe('128000');
        expect(counter.value).toBe('128000');
        expect(counter.validity.valid).toBe(true);
        expect(openai.oai_settings.openai_max_context).toBe(128000);
        expect($('#openai_function_calling_supported').attr('data-cc-toggle')).toBe('true');

        // Trigger a validation overflow error, then confirm unlock clears it without rm_api_block.
        $(counter).val('999999').trigger('change');
        expect(counter.getAttribute('aria-invalid')).toBe('true');
        $('#oai_max_context_unlocked').prop('checked', true).trigger('input');
        expect(isDrawerHydrated('rm_api_block')).toBe(false);
        expect(range.max).toBe('2000000');
        expect(counter.max).toBe('2000000');
        expect(counter.getAttribute('aria-invalid')).toBe(null);

        $('#openai_max_context').val('256000').trigger('input');
        expect(openai.oai_settings.openai_max_context).toBe(256000);

        // Re-locking clamps back to gpt-4o and notifies PromptManager without mutating type to string.
        let renderCount = 0;
        const origRenderDebounced = openai.promptManager.renderDebounced;
        openai.promptManager.activeCharacter = { name: 'Alice' };
        openai.promptManager.renderDebounced = () => { renderCount += 1; };
        try {
            $('#oai_max_context_unlocked').prop('checked', false).trigger('input');
            expect(range.max).toBe('128000');
            expect(openai.oai_settings.openai_max_context).toBe(128000);
            expect(renderCount).toBe(1);
        } finally {
            openai.promptManager.activeCharacter = null;
            openai.promptManager.renderDebounced = origRenderDebounced;
        }

        // Unbound preset unlocking context expands max before applying preset value.
        $('#settings_preset_openai').val('1').trigger('change');
        await openai.getPresetApplicationPromise();
        expect(range.max).toBe('2000000');
        expect(range.value).toBe('300000');
        expect(counter.value).toBe('300000');
        expect(openai.oai_settings.openai_max_context).toBe(300000);

        // Bound preset targeting a dynamic source with an unloaded catalog must not clamp 500000
        // to the 128000 fallback, and must keep slider/counter aligned and valid.
        openai.oai_settings.bind_preset_to_connection = true;
        $('#settings_preset_openai').val('2').trigger('change');
        await openai.getPresetApplicationPromise();
        expect(isDrawerHydrated('rm_api_block')).toBe(false);
        expect(openai.oai_settings.openai_max_context).toBe(500000);
        expect(range.max).toBe('500000');
        expect(counter.max).toBe('500000');
        expect(range.value).toBe('500000');
        expect(counter.value).toBe('500000');
        expect(counter.validity.valid).toBe(true);
        expect($('[data-source="openrouter"]').first().css('display')).not.toBe('none');
    } finally {
        script.cancelPendingSettingsSave();
        app.close();
    }
});

test('hydrating rm_api_block before left-nav-panel preserves finite limits across invalid, missing, and non-Jamba models', async () => {
    let statusGate = Promise.withResolvers();
    let openRouterCatalog = [];
    const { app, $, script, openai, ensureDrawerHydrated, isDrawerHydrated } = await bootOpenAI(
        {
            chat_completion_source: 'claude',
            claude_model: 'claude-sonnet-5',
            openai_max_context: 150000,
            temp_openai: 0.8,
            max_context_unlocked: false,
            openrouter_model: 'vendor/custom-missing',
            ai21_model: 'custom-ai21-model',
        },
        {
            secrets: { api_key_openrouter: [{ id: 'or-1', label: 'test', value: 'sk-test', active: true }] },
            onStatusRequest: async (body) => {
                if (body.chat_completion_source === 'openrouter') {
                    await statusGate.promise;
                    return { data: openRouterCatalog };
                }
                return { data: [] };
            },
        },
    );
    const { eventSource, event_types } = script;
    try {
        expect(isDrawerHydrated('left-nav-panel')).toBe(false);
        const claudeChanged = waitForEvent(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED);
        await ensureDrawerHydrated('rm_api_block');
        await claudeChanged;
        expect(openai.oai_settings.openai_max_context).toBe(150000);
        expect(openai.oai_settings.temp_openai).toBe(0.8);

        // Authoritative smaller static model clamps without reading `Number(undefined)` (`NaN`).
        const gpt4Changed = waitForEvent(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED, (m) => m === 'gpt-4');
        $('#chat_completion_source').val('openai').trigger('change');
        $('#model_openai_select').val('gpt-4').trigger('change');
        await gpt4Changed;
        expect(openai.oai_settings.openai_max_context).toBe(8191);
        expect(Number.isFinite(openai.oai_settings.temp_openai)).toBe(true);

        // Non-empty OpenRouter catalog where current model is missing or has non-numeric
        // context_length must not clamp or produce NaN.
        openai.oai_settings.openai_max_context = 500000;
        openRouterCatalog = [
            { id: 'vendor/bad-limit', name: 'Bad', context_length: 'unknown' },
            { id: 'vendor/other', name: 'Other', context_length: 64000 },
        ];
        statusGate = Promise.withResolvers();
        const orMissingChanged = waitForEvent(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED, (m) => m === 'vendor/custom-missing');
        $('#chat_completion_source').val('openrouter').trigger('change');
        await orMissingChanged;
        expect(openai.oai_settings.openai_max_context).toBe(500000);

        const catalogLoaded = waitForEvent(
            eventSource,
            event_types.CHATCOMPLETION_MODEL_CHANGED,
            () => $('#model_openrouter_select option[value="vendor/bad-limit"]').length > 0,
        );
        statusGate.resolve();
        await catalogLoaded;
        expect(openai.oai_settings.openai_max_context).toBe(500000);

        const orBadChanged = waitForEvent(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED, (m) => m === 'vendor/bad-limit');
        $('#model_openrouter_select').val('vendor/bad-limit').trigger('change');
        await orBadChanged;
        expect(openai.oai_settings.openai_max_context).toBe(500000);

        // Non-Jamba AI21 custom model does not inherit hardcoded 4095 or clamp away 500000.
        const ai21Changed = waitForEvent(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED, (m) => m === 'custom-ai21-model');
        $('#chat_completion_source').val('ai21').trigger('change');
        await ai21Changed;
        expect(openai.oai_settings.openai_max_context).toBe(500000);

        await ensureDrawerHydrated('left-nav-panel');
        const range = $('#openai_max_context')[0];
        const counter = $('#openai_max_context_counter')[0];
        expect(range.max).toBe('500000');
        expect(counter.max).toBe('500000');
        expect(range.value).toBe('500000');
        expect(counter.value).toBe('500000');
        expect(counter.validity.valid).toBe(true);
        expect(openai.oai_settings.openai_max_context).toBe(500000);
    } finally {
        statusGate.resolve();
        script.cancelPendingSettingsSave();
        app.close();
    }
});
