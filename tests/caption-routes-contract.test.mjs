import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { registerHooks } from 'node:module';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

import {
    CAPTION_SOURCES,
    CAPTION_UNAVAILABLE_MESSAGE,
    CaptionRequestError,
    createCaptionIpc,
    MULTIMODAL_MODEL_PROVIDERS,
} from '../src/scripts/tauri/ipc/caption-ipc.js';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SRC_ROOT = path.join(REPO_ROOT, 'src');
const CAPTION_SETTINGS_HTML_PATH = path.join(SRC_ROOT, 'scripts', 'extensions', 'caption', 'settings.html');

const IMAGE = 'data:image/png;base64,AAAA';

function createCaptionClient(invokeChatCompletion, listModels = async () => ({ data: [] })) {
    return createCaptionIpc({ invokeChatCompletion, listModels });
}

test('caption IPC delegates supported providers to quiet multimodal chat completion', async () => {
    const calls = [];
    const client = createCaptionClient(async (dto, signal) => {
        calls.push({ dto, signal });
        return {
            choices: [{ message: { content: `  ${dto.chat_completion_source} caption  ` } }],
        };
    });
    const signal = {};
    const cases = [
        ['openai', 'openai', 'openai'],
        ['openrouter', 'openai', 'openrouter'],
        ['custom', 'openai', 'custom'],
        ['anthropic', 'anthropic', 'claude'],
        ['google', 'google', 'makersuite'],
        ['vertexai', 'google', 'vertexai'],
        ['cohere', 'openai', 'cohere'],
        ['groq', 'openai', 'groq'],
        ['mistral', 'openai', 'mistralai'],
        ['xai', 'openai', 'xai'],
        ['moonshot', 'openai', 'moonshot'],
        ['nanogpt', 'openai', 'nanogpt'],
        ['chutes', 'openai', 'chutes'],
        ['electronhub', 'openai', 'electronhub'],
        ['pollinations', 'openai', 'pollinations'],
        ['workers_ai', 'openai', 'workers_ai'],
        ['zai', 'openai', 'zai'],
    ];

    for (const [api, group, source] of cases) {
        const result = await client.captionImage(
            group,
            {
                api,
                image: IMAGE,
                prompt: 'Describe this image.',
                model: `${api}-model`,
                reverse_proxy: 'https://proxy.example/v1',
                proxy_password: 'proxy-secret',
                server_url: 'https://custom.example/v1',
                custom_include_headers: { 'X-Test': 'yes' },
                custom_include_body: { temperature: 0.2 },
                custom_exclude_body: ['seed'],
                vertexai_auth_mode: 'full',
                vertexai_region: 'us-central1',
                vertexai_express_project_id: 'project-id',
                zai_endpoint: 'coding',
                workers_ai_account_id: 'account-id',
                moonshot_endpoint: 'cn',
                pollinations_endpoint: 'anonymous',
            },
            { signal },
        );

        assert.deepEqual(result, { caption: `${source} caption` }, api);
        const call = calls.at(-1);
        assert.equal(call.signal, signal, api);
        assert.equal(call.dto.chat_completion_source, source, api);
        assert.equal(call.dto.model, `${api}-model`, api);
        assert.equal(call.dto.type, 'quiet', api);
        assert.equal(call.dto.stream, false, api);
        assert.equal(call.dto.messages[0].role, 'user', api);
        assert.equal(call.dto.messages[0].content.length, 2, api);
    }

    const bySource = Object.fromEntries(calls.map(({ dto }) => [dto.chat_completion_source, dto]));
    assert.equal(bySource.claude.messages[0].content[0].type, 'image_url');
    assert.equal(bySource.claude.max_tokens, 4096);
    assert.equal(bySource.custom.custom_url, 'https://custom.example/v1');
    assert.equal(bySource.custom.custom_api_format, 'openai_compat');
    assert.deepEqual(bySource.custom.custom_include_headers, { 'X-Test': 'yes' });
    assert.equal(bySource.vertexai.vertexai_auth_mode, 'full');
    assert.equal(bySource.vertexai.vertexai_region, 'us-central1');
    assert.equal(bySource.workers_ai.workers_ai_account_id, 'account-id');
    assert.equal(bySource.moonshot.moonshot_endpoint, 'cn');
    assert.equal(bySource.pollinations.pollinations_endpoint, 'anonymous');
    assert.equal(bySource.zai.zai_endpoint, 'coding');
    assert.equal(bySource.zai.max_tokens, 4096);
});

test('caption IPC accepts direct provider names as the first argument', async () => {
    const calls = [];
    const client = createCaptionClient(async (dto) => {
        calls.push(dto);
        return { choices: [{ message: { content: 'direct provider caption' } }] };
    });

    const result = await client.captionImage('zai', {
        image: IMAGE,
        prompt: 'Describe.',
        model: 'glm-4v',
        zai_endpoint: 'coding',
    });

    assert.deepEqual(result, { caption: 'direct provider caption' });
    assert.equal(calls[0].chat_completion_source, 'zai');
    assert.equal(calls[0].zai_endpoint, 'coding');
    assert.equal(calls[0].max_tokens, 4096);
});

