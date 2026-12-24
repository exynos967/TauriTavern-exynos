import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

const { window, load, startHost } = await createFrontend();
const invoke = window.__TAURI_INTERNALS__.invoke;
window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
    if (command === 'agent_profile_handle' && args?.request?.action === 'build_current_model_connection_snapshot') {
        const dto = args.request.dto;
        return { currentModelConnection: {
            schemaVersion: 1,
            kind: 'tauritavern.currentModelConnectionSnapshot',
            settings: { chat_completion_source: dto.settings.chat_completion_source, model: dto.model },
        } };
    }
    if (command === 'agent_profile_handle' && args?.request?.action === 'apply_current_model_connection_snapshot') {
        const dto = args.request.dto;
        return { settings: { ...dto.settings, ...dto.currentModelConnection.settings } };
    }
    return invoke(command, args, options);
};

await startHost();
const script = (await load('script.js'));
const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
await Promise.all([
    ensureDrawerHydrated('left-nav-panel'),
    ensureDrawerHydrated('completion_prompt_manager_popup'),
]);
const openai = (await load('scripts/openai.js'));
const { ToolManager } = (await load('scripts/tool-calling.js'));
const codemirror = (await load('scripts/tauri/codemirror-editor.js'));
const { getTauriTavernSettings } = (await load('tauri-bridge.js'));
script.changeMainAPI('openai');

const readStateTool = {
    identifier: 'readStateTool', name: 'Read state tool', system_prompt: false,
    role: 'tool_definition', content: 'Reads the current state.',
    fields: { name: 'read_state', parameters: { type: 'object', properties: { target: { type: 'string' } } } },
};
const readStateCall = {
    identifier: 'readStateCall', name: 'Read state call', system_prompt: false,
    role: 'assistant', content: '',
    fields: {
        tool_calls: [{
            id: 'call_1', type: 'function',
            function: { name: 'read_state', arguments: { target: '{{getvar::quote}}' } },
            signature: 'skip_thought_signature_validator',
        }],
        '{{getvar::field}}': '',
    },
};
const readStateResult = {
    identifier: 'readStateResult', name: 'Read state result', system_prompt: false,
    role: 'tool', content: 'hp: {{getvar::hp}}', fields: { tool_call_id: 'call_1' },
};

test('the editor saves the entries it opens unchanged and checks fields as the assembly does', () => {
    const promptManager = openai.promptManager;
    const form = id => window.document.getElementById(`completion_prompt_manager_popup_entry_form_${id}`);
    const sent = prompt => ({ role: prompt.role, content: prompt.content, fields: prompt.fields });
    const prompts = promptManager.serviceSettings.prompts;
    prompts.push(...structuredClone([readStateTool, readStateCall]));
    try {
        for (const entry of [readStateTool, readStateCall, readStateResult]) {
            const prompt = structuredClone(entry);
            promptManager.loadPromptIntoEditForm(prompt);
            promptManager.updatePromptWithPromptEditForm(prompt);
            expect(sent(prompt)).toEqual(sent(entry));
        }

        const answer = { identifier: 'answer', name: 'Answer', role: 'system', content: 'hp: 3' };
        promptManager.loadPromptIntoEditForm(answer);
        form('role').value = 'tool';
        form('role').dispatchEvent(new window.Event('change'));
        expect(form('fields_error').textContent).toBe('Prompt "Answer": a tool response needs a tool_call_id.');
        expect(form('save').getAttribute('aria-disabled')).toBe('true');

        form('tool_call_id').value = 'call_1';
        form('tool_call_id').dispatchEvent(new window.Event('change'));
        expect(form('fields_error').textContent).toBe('');
        promptManager.updatePromptWithPromptEditForm(answer);
        expect(sent(answer)).toEqual({ role: 'tool', content: 'hp: 3', fields: { tool_call_id: 'call_1' } });
    } finally {
        promptManager.clearEditForm();
        prompts.splice(-2);
    }
});

async function withEditors(run) {
    codemirror.initializeCodeMirrorEditor({ codemirror_editor_enabled: true });
    try {
        await run();
    } finally {
        openai.promptManager.clearEditForm();
        codemirror.initializeCodeMirrorEditor(await getTauriTavernSettings());
    }
}

/** The form mounts its own editors; wait for that one rather than mount another. */
async function formEditor(field) {
    let editor;
    while (!(editor = codemirror.getMountedCodeMirrorEditor(field))) await new Promise(resolve => setTimeout(resolve, 0));
    return editor;
}

const editorRoot = editor => editor.wrapper.shadowRoot ?? editor.wrapper;
const press = (editor, label) => editorRoot(editor).querySelector(`button[aria-label="${label}"]`).click();

