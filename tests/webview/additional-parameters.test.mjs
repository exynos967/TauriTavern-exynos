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
    expect(() => openai.tryParseStreamingError(response, JSON.stringify({
        type: 'message_start', message: { id: 'msg_1', role: 'assistant', content: [] },
    }), { quiet: true })).not.toThrow();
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
