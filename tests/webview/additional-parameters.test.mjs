import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

const { window, load, startHost } = await createFrontend();

await startHost();
const script = (await load('script.js'));
const openai = (await load('scripts/openai.js'));
const { macros, initRegisterMacros } = (await load('scripts/macros/macro-system.js'));
const { extension_settings } = (await load('scripts/extensions.js'));
const { power_user } = (await load('scripts/power-user.js'));
power_user.experimental_macro_engine = true;
extension_settings.variables = { global: {} };
script.chat_metadata.variables = { phase: 'live', count: '0' };
initRegisterMacros();

test('empty explicit parameter templates do not execute character write macros', () => {
    const settings = openai.normalizeChatCompletionSettingsForPromptAssembly({
        chat_completion_source: 'custom', custom_model: 'test-model',
    });
    const context = macros.captureContext();
    context.character.persona = '{{incvar::emptyReads}}';
    context.variables.local.emptyReads = 0;
    const request = {};
    openai.applyAdditionalParametersToRequest(request, settings, { macroContext: context });
    expect(context.variables.local.emptyReads).toBe(0);
    expect(macros.evaluateWithContext('{{persona}}', context)).toBe('1');
});

test('stream errors propagate provider text without rejecting Claude message events', () => {
    const response = new window.Response('', { status: 200, statusText: 'OK' });
    expect(() => openai.tryParseStreamingError(response, '{"error":"blocked"}', { quiet: true })).toThrow(/blocked/);
    expect(() => openai.tryParseStreamingError(response, '[DONE]', { quiet: true })).not.toThrow();
    expect(() => openai.checkStreamingError(response, { error: 'blocked' }, { quiet: true })).toThrow(/blocked/);
    expect(() => openai.tryParseStreamingError(response, JSON.stringify({
        type: 'message_start', message: { id: 'msg_1', role: 'assistant', content: [] },
    }), { quiet: true })).not.toThrow();
});

test('repeated reasoning respects in-place edits, rule order and dynamic capture macros', async () => {
    const { ReasoningHandler } = await load('scripts/reasoning.js');
    const { regex_placement } = await load('scripts/extensions/regex/engine.js');
    const original = extension_settings.regex;
    const id = script.chat.push({ mes: '', extra: {} }) - 1;
    const variables = script.chat_metadata.variables;
    const handler = new ReasoningHandler();
    const first = {
        id: 'one', findRegex: '/a/g', replaceString: 'b', trimStrings: [],
        placement: [regex_placement.REASONING], substituteRegex: 0,
    };
    const second = { ...first, id: 'two', findRegex: '/b/g', replaceString: 'c' };
    const update = (text = 'a') => {
        handler.updateReasoning(id, text);
        return handler.reasoning;
    };
    try {
        extension_settings.regex = [first, second];
        expect(update()).toBe('c');
        expect(update()).toBe('c');
        second.replaceString = 'd';
        expect(update()).toBe('d');
        extension_settings.regex.reverse();
        expect(update()).toBe('b');
        first.disabled = true;
        expect(update()).toBe('a');
        first.disabled = false;
        variables.streamCounter = '0';
        first.replaceString = '{{incvar::streamCounter}}';
        expect(update()).toBe('1');
        expect(update()).toBe('2');
        first.findRegex = '/(.+)/';
        first.replaceString = '$1';
        expect(update('{{incvar::streamCounter}}')).toBe('3');
        expect(update('{{incvar::streamCounter}}')).toBe('4');
    } finally {
        delete variables.streamCounter;
        script.chat.splice(id, 1);
        extension_settings.regex = original;
    }
});

test('Custom Caption uses its own source bucket and actual model', async () => {
    openai.oai_settings.chat_completion_source = 'claude';
    openai.oai_settings.claude_model = 'chat-model';
    openai.oai_settings.custom_url = 'https://caption.example/v1';
    Object.assign(openai.getAdditionalParametersForSource(openai.oai_settings, 'custom'), {
        include_body: 'model_seen: {{model}}', exclude_body: '[]', include_headers: 'X-Phase: {{getvar::phase}}',
    });
    Object.assign(openai.getAdditionalParametersForSource(openai.oai_settings, 'claude'), {
        include_headers: 'X-Wrong-Bucket: true',
    });
    extension_settings.caption = {
        multimodal_api: 'custom', multimodal_model: 'custom_custom', custom_model: 'caption-model',
    };
    let request;
    const originalInvoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'generate_chat_completion') {
            request = args?.dto;
            return { choices: [{ message: { content: 'A caption.' } }] };
        }
        return originalInvoke(command, args, options);
    };
    try {
        const { getMultimodalCaption } = (await load('scripts/extensions/shared.js'));
        await getMultimodalCaption('data:image/png;base64,AA==', 'Describe it.');
        expect(request.custom_include_body).toBe('model_seen: caption-model');
        expect(request.custom_include_headers).toBe('X-Phase: live');
    } finally {
        window.__TAURI_INTERNALS__.invoke = originalInvoke;
    }
});