test('caption IPC rejects unsupported sources and invalid media before invoking Rust', async () => {
    let invokeCount = 0;
    const client = createCaptionClient(async () => {
        invokeCount += 1;
        return { choices: [{ message: { content: 'caption' } }] };
    });

    for (const provider of ['extra', 'horde', 'ollama']) {
        await assert.rejects(
            client.captionImage(provider, {}),
            (error) => error instanceof CaptionRequestError
                && error.status === 501
                && error.message === CAPTION_UNAVAILABLE_MESSAGE,
            provider,
        );
    }

    await assert.rejects(
        client.captionImage('openai', { api: 'aimlapi', image: IMAGE, prompt: 'Describe.', model: 'gpt-4o' }),
        (error) => error instanceof CaptionRequestError
            && error.status === 501
            && /aimlapi/.test(error.message),
    );

    await assert.rejects(
        client.captionImage('openai', { api: 'openai', image: 'AAAA', prompt: 'Describe.', model: 'gpt-4o' }),
        (error) => error instanceof CaptionRequestError && error.status === 400,
    );

    await assert.rejects(
        client.captionImage('openai', { api: 'openai', image: 'data:video/mp4;base64,AAAA', prompt: 'Describe.', model: 'gpt-4o' }),
        (error) => error instanceof CaptionRequestError && error.status === 400,
    );

    await assert.rejects(
        client.captionImage('openai', { api: 'anthropic', image: IMAGE, prompt: 'Describe.', model: 'claude' }),
        (error) => error instanceof CaptionRequestError && error.status === 400,
    );
    assert.equal(invokeCount, 0);
});

test('caption IPC preserves video parts, aborts on cancellation, and fails with 502 on missing or failed model output', async () => {
    let nextResult = {
        choices: [{ message: { content: 'video caption' } }],
    };
    const calls = [];
    const client = createCaptionClient(async (dto) => {
        calls.push(dto);
        if (nextResult instanceof Error || (nextResult && typeof nextResult === 'object' && 'Cancelled' in nextResult)) {
            throw nextResult;
        }
        return nextResult;
    });
    const body = {
        api: 'zai',
        image: 'data:video/mp4;base64,AAAA',
        prompt: 'Describe this video.',
        model: 'glm-4v',
    };

    const success = await client.captionImage('openai', body);
    assert.deepEqual(success, { caption: 'video caption' });
    assert.equal(calls[0].messages[0].content[1].type, 'video_url');

    const originalConsoleError = console.error;
    console.error = () => {};
    try {
        nextResult = { choices: [{ message: { content: '' } }] };
        await assert.rejects(
            client.captionImage('openai', body),
            (error) => error instanceof CaptionRequestError
                && error.status === 502
                && /missing assistant text/.test(error.message),
        );

        nextResult = new Error('provider unavailable');
        await assert.rejects(
            client.captionImage('openai', body),
            (error) => error instanceof CaptionRequestError
                && error.status === 502
                && error.message === 'provider unavailable'
                && error.payload?.error?.message === 'provider unavailable',
        );
    } finally {
        console.error = originalConsoleError;
    }

    nextResult = { Cancelled: 'User cancelled captioning' };
    await assert.rejects(
        client.captionImage('openai', body),
        { name: 'AbortError' },
    );
});

test('listMultimodalModels lists vision models for supported providers and rejects unsupported ones with 404', async () => {
    const requests = [];
    const client = createCaptionClient(async () => {
        throw new Error('captioning is not expected');
    }, async (dto) => {
        requests.push(dto);
        if (dto.chat_completion_source === 'openrouter') {
            return {
                data: [
                    { id: 'vision', architecture: { input_modalities: ['text', 'image'] } },
                    { id: 'text', architecture: { input_modalities: ['text'] } },
                ],
            };
        }
        if (dto.chat_completion_source === 'mistralai') {
            return {
                data: [
                    { id: 'pixtral', capabilities: { vision: true } },
                    { id: 'mistral-small', capabilities: { vision: false } },
                ],
            };
        }
        return {
            data: [
                { id: 'kimi-vision', supports_image_in: true },
                { id: 'kimi', supports_image_in: false },
            ],
        };
    });

    assert.deepEqual(await client.listMultimodalModels('openrouter', {}), ['vision']);
    assert.deepEqual(await client.listMultimodalModels('mistral', {}), ['pixtral']);
    assert.deepEqual(await client.listMultimodalModels('moonshot', { moonshot_endpoint: 'cn' }), ['kimi-vision']);

    await assert.rejects(
        client.listMultimodalModels('aimlapi', {}),
        (error) => error instanceof CaptionRequestError && error.status === 404,
    );

    assert.deepEqual(requests, [
        { chat_completion_source: 'openrouter' },
        { chat_completion_source: 'mistralai' },
        { moonshot_endpoint: 'cn', chat_completion_source: 'moonshot' },
    ]);
});

/**
 * Extracts `<option>` tags inside a specific `<select id="...">` from HTML text.
 * @param {string} html
 * @param {string} selectId
 * @returns {Array<{ value: string; dataType: string | null; label: string }>}
 */
function parseSelectOptions(html, selectId) {
    const selectRegex = new RegExp(`<select[^>]*id="${selectId}"[^>]*>([\\s\\S]*?)<\\/select>`, 'i');
    const match = selectRegex.exec(html);
    assert.ok(match, `Expected <select id="${selectId}"> in caption/settings.html`);
    const body = match[1];
    const options = [];
    const optionRegex = /<option([^>]*)>([\s\S]*?)<\/option>/gi;
    let optMatch;
    while ((optMatch = optionRegex.exec(body)) !== null) {
        const attrs = optMatch[1];
        const valueMatch = /\bvalue="([^"]*)"/i.exec(attrs);
        const typeMatch = /\bdata-type="([^"]*)"/i.exec(attrs);
        options.push({
            value: valueMatch ? valueMatch[1] : '',
            dataType: typeMatch ? typeMatch[1] : null,
            label: optMatch[2].trim(),
        });
    }
    return options;
}

