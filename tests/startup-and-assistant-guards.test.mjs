import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import ts from 'typescript';

const REPO_ROOT = fileURLToPath(new URL('../', import.meta.url));
const WELCOME_SCREEN_PATH = path.join(REPO_ROOT, 'src/scripts/welcome-screen.js');
const OPENAI_PATH = path.join(REPO_ROOT, 'src/scripts/openai.js');
const SCRIPT_PATH = path.join(REPO_ROOT, 'src/script.js');

const HOOK_STATE_KEY = '__TT_STARTUP_AND_ASSISTANT_GUARDS_STATE__';
const mockState = {
    characters: [],
    storage: new Map(),
    createCharacterCalls: [],
    newAssistantChatCalls: [],
    selectCharacterCalls: [],
    doNewChatCalls: [],
    toastrCalls: [],
};

function resetMockState() {
    mockState.characters.length = 0;
    mockState.storage.clear();
    mockState.createCharacterCalls.length = 0;
    mockState.newAssistantChatCalls.length = 0;
    mockState.selectCharacterCalls.length = 0;
    mockState.doNewChatCalls.length = 0;
    mockState.toastrCalls.length = 0;
}

globalThis[HOOK_STATE_KEY] = mockState;

const welcomeModuleHook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (context.parentURL?.endsWith('/src/scripts/welcome-screen.js')) {
            if (specifier.startsWith('.')) {
                return { url: `tt-welcome-guard-test:${specifier}`, shortCircuit: true };
            }
        }
        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (!url.startsWith('tt-welcome-guard-test:')) {
            return nextLoad(url, context);
        }

        const key = url.slice('tt-welcome-guard-test:'.length);
        switch (key) {
            case '../script.js':
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        const state = globalThis.${HOOK_STATE_KEY};
                        export const characters = state.characters;
                        export const chat = [];
                        export const displayVersion = 'LumenTavern';
                        export const event_types = { CHAT_CHANGED: 'chat_changed', APP_READY: 'app_ready', CHARACTER_MANAGEMENT_DROPDOWN: 'char_dd', CHARACTER_RENAMED: 'char_renamed', CHAT_RENAMED: 'chat_renamed' };
                        export const eventSource = { makeFirst() {}, on() {} };
                        export const is_send_press = false;
                        export const neutralCharacterName = 'Assistant';
                        export const system_avatar = 'img/five.png';
                        export const system_message_types = { WELCOME_PROMPT: 'welcome_prompt', ASSISTANT_MESSAGE: 'assistant_message' };
                        export const this_chid = undefined;
                        export function addOneMessage() {}
                        export async function deleteCharacterChat() {}
                        export async function confirmChatDelete() { return false; }
                        export async function promptChatRename() { return ''; }
                        export async function doNewChat(opts) { state.doNewChatCalls.push(opts); }
                        export async function getCharacters() {}
                        export function getCurrentChatId() { return undefined; }
                        export function isChatOpen() { return false; }
                        export function getSystemMessageByType() { return {}; }
                        export function getThumbnailUrl() { return ''; }
                        export async function newAssistantChat(opts) { state.newAssistantChatCalls.push(opts); }
                        export function printCharactersDebounced() {}
                        export async function renameGroupOrCharacterChat() { return ''; }
                        export function replaceChatContents() {}
                        export function resetChatSurfaceView() {}
                        export function saveSettingsDebounced() {}
                        export async function selectCharacterById(id, opts) { state.selectCharacterCalls.push({ id, opts }); }
                        export function setActiveCharacter() {}
                        export function setActiveGroup() {}
                        export function setChatScrollTop() {}
                        export async function unshallowCharacter() {}
                    `,
                };
            case './tauri/ipc/character-ipc.js':
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        const state = globalThis.${HOOK_STATE_KEY};
                        export async function createCharacter(formData) {
                            state.createCharacterCalls.push(formData);
                        }
                    `,
                };
            case './util/AccountStorage.js':
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        const state = globalThis.${HOOK_STATE_KEY};
                        export const accountStorage = {
                            getItem(k) { return state.storage.has(k) ? state.storage.get(k) : null; },
                            setItem(k, v) { state.storage.set(k, String(v)); },
                            removeItem(k) { state.storage.delete(k); },
                        };
                    `,
                };
            case './i18n.js':
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `export function t(strings, ...values) { return String.raw({ raw: strings }, ...values); }`,
                };
            case './tauri/list-thumbnails.js':
                return { format: 'module', shortCircuit: true, source: 'export function getListThumbnailUrl() { return ""; }' };
            case './tauri/ipc/chat-ops-ipc.js':
                return { format: 'module', shortCircuit: true, source: 'export async function getRecentChats() { return []; }' };
            case './system-messages.js':
                return { format: 'module', shortCircuit: true, source: 'export async function ensureSystemMessageLoaded() {}' };
            case './extensions/regex/engine.js':
                return { format: 'module', shortCircuit: true, source: 'export const regex_placement = { AI_OUTPUT: 2 }; export function getRegexedString(s) { return s; }' };
            case './chat-input-focus.js':
                return { format: 'module', shortCircuit: true, source: 'export const ChatInputFocusIntent = { NAVIGATION: "nav" }; export function focusChatInput() {}' };
            case './group-chats.js':
                return { format: 'module', shortCircuit: true, source: 'export const groups = []; export const is_group_generating = false; export async function deleteGroupChat() {} export function getGroupAvatar() {} export async function openGroupById() {}' };
            case './dom-handlers.js':
                return { format: 'module', shortCircuit: true, source: 'export function captureFocus() { return () => false; } export function setAriaRelation() {}' };
            case './popup.js':
                return { format: 'module', shortCircuit: true, source: 'export const POPUP_TYPE = { CONFIRM: 2 }; export async function callGenericPopup() {}' };
            case './RossAscends-mods.js':
                return { format: 'module', shortCircuit: true, source: 'export function getMessageTimeStamp() { return ""; } export function getPendingAutoloadLastChat() { return null; }' };
            case './templates.js':
                return { format: 'module', shortCircuit: true, source: 'export async function renderTemplateAsync() { return ""; }' };
            case './utils.js':
                return { format: 'module', shortCircuit: true, source: 'export function clamp(v, min, max) { return Math.min(max, Math.max(min, v)); } export function flashHighlight() {} export function isElementInViewport() { return true; } export function sortMoments() { return 0; } export function timestampsForList() { return () => ({ format: () => "" }); }' };
            default:
                throw new Error(`Unexpected welcome-screen import in test: ${key}`);
        }
    },
});

const welcomeModule = await import('../src/scripts/welcome-screen.js');

function extractFunctionSource(source, functionName) {
    const ast = ts.createSourceFile(OPENAI_PATH, source, ts.ScriptTarget.Latest, true);
    let found = null;
    const visit = (node) => {
        if (found) return;
        if (ts.isFunctionDeclaration(node) && node.name?.text === functionName) {
            found = source.slice(node.getStart(ast), node.getEnd());
            return;
        }
        ts.forEachChild(node, visit);
    };
    visit(ast);
    assert.ok(found, `Expected to find function ${functionName}`);
    return found;
}

function createOpenAiConnectHarness({
    oaiSettings = {},
    secretState = {},
    isVertexAiClaudeModel = false,
    mainApi = 'openai',
    suspended = false,
} = {}) {
    const source = readFileSync(OPENAI_PATH, 'utf8');
    const onConnectSrc = extractFunctionSource(source, 'onConnectButtonClick');
    const reconnectSrc = extractFunctionSource(source, 'reconnectOpenAi');

    const calls = {
        toastrErrors: [],
        onlineStatus: [],
        resultCheckStatus: 0,
        startStatusLoading: 0,
        saveSettingsDebounced: 0,
        getStatusOpen: 0,
        writeSecret: [],
        triggerClicks: [],
        cancelStatusCheck: [],
    };

    const chat_completion_sources = {
        OPENAI: 'openai',
        OPENCODE: 'opencode',
        CLAUDE: 'claude',
        OPENROUTER: 'openrouter',
        AI21: 'ai21',
        MAKERSUITE: 'makersuite',
        VERTEXAI: 'vertexai',
        MISTRALAI: 'mistralai',
        CUSTOM: 'custom',
        COHERE: 'cohere',
        PERPLEXITY: 'perplexity',
        GROQ: 'groq',
        SILICONFLOW: 'siliconflow',
        ELECTRONHUB: 'electronhub',
        NANOGPT: 'nanogpt',
        DEEPSEEK: 'deepseek',
        XAI: 'xai',
        AIMLAPI: 'aimlapi',
        MOONSHOT: 'moonshot',
        FIREWORKS: 'fireworks',
        COMETAPI: 'cometapi',
        AZURE_OPENAI: 'azure_openai',
        ZAI: 'zai',
        CHUTES: 'chutes',
        POLLINATIONS: 'pollinations',
        WORKERS_AI: 'workers_ai',
        MINIMAX: 'minimax',
        AWS_BEDROCK: 'aws_bedrock',
    };
    const SECRET_KEYS = Object.fromEntries(
        [...Object.keys(chat_completion_sources), 'VERTEXAI_SERVICE_ACCOUNT'].map(k => [k, `api_key_${k.toLowerCase()}`]),
    );
    const POLLINATIONS_ENDPOINT = { ANONYMOUS: 'anonymous', AUTHENTICATED: 'authenticated' };

    const oai_settings = {
        chat_completion_source: chat_completion_sources.OPENAI,
        reverse_proxy: '',
        vertexai_auth_mode: 'express',
        pollinations_endpoint: POLLINATIONS_ENDPOINT.AUTHENTICATED,
        ...oaiSettings,
    };
    const secret_state = { ...secretState };

    const toastr = {
        error(msg) { calls.toastrErrors.push(msg); },
    };

    let boundClickHandler = null;
    const $ = (selector) => ({
        val() { return ''; },
        trigger(eventName, args) {
            calls.triggerClicks.push({ selector, eventName, args });
            if (selector === '#api_button_openai' && eventName === 'click' && boundClickHandler) {
                return boundClickHandler({ stopPropagation() {} }, ...(args ?? []));
            }
        },
    });

    const factory = new Function(
        'deps',
        `
            const {
                $, toastr, t, main_api, oai_settings, secret_state,
                chat_completion_sources, SECRET_KEYS, POLLINATIONS_ENDPOINT,
                isConnectionValidationSuspended, cancelStatusCheck,
                setOnlineStatus, resultCheckStatus, readSecretState,
                writeSecret, isVertexAiClaudeModelId, startStatusLoading,
                saveSettingsDebounced, getStatusOpen, toUserFacingErrorText,
            } = deps;
            ${onConnectSrc}
            ${reconnectSrc}
            return { onConnectButtonClick, reconnectOpenAi };
        `,
    );

    const { onConnectButtonClick, reconnectOpenAi } = factory({
        $,
        toastr,
        t: (strings, ...values) => String.raw({ raw: strings }, ...values),
        main_api: mainApi,
        oai_settings,
        secret_state,
        chat_completion_sources,
        SECRET_KEYS,
        POLLINATIONS_ENDPOINT,
        isConnectionValidationSuspended: () => suspended,
        cancelStatusCheck: (reason) => { calls.cancelStatusCheck.push(reason); },
        setOnlineStatus: (status) => { calls.onlineStatus.push(status); },
        resultCheckStatus: () => { calls.resultCheckStatus += 1; },
        readSecretState: async () => {},
        writeSecret: async (k, v) => { calls.writeSecret.push([k, v]); secret_state[k] = true; },
        isVertexAiClaudeModelId: () => isVertexAiClaudeModel,
        startStatusLoading: () => { calls.startStatusLoading += 1; },
        saveSettingsDebounced: () => { calls.saveSettingsDebounced += 1; },
        getStatusOpen: async () => { calls.getStatusOpen += 1; },
        toUserFacingErrorText: (err) => String(err),
    });

    boundClickHandler = onConnectButtonClick;

    return { onConnectButtonClick, reconnectOpenAi, calls, chat_completion_sources, SECRET_KEYS };
}

test('reconnectOpenAi triggers silent connect and suppresses missing API key toast on startup', async () => {
    const { reconnectOpenAi, calls } = createOpenAiConnectHarness();

    reconnectOpenAi();
    await new Promise(resolve => setTimeout(resolve, 0));

    assert.deepEqual(calls.triggerClicks, [
        { selector: '#api_button_openai', eventName: 'click', args: [{ silent: true }] },
    ]);
    assert.deepEqual(calls.toastrErrors, []);
    assert.equal(calls.getStatusOpen, 0);
    assert.ok(calls.onlineStatus.includes('no_connection'));
    assert.ok(calls.resultCheckStatus >= 2);
});

test('onConnectButtonClick suppresses missing-credential error toasts in silent mode across all three guards and shows them on explicit click', async () => {
    const scenarios = [
        {
            name: 'generic missing API key',
            options: { oaiSettings: { chat_completion_source: 'openai', reverse_proxy: '' } },
            expectedError: 'Please enter an API key or select a saved key.',
        },
        {
            name: 'Vertex AI express Claude without reverse proxy',
            options: {
                oaiSettings: { chat_completion_source: 'vertexai', vertexai_auth_mode: 'express', reverse_proxy: '' },
                isVertexAiClaudeModel: true,
            },
            expectedError: 'Claude on Vertex AI requires Full mode service account authentication or a reverse proxy.',
        },
        {
            name: 'Vertex AI full without service account JSON',
            options: {
                oaiSettings: { chat_completion_source: 'vertexai', vertexai_auth_mode: 'full' },
            },
            expectedError: 'Service Account JSON is required for Vertex AI full version. Please validate and save your Service Account JSON.',
        },
    ];

    for (const scenario of scenarios) {
        const silentHarness = createOpenAiConnectHarness(scenario.options);
        await silentHarness.onConnectButtonClick({ stopPropagation() {} }, { silent: true });
        assert.deepEqual(silentHarness.calls.toastrErrors, [], `${scenario.name}: silent mode must not toast`);
        assert.deepEqual(silentHarness.calls.onlineStatus, ['no_connection'], `${scenario.name}: silent mode sets no_connection`);
        assert.equal(silentHarness.calls.resultCheckStatus, 1, `${scenario.name}: silent mode updates status`);
        assert.equal(silentHarness.calls.getStatusOpen, 0);

        const explicitHarness = createOpenAiConnectHarness(scenario.options);
        await explicitHarness.onConnectButtonClick({ stopPropagation() {} });
        assert.deepEqual(explicitHarness.calls.toastrErrors, [scenario.expectedError], `${scenario.name}: explicit click must show toast`);
        assert.equal(explicitHarness.calls.getStatusOpen, 0);
    }
});

test('onConnectButtonClick still connects in silent mode when credentials are configured', async () => {
    const harness = createOpenAiConnectHarness({
        oaiSettings: { chat_completion_source: 'openai' },
        secretState: { api_key_openai: true },
    });

    await harness.onConnectButtonClick({ stopPropagation() {} }, { silent: true });

    assert.deepEqual(harness.calls.toastrErrors, []);
    assert.equal(harness.calls.startStatusLoading, 1);
    assert.equal(harness.calls.saveSettingsDebounced, 1);
    assert.equal(harness.calls.getStatusOpen, 1);
});

test('openPermanentAssistantChat never auto-creates default_Assistant.png and falls back to temporary assistant chat', async () => {
    resetMockState();

    assert.equal(welcomeModule.hasAssignedPermanentAssistant(), false);

    await welcomeModule.openPermanentAssistantChat();

    assert.equal(mockState.createCharacterCalls.length, 0);
    assert.equal(mockState.selectCharacterCalls.length, 0);
    assert.deepEqual(mockState.newAssistantChatCalls, [{ temporary: true }]);
});

test('hasAssignedPermanentAssistant cleans stale assignment and opens explicitly assigned assistant when present', async () => {
    resetMockState();

    mockState.storage.set('assistant', 'Missing.png');
    assert.equal(welcomeModule.hasAssignedPermanentAssistant(), false);
    assert.equal(mockState.storage.has('assistant'), false);

    mockState.characters.push({ name: 'Alice', avatar: 'Alice.png' });
    mockState.storage.set('assistant', 'Alice.png');
    assert.equal(welcomeModule.hasAssignedPermanentAssistant(), true);

    await welcomeModule.openPermanentAssistantChat();

    assert.equal(mockState.createCharacterCalls.length, 0);
    assert.equal(mockState.newAssistantChatCalls.length, 0);
    assert.deepEqual(mockState.selectCharacterCalls, [{ id: 0, opts: undefined }]);
    assert.deepEqual(mockState.doNewChatCalls, [{ deleteCurrentChat: false }]);
});

test('script.js uses LumenTavern displayVersion and guards welcome-screen assistant chat creation', () => {
    const scriptSource = readFileSync(SCRIPT_PATH, 'utf8');

    assert.match(scriptSource, /export let displayVersion = 'LumenTavern';/);
    assert.match(scriptSource, /displayVersion = `LumenTavern \$\{tauriVersion \|\| 'UNKNOWN'\}`;/);
    assert.match(
        scriptSource,
        /if \(textareaText && !selected_group && this_chid === undefined && name2 !== neutralCharacterName\) \{\s*await newAssistantChat\(\{ temporary: !hasAssignedPermanentAssistant\(\) \}\);/,
    );
    assert.match(
        scriptSource,
        /const alreadyInTempChat = this_chid === undefined && name2 === neutralCharacterName;\s*await newAssistantChat\(\{ temporary: alreadyInTempChat \|\| !hasAssignedPermanentAssistant\(\) \}\);/,
    );
});

test.after(() => {
    welcomeModuleHook.deregister();
    delete globalThis[HOOK_STATE_KEY];
});
