import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SRC_ROOT = path.join(REPO_ROOT, 'src');

const REAL_MODULE_PATHS = new Set([
    path.join(SRC_ROOT, 'scripts', 'tokenizers.js'),
    path.join(SRC_ROOT, 'scripts', 'logit-bias.js'),
    path.join(SRC_ROOT, 'scripts', 'textgen-settings.js'),
    path.join(SRC_ROOT, 'scripts', 'custom-request.js'),
    path.join(SRC_ROOT, 'scripts', 'slash-commands.js'),
    path.join(SRC_ROOT, 'scripts', 'logprobs.js'),
    path.join(SRC_ROOT, 'scripts', 'extensions', 'memory', 'index.js'),
    path.join(SRC_ROOT, 'scripts', 'tauri', 'ipc', 'tokenizer-ipc.js'),
    path.join(SRC_ROOT, 'scripts', 'tauri', 'host-invoke.js'),
    path.join(SRC_ROOT, 'scripts', 'util', 'openai-token-count.js'),
    path.join(SRC_ROOT, 'scripts', 'util', 'single-flight.js'),
    path.join(SRC_ROOT, 'scripts', 'util', 'command-error-utils.js'),
    path.join(SRC_ROOT, 'tauri', 'main', 'kernel', 'upstream-failure.js'),
    path.join(SRC_ROOT, 'tauri', 'main', 'adapters', 'st', 'sillytavern-i18n.js'),
    path.join(SRC_ROOT, 'tauri', 'main', 'brokers', 'token-count-broker.js'),
]);

const testState = {
    mainApi: 'textgenerationwebui',
    onlineStatus: 'no_connection',
    generatingApi: 'textgenerationwebui',
    maxContext: 4096,
    chat: [],
    eventListeners: new Map(),
    emittedEvents: [],
    powerUser: {
        tokenizer: 3, // LLAMA
        token_padding: 0,
        request_token_probabilities: false,
        smooth_streaming: false,
        reasoning: {
            prefix: '',
            suffix: '',
            auto_parse: false,
        },
    },
    oaiSettings: {
        chat_completion_source: 'openai',
        openai_model: 'gpt-4o',
    },
    extensionSettings: {
        memory: {
            source: 'extras',
            overrideResponseLength: 0,
            prompt: '',
            template: '',
            position: 0,
            depth: 2,
            role: 0,
            scan: false,
        },
    },
    registeredCommands: new Map(),
    presetsByType: new Map(),
    capturedTextCompletionRequests: [],
    selectedTokenizerOption: { value: '3', text: 'LLaMA' },
    renderedLogprobsTokens: [],
    logprobsViewVisible: false,
};

globalThis.__ttTokenizerBizState = testState;

const sessionStorageMap = new Map();
const localStorageMap = new Map();
const originalSessionStorage = globalThis.sessionStorage;
const originalLocalStorage = globalThis.localStorage;
const originalWindow = globalThis.window;
const originalDocument = globalThis.document;
const originalDollar = globalThis.$;
const originalToastr = globalThis.toastr;

globalThis.sessionStorage = /** @type {any} */ ({
    getItem: key => (sessionStorageMap.has(key) ? sessionStorageMap.get(key) : null),
    setItem: (key, value) => sessionStorageMap.set(key, String(value)),
    removeItem: key => sessionStorageMap.delete(key),
    clear: () => sessionStorageMap.clear(),
});

globalThis.localStorage = /** @type {any} */ ({
    getItem: key => (localStorageMap.has(key) ? localStorageMap.get(key) : null),
    setItem: (key, value) => localStorageMap.set(key, String(value)),
    removeItem: key => localStorageMap.delete(key),
    clear: () => localStorageMap.clear(),
});

globalThis.document = /** @type {any} */ ({
    visibilityState: 'visible',
    getElementById: () => ({ querySelectorAll: () => [] }),
    querySelector: () => null,
    querySelectorAll: () => [],
    createTextNode: text => ({ nodeType: 3, textContent: String(text) }),
    createElement: tag => ({ tagName: String(tag).toUpperCase(), textContent: '' }),
});

globalThis.toastr = /** @type {any} */ ({
    options: { timeOut: 5000, extendedTimeOut: 1000 },
    info() {},
    success() {},
    warning() {},
    error() {},
    clear() {},
});

function createJQueryStub(selector) {
    const classes = new Set();
    let textContent = '';
    const el = {
        length: 1,
        selector,
        find(childSelector) {
            if (selector === '#tokenizer' && childSelector === ':selected') {
                return {
                    val: () => testState.selectedTokenizerOption.value,
                    text: () => testState.selectedTokenizerOption.text,
                };
            }
            return createJQueryStub(`${selector} ${childSelector}`);
        },
        val(next) {
            if (next === undefined) {
                return selector === '#tokenizer' ? testState.selectedTokenizerOption.value : '';
            }
            return el;
        },
        text(next) {
            if (next === undefined) {
                if (typeof selector === 'string' && selector.startsWith('#tokenizer option[')) {
                    return testState.selectedTokenizerOption.text;
                }
                return textContent;
            }
            textContent = String(next);
            return el;
        },
        html() { return el; },
        empty() {
            if (selector === '#logprobs_generation_output') {
                testState.renderedLogprobsTokens = [];
            }
            return el;
        },
        append(nodes) {
            if (selector === '#logprobs_generation_output' && Array.isArray(nodes)) {
                for (const node of nodes) {
                    if (node?.classes?.has?.('logprobs_output_token')) {
                        testState.renderedLogprobsTokens.push(node.text());
                    }
                }
            }
            return el;
        },
        is(check) {
            if (selector === '#logprobs_generation_output' && check === ':visible') {
                return testState.logprobsViewVisible;
            }
            return false;
        },
        classes,
        addClass(cls) {
            for (const part of String(cls).split(/\s+/).filter(Boolean)) {
                classes.add(part);
            }
            return el;
        },
        removeClass() { return el; },
        attr() { return el; },
        prop() { return el; },
        css() { return el; },
        toggle() { return el; },
        hide() { return el; },
        show() { return el; },
        on() { return el; },
        off() { return el; },
        keydown() { return el; },
        trigger() { return el; },
        first() { return el; },
        parent() { return el; },
        offset() { return { top: 0, left: 0 }; },
        scrollTop() { return el; },
        toArray() { return []; },
    };
    return el;
}

globalThis.$ = /** @type {any} */ (createJQueryStub);