test('the fields toolbar rewrites JSON as it will be stored, as one undo step', () => withEditors(async () => {
    const field = window.document.getElementById('completion_prompt_manager_popup_entry_form_fields');
    openai.promptManager.loadPromptIntoEditForm({ identifier: 'answer', name: 'Answer', role: 'tool', content: 'hp: 3', fields: { tool_call_id: 'call_1' } });
    const editor = await formEditor(field);
    const edit = text => {
        field.value = text;
        editor.reset();
    };
    const text = () => {
        editor.flush();
        return field.value;
    };

    edit('{"tool_call_id":"call_1"}');
    press(editor, 'Format JSON');
    expect(text()).toBe('{\n  "tool_call_id": "call_1"\n}');
    press(editor, 'Undo');
    expect(text()).toBe('{"tool_call_id":"call_1"}');

    edit('{"tool_call_id":');
    press(editor, 'Format JSON');
    expect(text()).toBe('{"tool_call_id":');
}));

test('changing the kind of an entry keeps its text edits undoable and gives the editor the new label and hint', () => withEditors(async () => {
    const field = window.document.getElementById('completion_prompt_manager_popup_entry_form_prompt');
    const role = window.document.getElementById('completion_prompt_manager_popup_entry_form_role');
    openai.promptManager.loadPromptIntoEditForm({ identifier: 'note', name: 'Note', role: 'system', content: 'Before' });
    const type = (editor, label, text) => {
        const input = editorRoot(editor).querySelector(`input[aria-label="${label}"]`);
        input.value = text;
        input.dispatchEvent(new window.Event('input'));
    };
    const loaded = await formEditor(field);
    press(loaded, 'Find and replace');
    type(loaded, 'Find', 'Before');
    type(loaded, 'Replace', 'After');
    press(loaded, 'Replace all');

    role.value = 'tool';
    role.dispatchEvent(new window.Event('change'));
    const editor = await formEditor(field);
    const textbox = editorRoot(editor).querySelector('[role="textbox"]');
    expect(textbox.getAttribute('aria-label')).toBe('Tool result');
    expect(textbox.ariaDescribedByElements.map(element => element.textContent)).toEqual(['Sent as content. Do not repeat it in the fields.']);
    press(editor, 'Undo');
    editor.flush();
    expect(field.value).toBe('Before');
}));

test('an entry form closed along with the other drawers stops rendering and resets', () => withEditors(async () => {
    const popup = window.document.getElementById('completion_prompt_manager_popup');
    const field = window.document.getElementById('completion_prompt_manager_popup_entry_form_prompt');
    openai.promptManager.loadPromptIntoEditForm({ identifier: 'note', name: 'Note', role: 'system', content: 'Draft' });
    openai.promptManager.showPopup();
    await formEditor(field);

    // Opening another drawer closes every open one.
    const settings = window.document.querySelector('#ai-config-button .drawer-toggle');
    await script.doNavbarIconClick.call(settings);
    // WebKit cancels running CSS animations with AbortError when closing transitions apply `display: none`.
    await Promise.all(popup.getAnimations().map(animation => animation.finished.catch(error => {
        if (error?.name !== 'AbortError') throw error;
    })));
    expect(window.getComputedStyle(popup).display).toBe('none');
    expect(field.value).toBe('');
    expect(popup.querySelector('.tt-codemirror-editor')).toBe(null);
    await script.doNavbarIconClick.call(settings);
}));

test('a preset definition replaces the registered tool of the same name', async () => {
    const action = () => 'done';
    ToolManager.registerFunctionTool({ name: 'read_state', description: 'Registered.', parameters: { type: 'object', properties: {} }, action });
    ToolManager.registerFunctionTool({ name: 'roll_dice', description: 'Rolls dice.', parameters: { type: 'object', properties: {} }, action });
    try {
        const settings = openai.normalizeChatCompletionSettingsForPromptAssembly({
            chat_completion_source: 'openai', openai_model: 'gpt-4o', function_calling: true,
        });
        settings.prompts = settings.prompts.filter(prompt => prompt.identifier !== readStateTool.identifier);
        settings.prompts.push(structuredClone(readStateTool));
        settings.prompt_order = [{
            character_id: 100001,
            order: ['main', 'readStateTool', 'chatHistory'].map(identifier => ({ identifier, enabled: true })),
        }];
        const toolDefinitions = openai.getEnabledPresetToolDefinitions(settings);
        const toolData = await openai.createToolData({
            type: 'normal',
            settings,
            agentMode: false,
            allowToolCalls: true,
            toolDefinitions,
        });
        expect(toolData.tools.map(tool => tool.function.name)).toEqual(['read_state', 'roll_dice']);
        expect(toolData.tools[0].function.description).toBe('Reads the current state.');
        expect(toolData.tool_choice).toBe('auto');
    } finally {
        ToolManager.unregisterFunctionTool('read_state');
        ToolManager.unregisterFunctionTool('roll_dice');
    }
});