/**
 * Extracts all `data-type="..."` provider tokens anywhere in HTML text.
 * @param {string} html
 * @returns {string[]}
 */
function parseAllDataTypes(html) {
    const found = [];
    const attrRegex = /\bdata-type="([^"]+)"/gi;
    let match;
    while ((match = attrRegex.exec(html)) !== null) {
        for (const token of match[1].split(',')) {
            const trimmed = token.trim();
            if (trimmed) {
                found.push(trimmed);
            }
        }
    }
    return found;
}

test('caption/settings.html exposes only host-supported providers and no retired 501 sources', async () => {
    const html = await readFile(CAPTION_SETTINGS_HTML_PATH, 'utf8');
    const supportedApis = Object.keys(CAPTION_SOURCES).sort();
    const retiredProviders = [
        'extra',
        'extras',
        'horde',
        'local',
        'ollama',
        'ooba',
        'koboldcpp',
        'llamacpp',
        'vllm',
        'aimlapi',
    ];

    const sourceOptions = parseSelectOptions(html, 'caption_source').map(o => o.value);
    assert.deepEqual(sourceOptions, ['multimodal']);

    const apiOptions = parseSelectOptions(html, 'caption_multimodal_api').map(o => o.value);
    assert.deepEqual([...apiOptions].sort(), supportedApis);

    const modelOptions = parseSelectOptions(html, 'caption_multimodal_model');
    const staticModelProviders = new Set(modelOptions.map(o => o.dataType).filter(Boolean));
    const dynamicModelProviders = new Set(Object.keys(MULTIMODAL_MODEL_PROVIDERS));
    const allModelProviders = new Set([...staticModelProviders, ...dynamicModelProviders]);
    assert.deepEqual([...allModelProviders].sort(), supportedApis);

    const allDataTypes = new Set(parseAllDataTypes(html));
    for (const provider of allDataTypes) {
        assert.ok(
            Object.prototype.hasOwnProperty.call(CAPTION_SOURCES, provider),
            `Unexpected unsupported data-type="${provider}" in caption/settings.html`,
        );
    }

    for (const retired of retiredProviders) {
        assert.ok(!sourceOptions.includes(retired), `Retired source "${retired}" must not appear in #caption_source`);
        assert.ok(!apiOptions.includes(retired), `Retired provider "${retired}" must not appear in #caption_multimodal_api`);
        assert.ok(!allDataTypes.has(retired), `Retired provider "${retired}" must not appear in any data-type attribute`);
    }

    assert.doesNotMatch(html, /id="caption_ollama_custom_model"/);
    assert.doesNotMatch(html, /id="caption_altEndpoint_url"/);
    assert.match(html, /<div data-type="custom">[\s\S]*?id="caption_custom_model"/);
});

let nextCaptionHarnessId = 1;

/**
 * Installs a scoped ESM hook harness to execute real `shared.js` and `caption/index.js`
 * against controllable stubs without network or browser runtime.
 */