let hostInvokeHandler = async () => ({});
const hostInvokeCalls = [];

globalThis.window = /** @type {any} */ ({
    __TAURITAVERN__: {
        invoke: {
            async safeInvoke(command, args) {
                hostInvokeCalls.push({ command, args });
                return await hostInvokeHandler(command, args);
            },
        },
    },
});

function withSilencedConsole(methods, fn) {
    const originals = new Map();
    for (const method of methods) {
        originals.set(method, console[method]);
        console[method] = () => {};
    }
    return Promise.resolve().then(fn).finally(() => {
        for (const [method, orig] of originals.entries()) {
            console[method] = orig;
        }
    });
}

function getRelativeSrcPath(absPath) {
    return path.relative(SRC_ROOT, absPath).split(path.sep).join('/');
}

const moduleHook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (!specifier.startsWith('.') && !specifier.startsWith('/')) {
            return nextResolve(specifier, context);
        }

        let resolvedPath = null;
        if (specifier.startsWith('/')) {
            resolvedPath = path.join(SRC_ROOT, specifier.slice(1));
        } else if (context.parentURL?.startsWith('file://')) {
            resolvedPath = path.resolve(path.dirname(fileURLToPath(context.parentURL)), specifier);
        }

        if (resolvedPath && REAL_MODULE_PATHS.has(resolvedPath)) {
            return { url: pathToFileURL(resolvedPath).href, shortCircuit: true };
        }

        if (resolvedPath && resolvedPath.startsWith(SRC_ROOT)) {
            return {
                url: `tt-tok-biz:stub:${encodeURIComponent(getRelativeSrcPath(resolvedPath))}`,
                shortCircuit: true,
            };
        }

        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (!url.startsWith('tt-tok-biz:stub:')) {
            return nextLoad(url, context);
        }

        const rel = decodeURIComponent(url.slice('tt-tok-biz:stub:'.length));

        if (rel === 'lib.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const localforage = {
                        createInstance() {
                            const store = new Map();
                            return {
                                async getItem(k) { return store.has(k) ? store.get(k) : null; },
                                async setItem(k, v) { store.set(k, v); },
                                async removeItem(k) { store.delete(k); },
                                async keys() { return [...store.keys()]; },
                            };
                        },
                    };
                    export class Fuse { constructor() {} }
                    export const DOMPurify = { sanitize: s => s };
                `,
            };
        }

        if (rel === 'script.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const st = globalThis.__ttTokenizerBizState;
                    export let main_api = st.mainApi;
                    export let online_status = st.onlineStatus;
                    export let max_context = st.maxContext;
                    export let chat = st.chat;
                    export let characters = [];
                    export let this_chid = undefined;
                    export let chatElement = null;
                    export let chat_metadata = {};
                    export let is_send_press = false;
                    export let name1 = 'User';
                    export let name2 = 'Assistant';
                    export const animation_duration = 0;
                    export const animation_easing = 'linear';
                    export const comment_avatar = '';
                    export const default_avatar = '';
                    export const system_avatar = '';
                    export const system_message_types = {};
                    export const neutralCharacterName = 'Neutral';
                    export const streamingProcessor = null;
                    export function __syncScriptState() {
                        main_api = st.mainApi;
                        online_status = st.onlineStatus;
                        max_context = st.maxContext;
                        chat = st.chat;
                    }
                    export const event_types = {
                        TEXT_COMPLETION_SETTINGS_READY: 'text_completion_settings_ready',
                        ONLINE_STATUS_CHANGED: 'online_status_changed',
                        CHAT_CHANGED: 'chat_changed',
                        CHAT_DELETED: 'chat_deleted',
                        GROUP_CHAT_DELETED: 'group_chat_deleted',
                        CHAT_RENAMED: 'chat_renamed',
                        CHARACTER_MESSAGE_RENDERED: 'character_message_rendered',
                        IMPERSONATE_READY: 'impersonate_ready',
                        MESSAGE_DELETED: 'message_deleted',
                        MESSAGE_EDITED: 'message_edited',
                        MESSAGE_SWIPED: 'message_swiped',
                        MESSAGE_UPDATED: 'message_updated',
                        SETTINGS_UPDATED: 'settings_updated',
                    };
                    export const eventSource = {
                        on(type, fn) {
                            const list = st.eventListeners.get(type) ?? [];
                            list.push(fn);
                            st.eventListeners.set(type, list);
                        },
                        makeLast(type, fn) {
                            this.on(type, fn);
                        },
                        async emit(type, ...args) {
                            st.emittedEvents.push({ type, args });
                            for (const fn of [...(st.eventListeners.get(type) ?? [])]) {
                                await fn(...args);
                            }
                        },
                    };
                    export function getGeneratingApi() { return st.generatingApi; }
                    export function getStoppingStrings() { return []; }
                    export function substituteParams(s) { return s; }
                    export function substituteParamsExtended(s) { return s; }
                    export function isStreamingEnabled() { return false; }
                    export function isConnectionValidationSuspended() { return false; }
                    export function extractMessageFromData(json) { return json?.choices?.[0]?.text ?? ''; }
                    export function extractJsonFromData(json) { return JSON.stringify(json ?? {}); }
                    export function cleanUpMessage({ getMessage }) { return getMessage; }
                    export function saveSettings() {}
                    export function saveSettingsDebounced() {}
                    export function abortStatusCheck() {}
                    export function resultCheckStatus() {}
                    export function setGenerationParamsFromPreset() {}
                    export function setOnlineStatus() {}
                    export function startStatusLoading() {}
                    export function Generate() {}
                    export function activateSendButtons() {}
                    export function deactivateSendButtons() {}
                    export function addOneMessage() {}
                    export function deleteCharacter() {}
                    export function deleteSwipe() {}
                    export function deleteCharacterChat() {}
                    export function duplicateCharacter() {}
                    export function extractMessageBias() {}
                    export function generateQuietPrompt() { return ''; }
                    export function generateRaw() { return ''; }
                    export function getCharacters() {}
                    export function getCurrentChatDetails() { return {}; }
                    export function getCurrentChatId() { return ''; }
                    export function getFirstDisplayedMessageId() { return 0; }
                    export function getOneCharacter() { return null; }
                    export function getRequestHeaders() { return {}; }
                    export function getThumbnailUrl() { return ''; }
                    export function refreshCharacterAvatarImages() {}
                    export function newAssistantChat() {}
                    export function reloadCurrentChat() {}
                    export function refreshActiveSwipeButtons() {}
                    export function removeMacros(s) { return s; }
                    export function renameCharacter() {}
                    export function renameChat() {}
                    export function saveChatConditional() {}
                    export function selectCharacterById() {}
                    export function select_selected_character() {}
                    export function sendMessageAsUser() {}
                    export function sendSystemMessage() {}
                    export function setActiveCharacter() {}
                    export function setActiveGroup() {}
                    export function setCharacterId() {}
                    export function setCharacterName() {}
                    export function setExtensionPrompt() {}
                    export function showMoreMessages() {}
                    export function getChatScrollTop() { return 0; }
                    export function setChatScrollTop() {}
                    export function scrollChatSurfaceTo() {}
                    export function swipe() {}
                    export function stopGeneration() {}
                    export function updateSwipeCounter() {}
                    export function rerenderChatMessage() {}
                    export function isBoundedChatSurfaceView() { return false; }
                    export function jumpBoundedChatSurfaceToMessage() {}
                    export function withChatSurfaceStructureMutation(fn) { return fn?.(); }
                    export function getMaxContextSize() { return st.maxContext; }
                `,
            };
        }

        if (rel === 'scripts/power-user.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const power_user = globalThis.__ttTokenizerBizState.powerUser;
                    export const chat_styles = {};
                    export const context_presets = [];
                    export function registerDebugFunction() {}
                    export function addEphemeralStoppingString() {}
                    export function flushEphemeralStoppingStrings() {}
                    export function playMessageSound() {}
                    export function loadMovingUIState() {}
                `,
            };
        }

        if (rel === 'scripts/openai.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const oai_settings = globalThis.__ttTokenizerBizState.oaiSettings;
                    export function getChatCompletionModel(settings) {
                        return settings?.openai_model ?? oai_settings.openai_model ?? 'gpt-4o';
                    }
                    export const chat_completion_sources = { OPENAI: 'openai' };
                    export const OPENCODE_API_FORMAT = { OPENAI: 'openai' };
                    export const MINIMAX_ENDPOINT = '';
                    export const MOONSHOT_ENDPOINT = '';
                    export const OPENCODE_ENDPOINT = '';
                    export const POLLINATIONS_ENDPOINT = '';
                    export const SILICONFLOW_ENDPOINT = '';
                    export const ZAI_ENDPOINT = '';
                    export const promptManager = {};
                    export const settingsToUpdate = {};
                    export function addAndSelectCustomModelForSource() {}
                    export function getChatCompletionModelControl() {}
                    export function isCustomModelActionValue() { return false; }
                    export function getStreamingReply() { return ''; }
                    export function tryParseStreamingError() {}
                    export async function createGenerationParameters() { return { generate_data: {} }; }
                `,
            };
        }

        if (rel === 'scripts/utils.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function onlyUnique(value, index, self) {
                        return self.indexOf(value) === index;
                    }
                    export function arraysEqual(a, b) {
                        return Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((v, i) => v === b[i]);
                    }
                    export function isObject(val) {
                        return val !== null && typeof val === 'object' && !Array.isArray(val);
                    }
                    export function getStringHash(str) {
                        let hash = 0;
                        const text = String(str ?? '');
                        for (let i = 0; i < text.length; i++) {
                            hash = ((hash << 5) - hash) + text.charCodeAt(i);
                            hash |= 0;
                        }
                        return hash;
                    }
                    export function debounce(fn) {
                        return (...args) => fn(...args);
                    }
                    export function delay(ms) { return new Promise(resolve => setTimeout(resolve, ms)); }
                    export function getSortableDelay() { return 0; }
                    export function uuidv4() { return '00000000-0000-4000-8000-000000000000'; }
                    export function canUseNegativeLookbehind() { return true; }
                    export function copyText() {}
                    export function findPersona() { return null; }
                    export function flashHighlight() {}
                    export function resolveAvatarData() { return ''; }
                    export function equalsIgnoreCaseAndAccents(a, b) { return String(a).toLowerCase() === String(b).toLowerCase(); }
                    export function findChar() { return null; }
                    export function getCharIndex() { return -1; }
                    export function isFalseBoolean(v) { return v === false || v === 'false'; }
                    export function isTrueBoolean(v) { return v === true || v === 'true'; }
                    export function regexFromString() { return null; }
                    export function showFontAwesomePicker() {}
                    export function stringToRange() { return null; }
                    export function trimToEndSentence(s) { return s; }
                    export function trimToStartSentence(s) { return s; }
                    export function waitUntilCondition() { return Promise.resolve(); }
                    export function extractAllWords(s) { return String(s ?? '').split(/\\s+/).filter(Boolean); }
                `,
            };
        }

        if (rel === 'scripts/extensions.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const extension_settings = globalThis.__ttTokenizerBizState.extensionSettings;
                    export const modules = ['summarize'];
                    export function getContext() {
                        return { chat: globalThis.__ttTokenizerBizState.chat, chatMetadata: {}, saveChat() {} };
                    }
                    export function getApiUrl() { return 'http://127.0.0.1:5100'; }
                    export async function doExtrasFetch() { return { ok: true, async json() { return { summary: '' }; } }; }
                    export async function renderExtensionTemplateAsync() { return ''; }
                    export function saveMetadataDebounced() {}
                `,
            };
        }

        if (rel === 'scripts/preset-manager.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function getPresetManager(type) {
                        const presets = globalThis.__ttTokenizerBizState.presetsByType.get(type);
                        if (!presets) return null;
                        return {
                            getCompletionPresetByName(name) {
                                return presets.get(name) ?? null;
                            },
                        };
                    }
                `,
            };
        }

        if (rel === 'scripts/tauri/ipc/ai-generation-ipc.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export async function generateTextCompletion(data) {
                        globalThis.__ttTokenizerBizState.capturedTextCompletionRequests.push(JSON.parse(JSON.stringify(data)));
                        return {
                            ok: true,
                            status: 200,
                            async json() {
                                return { choices: [{ text: 'ok' }] };
                            },
                        };
                    }
                    export async function generateChatCompletion() {
                        return { ok: true, status: 200, async json() { return {}; } };
                    }
                    export async function checkTextCompletionStatus() { return { ok: true }; }
                    export async function getTextCompletionProps() { return { ok: true }; }
                `,
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandParser.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export class SlashCommandParser {
                        static addCommandObject(cmd) {
                            if (cmd?.name) {
                                globalThis.__ttTokenizerBizState.registeredCommands.set(cmd.name, cmd);
                            }
                        }
                        static addCommand() {}
                        getHelpString() { return ''; }
                    }
                `,
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommand.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export class SlashCommand {
                        static fromProps(props) { return props; }
                    }
                `,
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandArgument.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const ARGUMENT_TYPE = {
                        STRING: 'string',
                        NUMBER: 'number',
                        BOOLEAN: 'boolean',
                        LIST: 'list',
                        DICTIONARY: 'dictionary',
                        CLOSURE: 'closure',
                        RANGE: 'range',
                        VARIABLE_NAME: 'variable',
                    };
                    export class SlashCommandArgument {
                        constructor(...args) { this.args = args; }
                        static fromProps(props) { return props; }
                    }
                    export class SlashCommandNamedArgument {
                        constructor(...args) { this.args = args; }
                        static fromProps(props) { return props; }
                    }
                `,
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandEnumValue.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const enumTypes = {
                        enum: 'enum',
                        name: 'name',
                        command: 'command',
                        variable: 'variable',
                        qr: 'qr',
                        getBasedOnIndex() { return 'enum'; },
                    };
                    export class SlashCommandEnumValue {
                        constructor(...args) { this.args = args; }
                    }
                `,
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandCommonEnumsProvider.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const fnProxy = new Proxy({}, {
                        get() {
                            return () => () => [];
                        },
                    });
                    export const commonEnumProviders = fnProxy;
                    export const commonEnumMatchProviders = fnProxy;
                    export const enumIcons = new Proxy({}, { get: () => '' });
                `,
            };
        }

        if (rel === 'scripts/variables.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function registerVariableCommands() {}
                    export function resolveVariable(value) { return value; }
                `,
            };
        }

        if (rel === 'scripts/i18n.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function t(strings, ...values) {
                        if (typeof strings === 'string') return strings;
                        return strings.reduce((acc, part, idx) => acc + part + (values[idx] ?? ''), '');
                    }
                `,
            };
        }

        if (rel === 'scripts/group-chats.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const groups = [];
                    export const selected_group = null;
                    export const is_group_generating = false;
                    export function deleteGroupChat() {}
                    export function findGroupMemberId() { return -1; }
                    export function openGroupById() {}
                    export function regenerateGroup() {}
                    export function resetSelectedGroup() {}
                    export function saveGroupChat() {}
                    export function getGroupMembers() { return []; }
                `,
            };
        }

        if (rel === 'scripts/textgen-models.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function getCurrentDreamGenModelTokenizer() { return 3; }
                    export function getCurrentOpenRouterModelTokenizer() { return 3; }
                    export function applySavedModelProviders() {}
                    export function loadAphroditeModels() {}
                    export function loadDreamGenModels() {}
                    export function loadFeatherlessModels() {}
                    export function loadGenericModels() {}
                    export function loadInfermaticAIModels() {}
                    export function loadLlamaCppModels() {}
                    export function loadMancerModels() {}
                    export function loadOllamaModels() {}
                    export function loadOpenRouterModels() {}
                    export function loadTabbyModels() {}
                    export function loadTogetherAIModels() {}
                    export function loadVllmModels() {}
                    export function updateModelProvidersWarning() {}
                `,
            };
        }

        if (rel === 'tauri/main/adapters/st/host-availability.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const alwaysAvailable = {
                        install() {},
                        isAvailable() { return true; },
                        resolve(value) { return value; },
                    };
                    export function isMainApiAvailable() { return true; }
                    export const chatCompletionSources = alwaysAvailable;
                    export const textCompletionTypes = alwaysAvailable;
                `,
            };
        }

        if (rel === 'scripts/extension-prompts.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const extension_prompt_roles = { SYSTEM: 0, USER: 1, ASSISTANT: 2 };
                    export const extension_prompt_types = { NONE: -1, IN_PROMPT: 0, IN_CHAT: 1, BEFORE_PROMPT: 2 };
                `,
            };
        }

        if (rel === 'scripts/constants.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const debounce_timeout = { relaxed: 100 };
                    export const SWIPE_DIRECTION = { LEFT: 'left', RIGHT: 'right' };
                    export const SWIPE_SOURCE = { MANUAL: 'manual' };
                `,
            };
        }

        if (rel === 'scripts/popup.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const POPUP_TYPE = { TEXT: 1, CONFIRM: 2, INPUT: 3 };
                    export const POPUP_RESULT = { AFFIRMATIVE: 1, NEGATIVE: 0 };
                    export class Popup {}
                    export function callGenericPopup() {}
                `,
            };
        }

        if (rel === 'scripts/macros/macro-system.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const MacroCategory = { CHAT: 'chat' };
                    export const macros = {
                        envBuilder: { registerProvider() {} },
                        register() {},
                    };
                `,
            };
        }

        if (rel === 'scripts/sse-stream.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export default class EventSourceStream {}
                    export function getEventSourceStream() { return new EventSourceStream(); }
                `,
            };
        }

        if (rel === 'scripts/secrets.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const SECRET_KEYS = {};
                    export function readSecretState() { return {}; }
                    export function writeSecret() {}
                `,
            };
        }

        if (rel === 'scripts/instruct-mode.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const instruct_presets = [];
                    export function autoSelectInstructPreset() {}
                    export function selectContextPreset() {}
                    export function selectInstructPreset() {}
                    export function formatInstructModeChat(_, content) { return content; }
                    export function formatInstructModePrompt() { return ''; }
                    export function getInstructStoppingSequences() { return []; }
                `,
            };
        }

        if (rel === 'scripts/reasoning.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function extractReasoningFromData() { return ''; }
                    export function removeReasoningFromString(s) { return s; }
                `,
            };
        }

        if (rel === 'scripts/extensions/shared.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export async function countWebLlmTokens() { return 0; }
                    export async function generateWebLlmChatPrompt() { return ''; }
                    export async function getWebLlmContextSize() { return 1024; }
                    export function isWebLlmSupported() { return false; }
                `,
            };
        }

        if (rel === 'scripts/extensions/regex/engine.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const regex_placement = { USER_INPUT: 1, AI_OUTPUT: 2 };
                    export function getRegexedString(s) { return s; }
                `,
            };
        }

        if (rel === 'scripts/util/AbortReason.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const AbortReason = {};',
            };
        }

        if (rel === 'scripts/samplerSelect.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function getActiveManualApiSamplers() { return []; }
                    export function loadApiSelectedSamplers() {}
                    export function isSamplerManualPriorityEnabled() { return false; }
                `,
            };
        }

        if (rel === 'scripts/dom-handlers.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function restoreNumericInput() {} export function showNumericAdjustments() {}',
            };
        }

        if (rel === 'scripts/tauri/document-input-dispatch.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function onDocumentInput() {}',
            };
        }

        if (rel === 'scripts/sortable-list.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function initSortableList() {}',
            };
        }

        if (rel === 'scripts/util/user-facing-error.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function toUserFacingErrorText(err) { return String(err ?? ""); }',
            };
        }

        if (rel === 'scripts/chat-templates.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function deriveTemplatesFromChatTemplate() { return null; }',
            };
        }

        if (rel === 'scripts/util/preset-revision-store.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function capturePresetRevisions() {}',
            };
        }

        if (rel === 'tauri/main/services/drawer-runtime/drawer-hydrator.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function isDrawerHydrated() { return false; }
                    export function onDrawerHydrated() {}
                    export async function ensureDrawerHydrated() {}
                `,
            };
        }

        if (rel === 'tauri/main/services/lifecycle/lifecycle-flush-service.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function registerLifecycleFlushHandler() {}',
            };
        }

        if (rel === 'scripts/templates.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function cloneTemplateElement() { return globalThis.$("<div></div>"); }',
            };
        }

        if (rel === 'scripts/tauritavern/provider-replay.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function getChatCompletionRequestContext() { return {}; }',
            };
        }

        if (rel === 'scripts/RossAscends-mods.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function getMessageTimeStamp() { return ''; }
                    export function isMobile() { return false; }
                    export function dragElement() {}
                `,
            };
        }

        if (rel === 'scripts/chats.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function hideChatMessageRange() {}',
            };
        }

        if (rel === 'scripts/personas.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const user_avatar = "";',
            };
        }

        if (rel === 'scripts/action-loader-slashcommands.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function registerActionLoaderSlashCommands() {}',
            };
        }

        if (rel === 'scripts/backgrounds.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const background_settings = {};',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandParserError.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandParserError extends Error {}',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandClosure.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandClosure {}',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandClosureResult.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandClosureResult {}',
            };
        }

        if (rel === 'scripts/autocomplete/AutoComplete.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class AutoComplete {} export const AUTOCOMPLETE_STATE = {};',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandAbortController.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandAbortController {}',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandNamedArgumentAssignment.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandNamedArgumentAssignment {}',
            };
        }

        if (rel === 'scripts/tauritavern/ios-policy.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function getActiveIosPolicyCapabilities() { return {}; }',
            };
        }

        if (rel === 'scripts/tauri/ipc/character-ipc.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function createCharacter() {} export function editCharacterAvatar() {} export function mergeCharacterAttributes() {}',
            };
        }

        if (rel === 'scripts/tauritavern/agent/agent-generation-router.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function getAgentGenerationOptions() { return {}; }',
            };
        }

        if (rel === 'scripts/tauritavern/output-revision.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function reviseOutput() {}',
            };
        }

        if (rel === 'scripts/tauritavern/agent/agent-error-presenter.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function agentErrorMessage() { return ""; }',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandBreakController.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandBreakController {}',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandExecutionError.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandExecutionError extends Error {}',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandReturnHelper.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const slashCommandReturnHelper = { enumList: () => [], doReturn: v => v };',
            };
        }

        if (rel === 'scripts/util/AccountStorage.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const accountStorage = { getItem() { return null; }, setItem() {} };',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandDebugController.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandDebugController {}',
            };
        }

        if (rel === 'scripts/slash-commands/SlashCommandScope.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export class SlashCommandScope {}',
            };
        }

        if (rel === 'scripts/kai-settings.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const kai_settings = {};',
            };
        }

        if (rel === 'scripts/chat-payload-transport.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function normalizeChatFileName(name) { return String(name ?? ""); }',
            };
        }

        if (rel === 'tauri-bridge.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export async function invoke() { throw new Error("unexpected direct tauri-bridge invoke"); }',
            };
        }

        return {
            format: 'module',
            shortCircuit: true,
            source: 'export default {};',
        };
    },
});

const scriptStub = await import('../src/script.js');
const {
    decodeTextTokensAsync,
    getTokenizerBestMatch,
    tokenizers,
} = await import('../src/scripts/tokenizers.js');
const {
    BIAS_CACHE,
    getLogitBiasListResultAsync,
} = await import('../src/scripts/logit-bias.js');
const textgenSettingsMod = await import('../src/scripts/textgen-settings.js');
const {
    createTextGenGenerationData,
    createTextGenGenerationDataAsync,
    getTextGenGenerationData,
    textgen_types,
    textgenerationwebui_settings,
} = textgenSettingsMod;
const { TextCompletionService } = await import('../src/scripts/custom-request.js');
const { initDefaultSlashCommands } = await import('../src/scripts/slash-commands.js');
const { initLogprobs, saveLogprobsForActiveMessage } = await import('../src/scripts/logprobs.js');
const { countSourceTokens } = await import('../src/scripts/extensions/memory/index.js');

initDefaultSlashCommands();
initLogprobs();

test.after(() => {
    moduleHook.deregister();
    delete globalThis.__ttTokenizerBizState;
    if (originalSessionStorage === undefined) delete globalThis.sessionStorage;
    else globalThis.sessionStorage = originalSessionStorage;
    if (originalLocalStorage === undefined) delete globalThis.localStorage;
    else globalThis.localStorage = originalLocalStorage;
    if (originalWindow === undefined) delete globalThis.window;
    else globalThis.window = originalWindow;
    if (originalDocument === undefined) delete globalThis.document;
    else globalThis.document = originalDocument;
    if (originalDollar === undefined) delete globalThis.$;
    else globalThis.$ = originalDollar;
    if (originalToastr === undefined) delete globalThis.toastr;
    else globalThis.toastr = originalToastr;
});

function resetTestState() {
    hostInvokeCalls.length = 0;
    hostInvokeHandler = async () => ({});
    sessionStorageMap.clear();
    BIAS_CACHE.clear();
    testState.mainApi = 'textgenerationwebui';
    testState.onlineStatus = 'no_connection';
    testState.generatingApi = 'textgenerationwebui';
    testState.chat.length = 0;
    testState.emittedEvents.length = 0;
    testState.capturedTextCompletionRequests.length = 0;
    testState.presetsByType.clear();
    testState.powerUser.tokenizer = tokenizers.LLAMA;
    testState.powerUser.token_padding = 0;
    testState.powerUser.request_token_probabilities = false;
    testState.powerUser.smooth_streaming = false;
    testState.oaiSettings.openai_model = 'gpt-4o';
    testState.extensionSettings.memory.source = 'extras';
    testState.selectedTokenizerOption = { value: String(tokenizers.LLAMA), text: 'LLaMA' };
    testState.renderedLogprobsTokens = [];
    testState.logprobsViewVisible = false;
    textgenSettingsMod.textgenerationwebui_banned_in_macros.length = 0;
    textgenerationwebui_settings.type = textgen_types.OOBA;
    textgenerationwebui_settings.send_banned_tokens = false;
    textgenerationwebui_settings.banned_tokens = '';
    textgenerationwebui_settings.global_banned_tokens = '';
    textgenerationwebui_settings.logit_bias = [];
    scriptStub.__syncScriptState();
}

test('decodeTextTokensAsync decodes via decodeTokens IPC and skips IPC for unsupported tokenizers', async () => {
    resetTestState();

    hostInvokeHandler = async (command, args) => {
        if (command === 'decode_tokens') {
            if (args.dto.model === 'llama') {
                return { text: 'Hello world', chunks: ['Hello', ' world'] };
            }
            if (args.dto.model === 'gpt-4o') {
                return { text: 'OpenAI text', chunks: ['OpenAI', ' text'] };
            }
        }
        throw new Error(`Unexpected IPC command: ${command}`);
    };

    assert.deepEqual(await decodeTextTokensAsync(tokenizers.LLAMA, [101, 102]), {
        text: 'Hello world',
        chunks: ['Hello', ' world'],
    });
    assert.deepEqual(await decodeTextTokensAsync(tokenizers.OPENAI, [201, 202]), {
        text: 'OpenAI text',
        chunks: ['OpenAI', ' text'],
    });
    assert.deepEqual(hostInvokeCalls, [
        { command: 'decode_tokens', args: { dto: { model: 'llama', ids: [101, 102] } } },
        { command: 'decode_tokens', args: { dto: { model: 'gpt-4o', ids: [201, 202] } } },
    ]);

    const callsBeforeUnsupported = hostInvokeCalls.length;
    await withSilencedConsole(['warn'], async () => {
        assert.deepEqual(await decodeTextTokensAsync(tokenizers.NONE, [1, 2]), { text: '', chunks: [] });
        assert.deepEqual(await decodeTextTokensAsync(tokenizers.API_CURRENT, [1, 2]), { text: '', chunks: [] });
        assert.deepEqual(await decodeTextTokensAsync(tokenizers.API_TEXTGENERATIONWEBUI, [1, 2]), { text: '', chunks: [] });
        assert.deepEqual(await decodeTextTokensAsync(9999, [1, 2]), { text: '', chunks: [] });
        // Invalid token ids throw in decodeTokens validation and are caught cleanly
        assert.deepEqual(await decodeTextTokensAsync(tokenizers.LLAMA, [-1]), { text: '', chunks: [] });
    });
    assert.equal(hostInvokeCalls.length, callsBeforeUnsupported);
});

test('getLogitBiasListResultAsync handles verbatim, raw JSON ids, plain text, and single-entry rejection', async () => {
    resetTestState();

    const tokenMap = new Map([
        ['exact', [501, 502]],
        [' alpha', [601]],
    ]);

    hostInvokeHandler = async (command, args) => {
        assert.equal(command, 'encode_tokens');
        assert.equal(args.dto.model, 'llama');
        if (args.dto.text === ' broken') {
            throw new Error('tokenizer backend error');
        }
        const ids = [...(tokenMap.get(args.dto.text) ?? [])];
        return { ids, count: ids.length, chunks: [] };
    };

    const biasPreset = [
        { text: '   ', value: 1 },
        { text: '{exact}', value: 2.5 },
        { text: '[11, 12]', value: -10 },
        { text: '[bad-json]', value: -1 },
        { text: 'broken', value: -3 },
        { text: 'alpha', value: -5 },
    ];

    const result = await withSilencedConsole(['log', 'error'], () =>
        getLogitBiasListResultAsync(biasPreset, tokenizers.LLAMA, (bias, sequence) => ({ bias, sequence })),
    );

    assert.deepEqual(result, [
        { bias: 2.5, sequence: [501, 502] },
        { bias: -10, sequence: [11, 12] },
        { bias: -3, sequence: [] },
        { bias: -5, sequence: [601] },
    ]);
    assert.deepEqual(
        hostInvokeCalls.map(c => c.args.dto.text),
        ['exact', ' broken', ' alpha'],
    );
});

test('getTextGenGenerationData & createTextGenGenerationDataAsync resolve text bans and logit bias for standard and LLAMACPP payloads', async () => {
    resetTestState();

    const encodeMap = new Map([
        ['badword', [101, 102]],
        ['globalban', [103]],
        ['macroban', [104]],
        [' hello', [201, 202]],
        ['exact', [203]],
        ['llamaban', [301]],
        [' biasword', [401]],
        ['verbatimBias', [402]],
    ]);

    hostInvokeHandler = async (command, args) => {
        if (command === 'encode_tokens') {
            const ids = [...(encodeMap.get(args.dto.text) ?? [])];
            return { ids, count: ids.length, chunks: [] };
        }
        throw new Error(`Unexpected IPC command: ${command}`);
    };

    textgenerationwebui_settings.type = textgen_types.OOBA;
    textgenerationwebui_settings.send_banned_tokens = true;
    textgenerationwebui_settings.banned_tokens = 'badword\n"quoted phrase"\n[99, 100]';
    textgenerationwebui_settings.global_banned_tokens = 'globalban\n"global phrase"';
    textgenerationwebui_settings.logit_bias = [
        { text: 'hello', value: -5 },
        { text: '{exact}', value: 2.5 },
        { text: '[42]', value: -10 },
    ];
    textgenSettingsMod.textgenerationwebui_banned_in_macros.push('macroban');

    const standardParams = await withSilencedConsole(['log'], () =>
        getTextGenGenerationData('Prompt text', 128, false, false, null, 'normal'),
    );

    assert.equal(standardParams.custom_token_bans, '101,102,99,100,103,104');
    assert.deepEqual(standardParams.banned_strings, ['quoted phrase', 'global phrase']);
    assert.deepEqual(standardParams.logit_bias, {
        '201': -5,
        '202': -5,
        '203': 2.5,
        '42': -10,
    });
    assert.equal(textgenSettingsMod.textgenerationwebui_banned_in_macros.length, 0);
    assert.equal(testState.emittedEvents.length, 1);
    assert.equal(testState.emittedEvents[0].type, 'text_completion_settings_ready');
    assert.equal(testState.emittedEvents[0].args[0], standardParams);

    assert.deepEqual(
        hostInvokeCalls.map(c => ({ command: c.command, model: c.args.dto.model, text: c.args.dto.text })),
        [
            { command: 'encode_tokens', model: 'llama', text: 'badword' },
            { command: 'encode_tokens', model: 'llama', text: 'globalban' },
            { command: 'encode_tokens', model: 'llama', text: 'macroban' },
            { command: 'encode_tokens', model: 'llama', text: ' hello' },
            { command: 'encode_tokens', model: 'llama', text: 'exact' },
        ],
    );

    // Second generation turn: macro bans were consumed once and BIAS_CACHE avoids re-encoding logit bias
    hostInvokeCalls.length = 0;
    const secondTurnParams = await getTextGenGenerationData('Prompt 2', 128, false, false, null, 'normal');
    assert.equal(secondTurnParams.custom_token_bans, '101,102,99,100,103');
    assert.deepEqual(secondTurnParams.logit_bias, standardParams.logit_bias);
    assert.deepEqual(
        hostInvokeCalls.map(c => c.args.dto.text),
        ['badword', 'globalban'],
    );

    // LLAMACPP payload with custom settings object (must not read or poison shared BIAS_CACHE)
    hostInvokeCalls.length = 0;
    const llamaSettings = structuredClone(textgenerationwebui_settings);
    llamaSettings.type = textgen_types.LLAMACPP;
    llamaSettings.send_banned_tokens = true;
    llamaSettings.banned_tokens = 'llamaban\n"llama phrase"\n[88]';
    llamaSettings.global_banned_tokens = '';
    llamaSettings.logit_bias = [
        { text: 'biasword', value: -4 },
        { text: '{verbatimBias}', value: 3 },
        { text: '[77]', value: -8 },
    ];

    const llamaParams = await createTextGenGenerationDataAsync(llamaSettings, 'llama-model', 'Prompt 3', 64);
    assert.deepEqual(llamaParams.banned_strings, ['llama phrase']);
    assert.deepEqual(llamaParams.logit_bias, [
        [77, -8],
        [401, -4],
        [402, 3],
        [301, false],
        [88, false],
    ]);
    assert.deepEqual(
        hostInvokeCalls.map(c => c.args.dto.text),
        ['llamaban', ' biasword', 'verbatimBias'],
    );
    // Shared BIAS_CACHE still holds the global settings bias, untouched by custom settings
    assert.deepEqual(BIAS_CACHE.get('#textgenerationwebui_api-settings'), standardParams.logit_bias);

    // Sync createTextGenGenerationData must not poison BIAS_CACHE for subsequent async calls,
    // even when raw token IDs produce a non-empty partial result alongside text entries.
    BIAS_CACHE.clear();
    textgenerationwebui_settings.logit_bias = [
        { text: '[123]', value: 2 },
        { text: 'hello', value: -5 },
    ];
    const syncParams = createTextGenGenerationData(textgenerationwebui_settings, 'sync-model', 'Prompt 4', 32);
    assert.deepEqual(syncParams.logit_bias, { '123': 2 });
    assert.equal(BIAS_CACHE.has('#textgenerationwebui_api-settings'), false);

    hostInvokeCalls.length = 0;
    const recoveredAsyncParams = await getTextGenGenerationData('Prompt 5', 32, false, false, null, 'normal');
    assert.deepEqual(recoveredAsyncParams.logit_bias, { '123': 2, '201': -5, '202': -5 });
    assert.deepEqual(BIAS_CACHE.get('#textgenerationwebui_api-settings'), { '123': 2, '201': -5, '202': -5 });
});

test('TextCompletionService.presetToGeneratePayloadAsync and processRequest resolve preset bans and logit bias asynchronously', async () => {
    resetTestState();

    hostInvokeHandler = async (command, args) => {
        if (command === 'encode_tokens') {
            if (args.dto.text === 'forbid') return { ids: [701], count: 1, chunks: [] };
            if (args.dto.text === ' boost') return { ids: [702], count: 1, chunks: [] };
        }
        throw new Error(`Unexpected IPC command: ${command}`);
    };

    const preset = {
        temp: 0.7,
        genamt: 96,
        send_banned_tokens: true,
        banned_tokens: 'forbid',
        global_banned_tokens: '',
        logit_bias: [{ text: 'boost', value: 4 }],
    };

    const payload = await TextCompletionService.presetToGeneratePayloadAsync(
        preset,
        {},
        { prompt: 'Hello', api_type: textgen_types.LLAMACPP, model: 'test-model' },
    );
    assert.deepEqual(payload.logit_bias, [
        [702, 4],
        [701, false],
    ]);

    testState.presetsByType.set(TextCompletionService.TYPE, new Map([['custom-preset', preset]]));
    const response = await TextCompletionService.processRequest(
        {
            prompt: 'Process prompt',
            max_tokens: 64,
            api_type: textgen_types.LLAMACPP,
            api_server: 'http://127.0.0.1:8080',
        },
        { presetName: 'custom-preset' },
    );

    assert.deepEqual(response, { content: 'ok', reasoning: '' });
    assert.equal(testState.capturedTextCompletionRequests.length, 1);
    assert.deepEqual(testState.capturedTextCompletionRequests[0].logit_bias, [
        [702, 4],
        [701, false],
    ]);
});

test('slash-commands /trimtokens uses getTextTokensAsync + decodeTextTokensAsync and falls back cleanly when decode is empty', async () => {
    resetTestState();

    const trimTokensCommand = testState.registeredCommands.get('trimtokens');
    assert.ok(trimTokensCommand && typeof trimTokensCommand.callback === 'function', 'trimtokens command must be registered');

    hostInvokeHandler = async (command, args) => {
        if (command === 'count_text_tokens') {
            return { count: 6, fallback: false };
        }
        if (command === 'encode_tokens') {
            return { ids: [10, 20, 30, 40, 50, 60], count: 6, chunks: [] };
        }
        if (command === 'decode_tokens') {
            if (JSON.stringify(args.dto.ids) === JSON.stringify([10, 20])) {
                return { text: 'first two', chunks: ['first', ' two'] };
            }
            if (JSON.stringify(args.dto.ids) === JSON.stringify([50, 60])) {
                return { text: 'last two', chunks: ['last', ' two'] };
            }
        }
        if (command === 'encode_text_completion_tokens') {
            return { count: 4, ids: [1, 2, 3, 4] };
        }
        throw new Error(`Unexpected IPC command: ${command}`);
    };

    testState.selectedTokenizerOption = { value: String(tokenizers.LLAMA), text: 'LLaMA' };
    const startTrimmed = await trimTokensCommand.callback(
        { limit: '2', direction: 'start' },
        'one two three four five six',
    );
    assert.equal(startTrimmed, 'first two');

    const endTrimmed = await trimTokensCommand.callback(
        { limit: '2', direction: 'end' },
        'one two three four five six',
    );
    assert.equal(endTrimmed, 'last two');
    assert.ok(hostInvokeCalls.some(c => c.command === 'encode_tokens'));
    assert.ok(hostInvokeCalls.some(c => c.command === 'decode_tokens'));

    // Remote textgen tokenizer supports encoding but not decoding -> must estimate with matching
    // keep-ratio and direction (non-50% ratio catches inverted direction or inverted trim length)
    hostInvokeCalls.length = 0;
    hostInvokeHandler = async (command) => {
        if (command === 'count_text_tokens') {
            return { count: 10, fallback: false };
        }
        if (command === 'encode_text_completion_tokens') {
            return { count: 10, ids: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] };
        }
        throw new Error(`Unexpected IPC command: ${command}`);
    };
    testState.powerUser.tokenizer = tokenizers.API_TEXTGENERATIONWEBUI;
    testState.selectedTokenizerOption = {
        value: String(tokenizers.API_TEXTGENERATIONWEBUI),
        text: 'API (Text Completion)',
    };

    const rawText = 'abcdefghijklmnopqrst'; // length 20, tokenCount 10, limit 2 => keepLength 4
    const fallbackStartTrimmed = await withSilencedConsole(['warn'], () =>
        trimTokensCommand.callback({ limit: '2', direction: 'start' }, rawText),
    );
    assert.equal(fallbackStartTrimmed, 'abcd');

    const fallbackEndTrimmed = await withSilencedConsole(['warn'], () =>
        trimTokensCommand.callback({ limit: '2', direction: 'end' }, rawText),
    );
    assert.equal(fallbackEndTrimmed, 'qrst');
    assert.equal(hostInvokeCalls.some(c => c.command === 'decode_tokens'), false);
    assert.equal(hostInvokeCalls.some(c => c.command === 'encode_text_completion_tokens'), true);
});

test('logprobs saveLogprobsForActiveMessage commits supported backends synchronously and rejects removed NovelAI backend cleanly', async () => {
    resetTestState();

    const message = { name: 'Char', mes: 'Hello world', swipe_id: 0 };
    testState.chat.push(message);
    scriptStub.__syncScriptState();
    testState.logprobsViewVisible = true;

    // 1. Supported text-completion backend commits synchronously without invoking decode_tokens
    testState.generatingApi = 'textgenerationwebui';
    const syncLogprobs = [
        { token: 'Sync', topLogprobs: [['Sync', -0.05]] },
    ];
    const syncReturn = saveLogprobsForActiveMessage(syncLogprobs, null);
    assert.equal(syncReturn, undefined);
    assert.equal(hostInvokeCalls.length, 0);

    await scriptStub.eventSource.emit(scriptStub.event_types.CHAT_CHANGED);
    assert.deepEqual(testState.renderedLogprobsTokens, ['Sync']);

    // 2. Removed NovelAI backend does not map to a tokenizer, warns explicitly, never invokes decode_tokens,
    // and never pollutes rendered logprobs with undecoded numeric token IDs
    const novelMessage = { name: 'Char', mes: 'Novel output', swipe_id: 1 };
    testState.chat.push(novelMessage);
    scriptStub.__syncScriptState();
    testState.generatingApi = 'novel';
    assert.equal(getTokenizerBestMatch('novel'), tokenizers.NONE);

    const novelLogprobs = [
        { token: 101, topLogprobs: [[101, -0.1], [202, -1.2]] },
    ];
    const novelReturn = await withSilencedConsole(['warn'], () =>
        saveLogprobsForActiveMessage(/** @type {any} */ (novelLogprobs), 'Prefix '),
    );
    assert.equal(novelReturn, undefined);
    assert.equal(hostInvokeCalls.length, 0);

    await scriptStub.eventSource.emit(scriptStub.event_types.CHAT_CHANGED);
    assert.deepEqual(testState.renderedLogprobsTokens, []);

    // 3. Real production getTokenizerBestMatch -> decodeTextTokensAsync IPC path (no tokenizer override)
    testState.onlineStatus = 'llama-3-8b-instruct';
    scriptStub.__syncScriptState();
    const matchedTokenizer = getTokenizerBestMatch('textgenerationwebui');
    assert.equal(matchedTokenizer, tokenizers.LLAMA3);

    hostInvokeHandler = async (command, args) => {
        assert.equal(command, 'decode_tokens');
        assert.deepEqual(args.dto, { model: 'llama3', ids: [101, 202] });
        return { text: 'Hello world', chunks: ['Hello', ' world'] };
    };
    const decoded = await decodeTextTokensAsync(matchedTokenizer, [101, 202]);
    assert.deepEqual(decoded, { text: 'Hello world', chunks: ['Hello', ' world'] });
});

test('extensions/memory countSourceTokens uses async GPT2 encoding and includes padding for Extras source', async () => {
    resetTestState();

    testState.extensionSettings.memory.source = 'extras';
    hostInvokeHandler = async (command, args) => {
        assert.equal(command, 'encode_tokens');
        assert.deepEqual(args.dto, { model: 'gpt2', text: 'Summarize this memory snippet' });
        return { ids: [10, 20, 30, 40, 50], count: 5, chunks: [] };
    };

    const countWithPadding = await countSourceTokens('Summarize this memory snippet', 16);
    assert.equal(countWithPadding, 21);

    const countWithoutPadding = await countSourceTokens('Summarize this memory snippet');
    assert.equal(countWithoutPadding, 5);
    assert.equal(hostInvokeCalls.length, 2);
});
