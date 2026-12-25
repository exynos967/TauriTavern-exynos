import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend, frontendText } from '../helpers/frontend.mjs';

test('extractMessageFromData handles Cohere Command A+ thinking blocks, tool_plan fallback, and non-array message.content safely', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    const { extractMessageFromData } = await load('script.js');

    // Leading thinking block is skipped to extract the text block.
    expect(
        extractMessageFromData({
            message: {
                content: [
                    { type: 'thinking', text: 'internal chain of thought' },
                    { type: 'text', text: 'Visible Command A+ reply' },
                ],
            },
        }, 'openai'),
    ).toBe('Visible Command A+ reply');

    // Falls back to tool_plan when no text part exists.
    expect(
        extractMessageFromData({
            message: {
                content: [{ type: 'thinking', text: 'planning tool call' }],
                tool_plan: 'Call weather_lookup next',
            },
        }, 'openai'),
    ).toBe('Call weather_lookup next');

    // Empty fallback when neither text part nor tool_plan is present.
    expect(
        extractMessageFromData({
            message: {
                content: [{ type: 'thinking', text: 'only thinking' }],
            },
        }, 'openai'),
    ).toBe('');

    // Non-array string message.content returns the string without throwing TypeError.
    expect(
        extractMessageFromData({
            message: {
                content: 'Plain string message content',
            },
        }, 'openai'),
    ).toBe('Plain string message content');

    // Other non-array shapes (object / number) never throw TypeError and fall back cleanly.
    expect(
        extractMessageFromData({
            message: {
                content: { unexpected: true },
                tool_plan: 'Fallback after object content',
            },
        }, 'openai'),
    ).toBe('Fallback after object content');
    expect(
        extractMessageFromData({
            message: {
                content: 42,
            },
        }, 'openai'),
    ).toBe('');
});

function waitForModelChange(eventSource, eventName, expectedModel) {
    return new Promise((resolve) => {
        const handler = (model) => {
            if (model !== expectedModel) return;
            eventSource.removeListener(eventName, handler);
            resolve(model);
        };
        eventSource.on(eventName, handler);
    });
}

test('upstream models enforce context limits and image/video/audio media inlining matrices', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    const script = await load('script.js');
    const domHandlers = await load('scripts/dom-handlers.js');
    domHandlers.initDomHandlers();
    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    const hostAvailability = await load('tauri/main/adapters/st/host-availability.js');
    hostAvailability.chatCompletionSources.install('all');
    const openai = await load('scripts/openai.js');
    openai.initOpenAI();
    script.changeMainAPI('openai');
    openai.loadOpenAISettings(
        { openai_setting_names: ['Default'], openai_settings: [JSON.stringify({})] },
        {
            ...openai.oai_settings,
            preset_settings_openai: 'Default',
            max_context_unlocked: false,
            openai_max_context: 1000000,
        },
    );

    try {
        await ensureDrawerHydrated('left-nav-panel');
        await ensureDrawerHydrated('rm_api_block');
        const $ = window.jQuery;
        const { eventSource, event_types } = script;

        // Context limit: gemini-helium -> 1_000_000 (Google AI Studio & Vertex AI)
        const googleChanged = waitForModelChange(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED, 'gemini-helium');
        $('#chat_completion_source').val('makersuite').trigger('change');
        $('#model_google_select').val('gemini-helium').trigger('change');
        await googleChanged;
        expect($('#openai_max_context')[0].max).toBe('1000000');

        const vertexChanged = waitForModelChange(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED, 'gemini-helium');
        $('#chat_completion_source').val('vertexai').trigger('change');
        $('#model_vertexai_select').val('gemini-helium').trigger('change');
        await vertexChanged;
        expect($('#openai_max_context')[0].max).toBe('1000000');

        // Context limit: command-a-plus-05-2026 -> 128_000 vs command-a-03-2025 -> 256_000
        const coherePlusChanged = waitForModelChange(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED, 'command-a-plus-05-2026');
        $('#chat_completion_source').val('cohere').trigger('change');
        $('#model_cohere_select').val('command-a-plus-05-2026').trigger('change');
        await coherePlusChanged;
        expect($('#openai_max_context')[0].max).toBe('128000');

        const cohereOldChanged = waitForModelChange(eventSource, event_types.CHATCOMPLETION_MODEL_CHANGED, 'command-a-03-2025');
        $('#model_cohere_select').val('command-a-03-2025').trigger('change');
        await cohereOldChanged;
        expect($('#openai_max_context')[0].max).toBe('256000');

        // Media inlining matrix across all 5 upstream models + negative cases.
        const baseSettings = { ...openai.oai_settings, media_inlining: true };
        const cases = [
            {
                label: 'cohere command-a-plus-05-2026',
                settings: { ...baseSettings, chat_completion_source: 'cohere', cohere_model: 'command-a-plus-05-2026' },
                image: true, video: false, audio: false,
            },
            {
                label: 'makersuite gemini-helium',
                settings: { ...baseSettings, chat_completion_source: 'makersuite', google_model: 'gemini-helium' },
                image: true, video: true, audio: true,
            },
            {
                label: 'vertexai gemini-helium',
                settings: { ...baseSettings, chat_completion_source: 'vertexai', vertexai_model: 'gemini-helium' },
                image: true, video: true, audio: true,
            },
            {
                label: 'minimax MiniMax-M4',
                settings: { ...baseSettings, chat_completion_source: 'minimax', minimax_model: 'MiniMax-M4' },
                image: true, video: true, audio: false,
            },
            {
                label: 'minimax MiniMax-M4-Highspeed',
                settings: { ...baseSettings, chat_completion_source: 'minimax', minimax_model: 'MiniMax-M4-Highspeed' },
                image: true, video: true, audio: false,
            },
            {
                label: 'openai gpt-6.3-astra',
                settings: { ...baseSettings, chat_completion_source: 'openai', openai_model: 'gpt-6.3-astra' },
                image: true, video: false, audio: true,
            },
            {
                label: 'openai gpt-6.2-astra negative audio',
                settings: { ...baseSettings, chat_completion_source: 'openai', openai_model: 'gpt-6.2-astra' },
                image: true, video: false, audio: false,
            },
            {
                label: 'media_inlining disabled blocks all modalities',
                settings: { ...baseSettings, media_inlining: false, chat_completion_source: 'makersuite', google_model: 'gemini-helium' },
                image: false, video: false, audio: false,
            },
        ];

        for (const c of cases) {
            expect(openai.isImageInliningSupported(c.settings), `${c.label}: image`).toBe(c.image);
            expect(openai.isVideoInliningSupported(c.settings), `${c.label}: video`).toBe(c.video);
            expect(openai.isAudioInliningSupported(c.settings), `${c.label}: audio`).toBe(c.audio);
        }

        // Video inlining capability badge includes Moonshot in its data-source list.
        expect(
            $('#openai_video_inlining_supported').attr('data-source')?.split(','),
        ).toContain('moonshot');
    } finally {
        script.cancelPendingSettingsSave();
    }
});