function createCaptionExtensionHarness(settingsHtml) {
    const harnessId = nextCaptionHarnessId++;
    const stubPrefix = `caption-stub-${harnessId}:`;
    const state = {
        extensionSettings: { caption: {} },
        oaiSettings: {
            custom_url: 'https://custom.example/v1',
            custom_model: 'default-custom-model',
            reverse_proxy: '',
            proxy_password: '',
            zai_endpoint: 'common',
            pollinations_endpoint: 'authenticated',
            workers_ai_account_id: '',
            moonshot_endpoint: 'global',
            vertexai_auth_mode: 'express',
            vertexai_region: 'global',
            vertexai_express_project_id: '',
        },
        captionImageCalls: [],
        listModelsCalls: [],
        warnings: [],
        errors: [],
        commands: new Map(),
        eventListeners: new Map(),
        saveSettingsCount: 0,
        imgFileClickCount: 0,
        chat: [],
        captionSources: CAPTION_SOURCES,
        captionUnavailableMessage: CAPTION_UNAVAILABLE_MESSAGE,
        multimodalModelProviders: MULTIMODAL_MODEL_PROVIDERS,
    };
    globalThis.__ttCaptionContractState = state;

    const sharedPath = path.join(SRC_ROOT, 'scripts', 'extensions', 'shared.js');
    const captionIndexPath = path.join(SRC_ROOT, 'scripts', 'extensions', 'caption', 'index.js');
    const captionIpcPath = path.join(SRC_ROOT, 'scripts', 'tauri', 'ipc', 'caption-ipc.js');
    const realPaths = new Set([sharedPath, captionIndexPath]);

    const hook = registerHooks({
        resolve(specifier, context, nextResolve) {
            if (specifier.startsWith(stubPrefix)) {
                return { url: specifier, shortCircuit: true };
            }
            const resolved = nextResolve(specifier, context);
            if (!resolved.url.startsWith('file:')) {
                return resolved;
            }
            const filePath = fileURLToPath(resolved.url);
            if (realPaths.has(filePath)) {
                const url = new URL(resolved.url);
                url.searchParams.set('h', String(harnessId));
                return { url: url.href, shortCircuit: true };
            }
            if (filePath === captionIpcPath) {
                return { url: `${stubPrefix}caption-ipc`, shortCircuit: true };
            }
            if (filePath.startsWith(SRC_ROOT + path.sep)) {
                return {
                    url: `${stubPrefix}${path.relative(SRC_ROOT, filePath).replaceAll(path.sep, '/')}`,
                    shortCircuit: true,
                };
            }
            return resolved;
        },
        load(url, context, nextLoad) {
            if (!url.startsWith(stubPrefix)) {
                return nextLoad(url, context);
            }
            const key = url.slice(stubPrefix.length);
            switch (key) {
                case 'caption-ipc':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const CAPTION_SOURCES = globalThis.__ttCaptionContractState.captionSources;
                            export const CAPTION_UNAVAILABLE_MESSAGE = globalThis.__ttCaptionContractState.captionUnavailableMessage;
                            export const MULTIMODAL_MODEL_PROVIDERS = globalThis.__ttCaptionContractState.multimodalModelProviders;
                            export async function captionImage(provider, payload, options) {
                                globalThis.__ttCaptionContractState.captionImageCalls.push({ provider, payload, options });
                                return { caption: 'stub caption for ' + provider };
                            }
                            export async function listMultimodalModels(provider, payload) {
                                globalThis.__ttCaptionContractState.listModelsCalls.push({ provider, payload });
                                return [];
                            }
                        `,
                    };
                case 'scripts/extensions.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const extension_settings = globalThis.__ttCaptionContractState.extensionSettings;
                            export async function openThirdPartyExtensionMenu() {
                                throw new Error('Unexpected extension installation during captioning');
                            }
                            export function getContext() {
                                return {
                                    chat: globalThis.__ttCaptionContractState.chat,
                                    name1: 'User',
                                    name2: 'Char',
                                    addOneMessage() {},
                                    async saveChat() {},
                                    scrollOnMediaLoad() {},
                                };
                            }
                            export async function renderExtensionTemplateAsync() {
                                return ${JSON.stringify(settingsHtml)};
                            }
                        `,
                    };
                case 'scripts/openai.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const oai_settings = globalThis.__ttCaptionContractState.oaiSettings;
                            export const POLLINATIONS_ENDPOINT = { AUTHENTICATED: 'authenticated' };
                            export const ZAI_ENDPOINT = { COMMON: 'common' };
                            export const proxies = [];
                            export function applyAdditionalParametersToRequest() {}
                        `,
                    };
                case 'scripts/utils.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export async function createThumbnail(img) { return img; }
                            export function isValidUrl() { return false; }
                            export async function ensureImageFormatSupported(file) { return file; }
                            export async function getBase64Async() { return ${JSON.stringify(IMAGE)}; }
                            export function getFileExtension() { return 'png'; }
                            export function isTrueBoolean(v) { return v === true || v === 'true'; }
                            export async function saveBase64AsFile() { return '/img.png'; }
                        `,
                    };
                case 'scripts/i18n.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: 'export function t(strings, ...values) { return String.raw({ raw: strings }, ...values); }',
                    };
                case 'scripts/tokenizers.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: 'export async function getTokenCountAsync() { return 0; }',
                    };
                case 'scripts/RossAscends-mods.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: 'export function getMessageTimeStamp() { return "2026-01-01"; }',
                    };
                case 'scripts/constants.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const MEDIA_DISPLAY = { GALLERY: 'gallery' };
                            export const MEDIA_SOURCE = { CAPTIONED: 'captioned', UPLOAD: 'upload' };
                            export const MEDIA_TYPE = { IMAGE: 'image', VIDEO: 'video', AUDIO: 'audio', getFromMime: () => 'image' };
                            export const SCROLL_BEHAVIOR = { KEEP: 'keep' };
                        `,
                    };
                case 'scripts/popup.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const POPUP_TYPE = { INPUT: 'input' };
                            export const Popup = { show: { input: async (_a, _b, v) => v } };
                            export async function callGenericPopup(_a, _b, v) { return v; }
                        `,
                    };
                case 'scripts/slash-commands/SlashCommandParser.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const SlashCommandParser = {
                                addCommandObject(cmd) {
                                    globalThis.__ttCaptionContractState.commands.set(cmd.name, cmd);
                                },
                            };
                        `,
                    };
                case 'scripts/slash-commands/SlashCommand.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: 'export const SlashCommand = { fromProps: (props) => props };',
                    };
                case 'scripts/slash-commands/SlashCommandArgument.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const ARGUMENT_TYPE = { BOOLEAN: 'boolean', NUMBER: 'number', STRING: 'string' };
                            export class SlashCommandArgument {}
                            export class SlashCommandNamedArgument {
                                static fromProps(props) { return props; }
                            }
                        `,
                    };
                case 'scripts/slash-commands/SlashCommandCommonEnumsProvider.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: 'export const commonEnumProviders = { messages: () => () => [], messageMedia: () => () => [] };',
                    };
                case 'script.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const CONNECT_API_MAP = {};
                            export function createModelIcon() { return null; }
                            export const chat_metadata = { tainted: false };
                            export const event_types = { MESSAGE_SENT: 'message_sent', USER_MESSAGE_RENDERED: 'user_rendered', MESSAGE_FILE_EMBEDDED: 'file_embedded' };
                            export const eventSource = {
                                on(type, fn) {
                                    const list = globalThis.__ttCaptionContractState.eventListeners.get(type) ?? [];
                                    list.push(fn);
                                    globalThis.__ttCaptionContractState.eventListeners.set(type, list);
                                },
                                async emit() {},
                            };
                            export async function appendMediaToMessage() {}
                            export async function saveChatConditional() {}
                            export function saveSettingsDebounced() { globalThis.__ttCaptionContractState.saveSettingsCount += 1; }
                            export function substituteParamsExtended(tpl, params) { return tpl.replace(/\\{\\{caption\\}\\}/gi, params.caption ?? ''); }
                            export async function withChatSurfaceStructureMutation(fn) { return await fn(); }
                        `,
                    };
                case 'tauri/main/adapters/st/host-availability.js':
                    return {
                        format: 'module',
                        shortCircuit: true,
                        source: `
                            export const chatCompletionSources = { isAvailable: () => true };
                            export function isMainApiAvailable() { return true; }
                        `,
                    };
                default:
                    return { format: 'module', shortCircuit: true, source: 'export {};' };
            }
        },
    });

    return { state, hook, sharedPath, captionIndexPath };
}

/**
 * Minimal select/element/jQuery harness faithfully mirroring HTMLSelectElement behavior
 * (setting `.val(missing)` clears selection to empty string if no matching `<option>` exists).
 */
function createCaptionDomHarness(settingsHtml, state) {
    class FakeOption {
        constructor({ value = '', textContent = '', dataType = null, disabled = false, selected = false } = {}) {
            this.tagName = 'OPTION';
            this.value = value;
            this.textContent = textContent;
            this.disabled = disabled;
            this.selected = selected;
            this.visible = true;
            this.dataset = {};
            this.attributes = new Map();
            if (dataType !== null) {
                this.dataset.type = dataType;
                this.attributes.set('data-type', dataType);
            }
        }
        setAttribute(name, value) {
            this.attributes.set(name, String(value));
            if (name.startsWith('data-')) {
                const camel = name.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
                this.dataset[camel] = String(value);
            }
        }
        getAttribute(name) {
            return this.attributes.get(name) ?? null;
        }
    }

    class FakeElement {
        constructor(id, { tagName = 'DIV', dataType = null } = {}) {
            this.id = id;
            this.tagName = tagName;
            this.value = '';
            this.checked = false;
            this.visible = true;
            this.hidden = false;
            this.options = [];
            this.listeners = new Map();
            this.classes = new Set();
            this.attributes = new Map();
            if (dataType !== null) {
                this.attributes.set('data-type', dataType);
            }
        }
        add(option) {
            this.options.push(option);
        }
        getAttribute(name) {
            return this.attributes.get(name) ?? null;
        }
        setAttribute(name, value) {
            this.attributes.set(name, String(value));
        }
        addEventListener(type, fn) {
            const list = this.listeners.get(type) ?? [];
            list.push(fn);
            this.listeners.set(type, list);
        }
        appendChild(child) {
            if (child.id) {
                elementsById.set(child.id, child);
            }
        }
        click() {
            if (this.id === 'img_file') {
                state.imgFileClickCount += 1;
            }
        }
    }

    class FakeSelectElement extends FakeElement {
        constructor(id, parsedOptions) {
            super(id, { tagName: 'SELECT' });
            this.options = parsedOptions.map(opt => new FakeOption({
                value: opt.value,
                textContent: opt.label,
                dataType: opt.dataType,
            }));
            if (this.options.length > 0) {
                this.options[0].selected = true;
                this.value = this.options[0].value;
            }
        }
        getSelectedOption() {
            return this.options.find(opt => opt.selected) ?? null;
        }
        setValue(nextVal) {
            const target = String(nextVal ?? '');
            let matched = null;
            for (const opt of this.options) {
                if (!matched && opt.value === target) {
                    opt.selected = true;
                    matched = opt;
                } else {
                    opt.selected = false;
                }
            }
            this.value = matched ? matched.value : '';
        }
    }

    const elementsById = new Map();
    const multimodalDataTypeElements = [];

    const sourceSelect = new FakeSelectElement('caption_source', parseSelectOptions(settingsHtml, 'caption_source'));
    const apiSelect = new FakeSelectElement('caption_multimodal_api', parseSelectOptions(settingsHtml, 'caption_multimodal_api'));
    const modelSelect = new FakeSelectElement('caption_multimodal_model', parseSelectOptions(settingsHtml, 'caption_multimodal_model'));
    elementsById.set('caption_source', sourceSelect);
    elementsById.set('caption_multimodal_api', apiSelect);
    elementsById.set('caption_multimodal_model', modelSelect);

    for (const opt of modelSelect.options) {
        if (opt.getAttribute('data-type')) {
            multimodalDataTypeElements.push(opt);
        }
    }
    const customBlock = new FakeElement('caption_custom_block', { dataType: 'custom' });
    const proxyLabel = new FakeElement('caption_proxy_label', {
        dataType: 'openai,anthropic,google,vertexai,mistral,xai,zai,moonshot',
    });
    multimodalDataTypeElements.push(customBlock, proxyLabel);

    for (const id of [
        'caption_container',
        'caption_wand_container',
        'form_sheld',
        'caption_multimodal_block',
        'caption_prompt_block',
        'caption_refine_mode',
        'caption_allow_reverse_proxy',
        'caption_prompt_ask',
        'caption_auto_mode',
        'caption_prompt',
        'caption_template',
        'caption_show_in_chat',
        'caption_custom_model',
        'caption_refresh_models',
    ]) {
        elementsById.set(id, new FakeElement(id));
    }

    function wrap(items) {
        const list = Array.isArray(items) ? items.filter(Boolean) : [items].filter(Boolean);
        return {
            length: list.length,
            [Symbol.iterator]: () => list[Symbol.iterator](),
            append(child) {
                if (child && typeof child === 'object' && Array.isArray(child._items)) {
                    for (const el of child._items) {
                        if (el.id) elementsById.set(el.id, el);
                    }
                }
                return this;
            },
            prepend(option) {
                for (const el of list) {
                    if (el instanceof FakeSelectElement) {
                        if (option.selected) {
                            for (const existing of el.options) existing.selected = false;
                            el.value = option.value;
                        }
                        el.options.unshift(option);
                    }
                }
                return this;
            },
            find(selector) {
                const matched = [];
                for (const el of list) {
                    if (el instanceof FakeSelectElement) {
                        const placeholderMatch = /^option\[data-unsupported-placeholder="true"\]$/.test(selector);
                        if (placeholderMatch) {
                            matched.push(...el.options.filter(o => o.getAttribute('data-unsupported-placeholder') === 'true'));
                            continue;
                        }
                        const typeMatch = /^option\[data-type="([^"]+)"\]$/.exec(selector);
                        if (typeMatch) {
                            matched.push(...el.options.filter(o => o.getAttribute('data-type') === typeMatch[1]));
                        }
                    }
                }
                const result = wrap(matched);
                result.remove = () => {
                    for (const el of list) {
                        if (el instanceof FakeSelectElement) {
                            el.options = el.options.filter(o => !matched.includes(o));
                        }
                    }
                    return result;
                };
                return result;
            },
            filter(predicate) {
                return wrap(list.filter((el, idx) => predicate(idx, el)));
            },
            first() {
                return wrap(list.length > 0 ? [list[0]] : []);
            },
            each(callback) {
                for (let idx = 0; idx < list.length; idx += 1) {
                    callback.call(list[idx], idx, list[idx]);
                }
                return this;
            },
            data(key) {
                const el = list[0];
                return el?.getAttribute?.(`data-${key}`);
            },
            val(nextVal) {
                if (arguments.length === 0) {
                    return list[0]?.value;
                }
                for (const el of list) {
                    if (el instanceof FakeSelectElement) {
                        el.setValue(nextVal);
                    } else if (el) {
                        el.value = String(nextVal ?? '');
                    }
                }
                return this;
            },
            prop(name, nextVal) {
                if (arguments.length === 1) {
                    return list[0]?.[name];
                }
                for (const el of list) {
                    el[name] = nextVal;
                }
                return this;
            },
            toggle(show) {
                for (const el of list) {
                    el.visible = Boolean(show);
                }
                return this;
            },
            on(eventName, handlerOrSelector, maybeHandler) {
                const handler = typeof handlerOrSelector === 'function' ? handlerOrSelector : maybeHandler;
                for (const el of list) {
                    if (el && typeof el.addEventListener === 'function') {
                        el.addEventListener(eventName, handler);
                    }
                }
                return this;
            },
            async trigger(eventName) {
                for (const el of list) {
                    if (eventName === 'click' && el.id === 'img_file') {
                        state.imgFileClickCount += 1;
                    }
                    const handlers = el?.listeners?.get(eventName) ?? [];
                    for (const handler of handlers) {
                        await handler.call(el);
                    }
                }
                return this;
            },
            addClass(cls) {
                for (const el of list) el?.classes?.add(cls);
                return this;
            },
            removeClass(cls) {
                for (const el of list) el?.classes?.delete(cls);
                return this;
            },
            _items: list,
        };
    }

    function $(selector) {
        if (typeof selector === 'string') {
            if (selector.trim().startsWith('<')) {
                const idMatch = /\bid="([^"]+)"/.exec(selector);
                const el = new FakeElement(idMatch ? idMatch[1] : '');
                if (el.id) elementsById.set(el.id, el);
                return wrap(el);
            }
            if (selector === '#caption_multimodal_block [data-type]') {
                return wrap(multimodalDataTypeElements);
            }
            if (selector.startsWith('#') && !selector.includes(' ')) {
                return wrap(elementsById.get(selector.slice(1)) ?? null);
            }
            return wrap([]);
        }
        if (selector && typeof selector === 'object' && Array.isArray(selector._items)) {
            return selector;
        }
        return wrap(selector);
    }

    const fakeDocument = {
        body: { classList: { add() {} } },
        getElementById(id) {
            return elementsById.get(id) ?? null;
        },
        createElement(tag) {
            if (tag.toLowerCase() === 'option') {
                return new FakeOption();
            }
            return new FakeElement('', { tagName: tag.toUpperCase() });
        },
        addEventListener() {},
    };

    return {
        $,
        fakeDocument,
        FakeSelectElement,
        elementsById,
        sourceSelect,
        apiSelect,
        modelSelect,
        customBlock,
    };
}

test('getMultimodalCaption warns and blocks retired caption providers before calling caption IPC', async () => {
    const settingsHtml = await readFile(CAPTION_SETTINGS_HTML_PATH, 'utf8');
    const { state, hook, sharedPath } = createCaptionExtensionHarness(settingsHtml);
    const originalToastr = globalThis.toastr;
    globalThis.toastr = /** @type {any} */ ({
        warning(message, title, opts) { state.warnings.push({ message, title, opts }); },
        error(message, title, opts) { state.errors.push({ message, title, opts }); },
    });

    try {
        const shared = await import(`${pathToFileURL(sharedPath).href}?t=shared-${Date.now()}`);

        for (const retiredSource of ['extras', 'local', 'horde']) {
            state.warnings.length = 0;
            state.captionImageCalls.length = 0;
            state.extensionSettings.caption = { source: retiredSource, multimodal_api: 'openai', multimodal_model: 'gpt-4o' };

            await assert.rejects(
                shared.getMultimodalCaption(IMAGE, 'Describe this image.'),
                (error) => error instanceof shared.UnsupportedCaptionProviderError
                    && error.field === 'source'
                    && error.provider === retiredSource,
                retiredSource,
            );
            assert.equal(state.captionImageCalls.length, 0, `${retiredSource} must not invoke captionImage IPC`);
            assert.equal(state.warnings.length, 1, `${retiredSource} must emit toastr.warning`);
            assert.match(state.warnings[0].message, new RegExp(retiredSource));
        }

        for (const retiredApi of ['ollama', 'vllm', 'llamacpp', 'ooba', 'koboldcpp', 'aimlapi']) {
            state.warnings.length = 0;
            state.captionImageCalls.length = 0;
            state.extensionSettings.caption = { source: 'multimodal', multimodal_api: retiredApi, multimodal_model: 'legacy-model' };

            await assert.rejects(
                shared.getMultimodalCaption(IMAGE, 'Describe this image.'),
                (error) => error instanceof shared.UnsupportedCaptionProviderError
                    && error.field === 'multimodal_api'
                    && error.provider === retiredApi,
                retiredApi,
            );
            assert.equal(state.captionImageCalls.length, 0, `${retiredApi} must not invoke captionImage IPC`);
            assert.equal(state.warnings.length, 1, `${retiredApi} must emit toastr.warning`);
            assert.match(state.warnings[0].message, new RegExp(retiredApi));
        }

        state.warnings.length = 0;
        state.captionImageCalls.length = 0;
        state.extensionSettings.caption = {
            source: 'multimodal',
            multimodal_api: 'custom',
            multimodal_model: 'custom_custom',
            custom_model: 'vision-custom-model',
        };
        const caption = await shared.getMultimodalCaption(IMAGE, 'Describe this image.');
        assert.equal(caption, 'stub caption for custom');
        assert.equal(state.warnings.length, 0);
        assert.equal(state.captionImageCalls.length, 1);
        assert.equal(state.captionImageCalls[0].provider, 'custom');
        assert.equal(state.captionImageCalls[0].payload.model, 'vision-custom-model');
        assert.equal(state.captionImageCalls[0].payload.server_url, 'https://custom.example/v1');
    } finally {
        hook.deregister();
        globalThis.toastr = originalToastr;
        delete globalThis.__ttCaptionContractState;
    }
});

test('caption extension init safely handles fresh defaults and retired saved providers without empty selects or 501 calls', async () => {
    const settingsHtml = await readFile(CAPTION_SETTINGS_HTML_PATH, 'utf8');
    const { state, hook, captionIndexPath } = createCaptionExtensionHarness(settingsHtml);
    const originalToastr = globalThis.toastr;
    const originalDollar = globalThis.$;
    const originalDocument = globalThis.document;
    const originalHtmlSelectElement = globalThis.HTMLSelectElement;

    globalThis.toastr = /** @type {any} */ ({
        warning(message, title, opts) { state.warnings.push({ message, title, opts }); },
        error(message, title, opts) { state.errors.push({ message, title, opts }); },
    });

    try {
        const captionMod = await import(`${pathToFileURL(captionIndexPath).href}?t=caption-${Date.now()}`);

        const runScenario = async (initialCaptionSettings) => {
            state.warnings.length = 0;
            state.errors.length = 0;
            state.captionImageCalls.length = 0;
            state.listModelsCalls.length = 0;
            state.commands.clear();
            state.eventListeners.clear();
            state.imgFileClickCount = 0;
            state.extensionSettings.caption = { ...initialCaptionSettings };

            const dom = createCaptionDomHarness(settingsHtml, state);
            globalThis.$ = /** @type {any} */ (dom.$);
            globalThis.document = /** @type {any} */ (dom.fakeDocument);
            globalThis.HTMLSelectElement = /** @type {any} */ (dom.FakeSelectElement);

            await captionMod.init();
            return dom;
        };

        // 1. Fresh user defaults to multimodal + openai with valid non-empty dropdowns and no warnings
        {
            const dom = await runScenario({ refine_mode: false });
            assert.equal(state.warnings.length, 0);
            assert.equal(state.extensionSettings.caption.source, 'multimodal');
            assert.equal(state.extensionSettings.caption.multimodal_api, 'openai');
            assert.equal(dom.sourceSelect.value, 'multimodal');
            assert.equal(dom.apiSelect.value, 'openai');
            assert.equal(dom.modelSelect.value, 'gpt-5.6-luna');
            assert.equal(dom.elementsById.get('caption_multimodal_block').visible, true);

            await dom.$('#send_picture').trigger('click');
            assert.equal(state.imgFileClickCount, 1);
            assert.equal(state.warnings.length, 0);
        }

        // 2. Legacy saved source="extras" warns on load, avoids empty select, blocks requests, and recovers on reselection
        {
            const dom = await runScenario({ source: 'extras' });
            assert.equal(state.warnings.length, 1);
            assert.match(state.warnings[0].message, /extras/);
            assert.ok(dom.sourceSelect.getSelectedOption()?.textContent.includes('extras'));
            assert.equal(dom.elementsById.get('caption_multimodal_block').visible, false);
            assert.equal(state.listModelsCalls.length, 0);

            state.warnings.length = 0;
            await dom.$('#send_picture').trigger('click');
            assert.equal(state.imgFileClickCount, 0);
            assert.equal(state.warnings.length, 1);
            assert.match(state.warnings[0].message, /extras/);

            state.warnings.length = 0;
            const cmdResult = await state.commands.get('caption').callback({}, '');
            assert.equal(cmdResult, '');
            assert.equal(state.warnings.length, 1);
            assert.equal(state.captionImageCalls.length, 0);

            // User selects supported "multimodal" source -> placeholder removed and UI restored
            dom.sourceSelect.setValue('multimodal');
            await dom.$('#caption_source').trigger('change');
            assert.equal(state.extensionSettings.caption.source, 'multimodal');
            assert.equal(dom.sourceSelect.options.some(o => o.getAttribute('data-unsupported-placeholder') === 'true'), false);
            assert.equal(dom.elementsById.get('caption_multimodal_block').visible, true);
        }

        // 3. Legacy saved multimodal_api="ollama" (or "vllm"/"aimlapi") warns on load, avoids empty selects, blocks requests, and recovers on reselection
        for (const retiredApi of ['ollama', 'vllm', 'aimlapi']) {
            const dom = await runScenario({
                source: 'multimodal',
                multimodal_api: retiredApi,
                multimodal_model: `${retiredApi}_current`,
            });
            assert.equal(state.warnings.length, 1, retiredApi);
            assert.match(state.warnings[0].message, new RegExp(retiredApi));
            assert.equal(dom.sourceSelect.value, 'multimodal');
            assert.equal(dom.elementsById.get('caption_multimodal_block').visible, true);
            assert.ok(dom.apiSelect.getSelectedOption()?.textContent.includes(retiredApi), retiredApi);
            assert.ok(dom.modelSelect.getSelectedOption()?.textContent.length > 0, retiredApi);
            assert.equal(state.listModelsCalls.length, 0, retiredApi);

            state.warnings.length = 0;
            await dom.$('#send_picture').trigger('click');
            assert.equal(state.imgFileClickCount, 0, retiredApi);
            assert.equal(state.warnings.length, 1, retiredApi);
            assert.match(state.warnings[0].message, new RegExp(retiredApi));

            state.warnings.length = 0;
            const cmdResult = await state.commands.get('caption').callback({}, '');
            assert.equal(cmdResult, '', retiredApi);
            assert.equal(state.warnings.length, 1, retiredApi);
            assert.equal(state.captionImageCalls.length, 0, retiredApi);

            // User selects supported "custom" API -> placeholders removed, valid model selected, requests unblocked
            state.warnings.length = 0;
            dom.apiSelect.setValue('custom');
            await dom.$('#caption_multimodal_api').trigger('change');
            assert.equal(state.extensionSettings.caption.multimodal_api, 'custom');
            assert.equal(state.extensionSettings.caption.multimodal_model, 'custom_current');
            assert.equal(dom.apiSelect.options.some(o => o.getAttribute('data-unsupported-placeholder') === 'true'), false);
            assert.equal(dom.modelSelect.options.some(o => o.getAttribute('data-unsupported-placeholder') === 'true'), false);
            assert.equal(dom.customBlock.visible, true);

            await dom.$('#send_picture').trigger('click');
            assert.equal(state.imgFileClickCount, 1, retiredApi);
            assert.equal(state.warnings.length, 0, retiredApi);
        }

        // 4. Legacy boolean `local: true` migrates to retired `source: 'local'` and is warned & blocked
        {
            const dom = await runScenario({ local: true });
            assert.equal(state.extensionSettings.caption.local, undefined);
            assert.equal(state.extensionSettings.caption.source, 'local');
            assert.equal(state.warnings.length, 1);
            assert.match(state.warnings[0].message, /local/);
            assert.ok(dom.sourceSelect.getSelectedOption()?.textContent.includes('local'));
        }

        // 5. Legacy `source: 'openai'` continues to migrate cleanly to supported multimodal + openai
        {
            const dom = await runScenario({ source: 'openai' });
            assert.equal(state.warnings.length, 0);
            assert.equal(state.extensionSettings.caption.source, 'multimodal');
            assert.equal(state.extensionSettings.caption.multimodal_api, 'openai');
            assert.equal(dom.sourceSelect.value, 'multimodal');
            assert.equal(dom.apiSelect.value, 'openai');
        }
    } finally {
        hook.deregister();
        globalThis.toastr = originalToastr;
        globalThis.$ = originalDollar;
        globalThis.document = originalDocument;
        globalThis.HTMLSelectElement = originalHtmlSelectElement;
        delete globalThis.__ttCaptionContractState;
    }
});
