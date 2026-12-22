import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

const { window, load, startHost } = await createFrontend();
const invoke = window.__TAURI_INTERNALS__.invoke;
const capturedDtos = [];
const capturedTextGenDtos = [];
window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
    if (command === 'compile_chat_context') {
        capturedDtos.push(args.dto);
    }
    if (command === 'compile_text_completion_context') {
        capturedTextGenDtos.push(args.dto);
    }
    return invoke(command, args, options);
};

await startHost();
const script = await load('script.js');
const openai = await load('scripts/openai.js');
const { power_user } = await load('scripts/power-user.js');
const { parsePrefillReasoning } = await load('scripts/reasoning.js');
const { initRegisterMacros } = await load('scripts/macros/macro-system.js');
initRegisterMacros();
script.changeMainAPI('openai');

test('parsePrefillReasoning extracts closed and unclosed reasoning blocks', () => {
    power_user.reasoning.prefix = '<think>';
    power_user.reasoning.suffix = '</think>';
    expect(parsePrefillReasoning('<think>Plan the reply'))
        .toEqual({ reasoning: 'Plan the reply', content: '' });
    expect(parsePrefillReasoning('<think>\nPlan\n</think>\n\nMara'))
        .toEqual({ reasoning: 'Plan', content: 'Mara' });
    expect(parsePrefillReasoning('Plain reply')).toBeNull();
});

test('Generate forwards Moonshot continuePrefill, promptBias, and reasoning settings to compile_chat_context', async () => {
    const prevSource = openai.oai_settings.chat_completion_source;
    const prevModel = openai.oai_settings.moonshot_model;
    const prevContinuePrefill = openai.oai_settings.continue_prefill;
    const prevBias = power_user.user_prompt_bias;
    const prevPrefix = power_user.reasoning.prefix;
    const prevSuffix = power_user.reasoning.suffix;
    const prevSeparator = power_user.reasoning.separator;
    const prevAddToPrompts = power_user.reasoning.add_to_prompts;
    const prevMaxAdditions = power_user.reasoning.max_additions;
    try {
        openai.oai_settings.chat_completion_source = 'moonshot';
        openai.oai_settings.moonshot_model = 'kimi-k3';
        openai.oai_settings.continue_prefill = true;
        power_user.user_prompt_bias = '<think>\nPlan';
        power_user.reasoning.prefix = '<think>';
        power_user.reasoning.suffix = '</think>';
        power_user.reasoning.separator = '\n\n';
        power_user.reasoning.add_to_prompts = true;
        power_user.reasoning.max_additions = 2;

        capturedDtos.length = 0;
        await script.Generate('normal', {}, true);
        expect(capturedDtos).toHaveLength(1);
        expect(capturedDtos[0]).toMatchObject({
            generationType: 'normal',
            continueMode: false,
            continuePrefill: true,
            promptBias: '<think>\nPlan',
            promptBiasIsUser: true,
            reasoningPrefix: '<think>',
            reasoningSuffix: '</think>',
            reasoningSeparator: '\n\n',
            reasoningAddToPrompts: true,
            reasoningMaxAdditions: 2,
        });

        capturedDtos.length = 0;
        await script.Generate('continue', {}, true);
        expect(capturedDtos).toHaveLength(1);
        expect(capturedDtos[0]).toMatchObject({
            generationType: 'continue',
            continueMode: true,
            continuePrefill: true,
            promptBias: null,
        });
    } finally {
        openai.oai_settings.chat_completion_source = prevSource;
        openai.oai_settings.moonshot_model = prevModel;
        openai.oai_settings.continue_prefill = prevContinuePrefill;
        power_user.user_prompt_bias = prevBias;
        power_user.reasoning.prefix = prevPrefix;
        power_user.reasoning.suffix = prevSuffix;
        power_user.reasoning.separator = prevSeparator;
        power_user.reasoning.add_to_prompts = prevAddToPrompts;
        power_user.reasoning.max_additions = prevMaxAdditions;
    }
});

test('Generate routes Text Completion through compile_text_completion_context and forwards Rust stopStrings', async () => {
    const prevApi = script.main_api;
    const prevCustomStops = power_user.custom_stopping_strings;
    try {
        script.changeMainAPI('textgenerationwebui');
        power_user.custom_stopping_strings = JSON.stringify(['<|eot_id|>']);
        capturedTextGenDtos.length = 0;

        const { generateData } = await script.Generate('normal', {}, true);
        expect(capturedTextGenDtos).toHaveLength(1);
        expect(capturedTextGenDtos[0]).toMatchObject({
            generationType: 'normal',
            readOnlyPreview: true,
            customStoppingStrings: ['<|eot_id|>'],
        });
        expect(generateData.stopping_strings).toContain('<|eot_id|>');
        expect(generateData.stop).toContain('<|eot_id|>');
    } finally {
        script.changeMainAPI(prevApi);
        power_user.custom_stopping_strings = prevCustomStops;
    }
});