test('hidden prompt manager still runs dry runs for render(true) and renderDebounced without external listeners', async () => {
    const { eventSource, event_types } = script;
    const { initRegisterMacros } = await load('scripts/macros/macro-system.js');
    initRegisterMacros();
    const promptManager = openai.promptManager;
    const leftNav = window.document.getElementById('left-nav-panel');
    const list = window.document.getElementById('completion_prompt_manager_list');
    // Finish any closing drawer transition left by earlier tests so IntersectionObserver marks the panel hidden.
    await Promise.all(leftNav.getAnimations().map(animation => animation.finished.catch(error => {
        if (error?.name !== 'AbortError') throw error;
    })));
    await new Promise(resolve => window.requestAnimationFrame(() => window.requestAnimationFrame(resolve)));
    expect(leftNav.classList.contains('closedDrawer')).toBe(true);
    expect(window.getComputedStyle(leftNav).display).toBe('none');

    const savedPromptReady = eventSource.events?.[event_types.CHAT_COMPLETION_PROMPT_READY]?.slice() ?? null;
    const savedAfterCombine = eventSource.events?.[event_types.GENERATE_AFTER_COMBINE_PROMPTS]?.slice() ?? null;
    const origTryGenerate = promptManager.tryGenerate;
    const origActiveCharacter = promptManager.activeCharacter;
    const origCharactersLen = script.characters.length;
    const origChatLen = script.chat.length;
    const origChid = script.this_chid;
    const origVars = script.chat_metadata.variables;

    const dryRunDone = [];
    const dryRunEvents = [];
    const onGenStarted = (type, _options, dryRun) => {
        if (dryRun) dryRunEvents.push(type);
    };
    let dryRunCalls = 0;
    try {
        if (eventSource.events) {
            delete eventSource.events[event_types.CHAT_COMPLETION_PROMPT_READY];
            delete eventSource.events[event_types.GENERATE_AFTER_COMBINE_PROMPTS];
        }
        eventSource.on(event_types.GENERATION_STARTED, onGenStarted);
        script.characters.push({
            name: 'HiddenDryRunChar',
            avatar: 'hidden-dry-run.png',
            chat: 'hidden-dry-run-chat',
            shallow: false,
            description: '',
            personality: '',
            scenario: '',
            mes_example: '',
            first_mes: 'Hello {{setvar::hidden_dry_run_init::ready}}',
            data: { extensions: {} },
        });
        script.setCharacterId(script.characters.length - 1);
        script.setCharacterName('HiddenDryRunChar');
        script.chat.push({
            name: 'HiddenDryRunChar',
            mes: 'Hello {{setvar::hidden_dry_run_init::ready}}',
            is_user: false,
            is_system: false,
        });
        script.chat_metadata.variables = {};
        promptManager.activeCharacter = { id: script.this_chid, name: 'HiddenDryRunChar' };

        promptManager.tryGenerate = async () => {
            dryRunCalls += 1;
            const res = await origTryGenerate();
            dryRunDone.shift()?.();
            return res;
        };

        const waitForDryRun = () => new Promise(resolve => dryRunDone.push(resolve));
        list.replaceChildren();

        // Direct render(true) while panel is hidden and no external listeners exist must still run dry run.
        const firstRun = waitForDryRun();
        promptManager.render(true);
        await firstRun;
        expect(dryRunCalls).toBe(1);
        expect(dryRunEvents).toHaveLength(1);
        expect(script.chat_metadata.variables.hidden_dry_run_init).toBe('ready');
        expect(list.childElementCount).toBe(0);

        // Debounced render while panel remains hidden must also execute dry run (e.g. chat-load {{setvar}}).
        script.chat_metadata.variables.hidden_dry_run_init = 'stale';
        const secondRun = waitForDryRun();
        promptManager.renderDebounced();
        await secondRun;
        expect(dryRunCalls).toBe(2);
        expect(dryRunEvents).toHaveLength(2);
        expect(script.chat_metadata.variables.hidden_dry_run_init).toBe('ready');
        expect(list.childElementCount).toBe(0);
    } finally {
        eventSource.removeListener(event_types.GENERATION_STARTED, onGenStarted);
        promptManager.renderDebounced.cancel?.();
        promptManager.tryGenerate = origTryGenerate;
        promptManager.activeCharacter = origActiveCharacter;
        script.chat.length = origChatLen;
        script.characters.length = origCharactersLen;
        script.setCharacterId(origChid);
        script.chat_metadata.variables = origVars;
        if (eventSource.events) {
            if (savedPromptReady) eventSource.events[event_types.CHAT_COMPLETION_PROMPT_READY] = savedPromptReady;
            if (savedAfterCombine) eventSource.events[event_types.GENERATE_AFTER_COMBINE_PROMPTS] = savedAfterCombine;
        }
    }
});