test('GoogleNativeTtsProvider defaults and api-forms-renderer / caption catalogs include all new upstream models', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();

    // 1. GoogleNativeTtsProvider default model and schema options (load tts/index.js entry first as in production)
    await load('scripts/extensions/tts/index.js');
    const { GoogleNativeTtsProvider } = await load('scripts/extensions/tts/google-native.js');
    const ttsProvider = new GoogleNativeTtsProvider();
    expect(ttsProvider.defaultSettings.model).toBe('gemini-3.8-flash-lite-tts');
    const section = ttsProvider.fieldsSchema.find(entry => entry && typeof entry === 'object' && entry.id === 'google-native-tts-settings');
    const modelField = section?.fields?.find(field => field.key === 'model');
    const ttsModelIds = (modelField?.options ?? []).map(opt => opt[0]);
    expect(ttsModelIds).toContain('gemini-3.8-flash-lite-tts');
    expect(ttsModelIds).toContain('gemini-3.8-flash-tts');

    // 2. api-forms-renderer hydrated rm_api_block catalogs include all 5 new models
    const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    await ensureDrawerHydrated('rm_api_block');
    const optionValues = (selector) => Array.from(
        window.document.querySelectorAll(`${selector} option`),
        opt => opt.getAttribute('value'),
    );
    expect(optionValues('#model_openai_select')).toContain('gpt-6.3-astra');
    expect(optionValues('#model_claude_select')).toContain('claude-opus-5-6');
    expect(optionValues('#model_claude_select')).toContain('claude-sonnet-5-6');
    expect(optionValues('#model_google_select')).toContain('gemini-helium');
    expect(optionValues('#model_vertexai_select')).toContain('gemini-helium');
    expect(optionValues('#model_vertexai_select')).toContain('claude-opus-5-6');
    expect(optionValues('#model_vertexai_select')).toContain('claude-sonnet-5-6');
    expect(optionValues('#model_aws_bedrock_select')).toContain('us.anthropic.claude-opus-5-6');
    expect(optionValues('#model_aws_bedrock_select')).toContain('us.anthropic.claude-sonnet-5-6');
    expect(optionValues('#model_aws_bedrock_select')).toContain('global.anthropic.claude-opus-5-6');
    expect(optionValues('#model_aws_bedrock_select')).toContain('global.anthropic.claude-sonnet-5-6');
    expect(optionValues('#model_cohere_select')).toContain('command-a-plus-05-2026');
    expect(optionValues('#model_minimax_select')).toContain('MiniMax-M4');
    expect(optionValues('#model_minimax_select')).toContain('MiniMax-M4-Highspeed');
    expect(optionValues('#model_moonshot_select')).toContain('kimi-k3.2-flash');

    // 3. Caption extension settings.html exposes the multimodal models under their matching data-type providers
    const captionHtml = await frontendText('scripts/extensions/caption/settings.html');
    const captionDoc = new window.DOMParser().parseFromString(captionHtml, 'text/html');
    const captionOptions = (provider) => Array.from(
        captionDoc.querySelectorAll(`option[data-type="${provider}"]`),
        opt => opt.getAttribute('value'),
    );
    expect(captionOptions('anthropic')).toContain('claude-opus-5-6');
    expect(captionOptions('anthropic')).toContain('claude-sonnet-5-6');
    expect(captionOptions('cohere')).toContain('command-a-plus-05-2026');
    expect(captionOptions('openai')).toContain('gpt-6.3-astra');
    expect(captionOptions('google')).toContain('gemini-helium');
    expect(captionOptions('vertexai')).toContain('gemini-helium');
});
