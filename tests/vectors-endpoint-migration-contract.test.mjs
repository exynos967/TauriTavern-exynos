import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import ts from 'typescript';

const VECTORS_INDEX_URL = new URL('../src/scripts/extensions/vectors/index.js', import.meta.url);
const VECTORS_SETTINGS_HTML_URL = new URL('../src/scripts/extensions/vectors/settings.html', import.meta.url);

function createJQueryRegistry() {
    /** @type {Map<string, any>} */
    const elements = new Map();

    function getElement(selector) {
        if (typeof selector !== 'string') {
            return {
                length: 1,
                text() { return this; },
                addClass() { return this; },
                toggle() { return this; },
            };
        }

        if (!elements.has(selector)) {
            let value = '';
            let checked = false;
            let visible = true;
            /** @type {Map<string, Array<Function>>} */
            const handlers = new Map();
            const classes = new Set();

            const entry = {
                length: 1,
                selector,
                get value() { return value; },
                get checked() { return checked; },
                get visible() { return visible; },
                val(next) {
                    if (arguments.length === 0) {
                        return value;
                    }
                    value = String(next ?? '');
                    return entry;
                },
                prop(name, next) {
                    if (name === 'checked') {
                        if (arguments.length === 1) {
                            return checked;
                        }
                        checked = Boolean(next);
                    }
                    return entry;
                },
                toggle(state) {
                    visible = arguments.length === 0 ? !visible : Boolean(state);
                    return entry;
                },
                show() {
                    visible = true;
                    return entry;
                },
                hide() {
                    visible = false;
                    return entry;
                },
                text() {
                    return entry;
                },
                append() {
                    return entry;
                },
                empty() {
                    return entry;
                },
                addClass(name) {
                    classes.add(name);
                    return entry;
                },
                toggleClass(name, state) {
                    if (state) classes.add(name);
                    else classes.delete(name);
                    return entry;
                },
                toArray() {
                    if (selector === '#vectors_transformers_model option') {
                        return [
                            { getAttribute: () => 'Qwen/Qwen3-Embedding-0.6B' },
                        ];
                    }
                    return [];
                },
                on(events, handler) {
                    for (const evt of String(events).split(/\s+/).filter(Boolean)) {
                        if (!handlers.has(evt)) {
                            handlers.set(evt, []);
                        }
                        handlers.get(evt).push(handler);
                    }
                    return entry;
                },
                async trigger(evt, eventObj) {
                    const list = handlers.get(evt) || [];
                    for (const handler of list) {
                        await handler(eventObj);
                    }
                    return entry;
                },
            };

            elements.set(selector, entry);
        }

        return elements.get(selector);
    }

    const $ = (selector) => getElement(selector);
    return { $, elements };
}

async function loadVectorsHarness({
    initialVectorsSettings,
    chat = [
        { name: 'User', mes: 'First chat message to vectorize', is_system: false },
        { name: 'Assistant', mes: 'Second reply message for retrieval', is_system: false },
    ],
    chatId = 'chat-test-1',
    onVectorAction,
    onEmbedKobold,
} = {}) {
    const noop = () => {};
    const { $, elements } = createJQueryRegistry();
    const callVectorActionCalls = [];
    const embedKoboldCalls = [];
    const toastrWarnings = [];
    const toastrErrors = [];
    const toastrInfos = [];
    let saveSettingsCalls = 0;

    const extensionSettings = {
        apiUrl: '',
        apiKey: '',
    };
    if (initialVectorsSettings !== undefined) {
        extensionSettings.vectors = structuredClone(initialVectorsSettings);
    }

    const eventListeners = new Map();
    const dependencies = {
        '../../../script.js': {
            eventSource: {
                on(event, fn) {
                    if (!eventListeners.has(event)) eventListeners.set(event, []);
                    eventListeners.get(event).push(fn);
                },
                emit: async () => {},
            },
            event_types: {
                SECRET_WRITTEN: 'secret_written',
                SECRET_DELETED: 'secret_deleted',
                SECRET_ROTATED: 'secret_rotated',
                MESSAGE_DELETED: 'message_deleted',
                MESSAGE_EDITED: 'message_edited',
                MESSAGE_SENT: 'message_sent',
                MESSAGE_RECEIVED: 'message_received',
                MESSAGE_SWIPED: 'message_swiped',
                CHAT_DELETED: 'chat_deleted',
                GROUP_CHAT_DELETED: 'group_chat_deleted',
                FILE_ATTACHMENT_DELETED: 'file_attachment_deleted',
                EXTENSION_SETTINGS_LOADED: 'extension_settings_loaded',
                WORLDINFO_FORCE_ACTIVATE: 'worldinfo_force_activate',
            },
            getCurrentChatId: () => chatId,
            is_send_press: false,
            saveSettingsDebounced: () => {
                saveSettingsCalls += 1;
            },
            setExtensionPrompt: noop,
            substituteParams: (text) => String(text ?? ''),
            generateRaw: async () => '',
            substituteParamsExtended: (template, params = {}) =>
                String(template ?? '').replace('{{text}}', String(params.text ?? '')),
        },
        '../../tauri/ipc/vector-ipc.js': {
            callVectorAction: async (action, payload) => {
                callVectorActionCalls.push({ action, payload: structuredClone(payload) });
                if (typeof onVectorAction === 'function') {
                    return await onVectorAction(action, payload);
                }
                if (action === 'list') return [];
                if (action === 'query') return { hashes: [], metadata: [] };
                if (action === 'query-multi') return {};
                return undefined;
            },
            embedKobold: async (payload) => {
                embedKoboldCalls.push(structuredClone(payload));
                if (typeof onEmbedKobold === 'function') {
                    return await onEmbedKobold(payload);
                }
                return {
                    model: 'kobold-embed-v1',
                    embeddings: (payload.items || []).map(() => [0.1, 0.2, 0.3]),
                };
            },
            listElectronHubModels: async () => [],
            listEmbeddingModels: async () => [],
        },
        '../../extension-prompts.js': {
            extension_prompt_roles: { SYSTEM: 0, USER: 1, ASSISTANT: 2 },
            extension_prompt_types: { AFTER_PROMPT: 0, IN_CHAT: 1, IN_PROMPT: 2 },
        },
        '../../extensions.js': {
            ModuleWorkerWrapper: class {
                constructor(fn) { this.fn = fn; }
                async update() { return await this.fn(); }
            },
            extension_settings: extensionSettings,
            getContext: () => ({ chat }),
            modules: [],
            renderExtensionTemplateAsync: async () => '<div></div>',
            doExtrasFetch: async () => ({ ok: false }),
            getApiUrl: () => '',
        },
        '../../power-user.js': {
            collapseNewlines: (str) => String(str ?? ''),
            registerDebugFunction: noop,
        },
        '../../secrets.js': {
            SECRET_KEYS: {
                OPENAI: 'api_key_openai',
                ELECTRONHUB: 'api_key_electronhub',
                CHUTES: 'api_key_chutes',
                NANOGPT: 'api_key_nanogpt',
                WORKERS_AI: 'api_key_workers_ai',
                SILICONFLOW: 'api_key_siliconflow',
                OPENROUTER: 'api_key_openrouter',
                MAKERSUITE: 'api_key_makersuite',
                VERTEXAI: 'api_key_vertexai',
                VERTEXAI_SERVICE_ACCOUNT: 'api_key_vertexai_service_account',
                MISTRALAI: 'api_key_mistralai',
                TOGETHERAI: 'api_key_togetherai',
                NOMICAI: 'api_key_nomicai',
                COHERE: 'api_key_cohere',
            },
            secret_state: {},
        },
        '../../chats.js': {
            getDataBankAttachments: () => [],
            getDataBankAttachmentsForSource: () => [],
            getFileAttachment: async () => '',
        },
        '../../utils.js': {
            debounce: (fn) => fn,
            getStringHash: (str) => {
                let hash = 0;
                for (let i = 0; i < str.length; i++) {
                    hash = ((hash << 5) - hash) + str.charCodeAt(i);
                    hash |= 0;
                }
                return hash;
            },
            waitUntilCondition: async () => true,
            onlyUnique: (value, index, array) => array.indexOf(value) === index,
            splitRecursive: (text) => [text],
            trimToStartSentence: (text) => text,
            trimToEndSentence: (text) => text,
            escapeHtml: (text) => String(text ?? ''),
            isTrueBoolean: (val) => String(val).toLowerCase() === 'true',
        },
        '../../constants.js': {
            debounce_timeout: { relaxed: 0 },
        },
        '../../world-info.js': {
            getSortedEntries: async () => [],
        },
        '../../slash-commands/SlashCommandParser.js': {
            SlashCommandParser: { addCommandObject: noop },
        },
        '../../slash-commands/SlashCommand.js': {
            SlashCommand: { fromProps: (props) => props },
        },
        '../../slash-commands/SlashCommandArgument.js': {
            ARGUMENT_TYPE: { BOOLEAN: 'boolean', NUMBER: 'number', STRING: 'string', LIST: 'list' },
            SlashCommandArgument: class {
                static fromProps(props) { return props; }
            },
            SlashCommandNamedArgument: class {
                static fromProps(props) { return props; }
            },
        },
        '../../slash-commands/SlashCommandEnumValue.js': {
            SlashCommandEnumValue: class {},
            enumTypes: { enum: 'enum' },
        },
        '../../slash-commands/SlashCommandCommonEnumsProvider.js': {
            commonEnumProviders: { boolean: () => () => [] },
        },
        '../../slash-commands/SlashCommandReturnHelper.js': {
            slashCommandReturnHelper: {
                enumList: () => [],
                doReturn: (_type, value) => value,
            },
        },
        '../shared.js': {
            generateWebLlmChatPrompt: async () => '',
            isWebLlmSupported: () => false,
        },
        './webllm.js': {
            WebLlmVectorProvider: class {
                getModels() { return []; }
                async loadModel() {}
                async embedTexts() { return []; }
            },
        },
        '../../reasoning.js': {
            removeReasoningFromString: (value) => String(value ?? ''),
        },
        '../../openai.js': {
            oai_settings: {},
        },
        './rank-fusion.js': {
            reciprocalRankFusion: (lists, limit) => lists.flat().slice(0, limit),
        },
        './local-model-download.js': {
            showLocalModelDownloads: async () => {},
        },
    };

    const source = await readFile(VECTORS_INDEX_URL, 'utf8');
    const { outputText } = ts.transpileModule(source, {
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
    });

    const toastr = {
        warning(message, title, options) {
            toastrWarnings.push({ message, title, options });
        },
        error(message, title, options) {
            toastrErrors.push({ message, title, options });
        },
        info(message, title, options) {
            toastrInfos.push({ message, title, options });
            return {};
        },
        success: noop,
        clear: noop,
    };

    const sandbox = {
        exports: {},
        require: (specifier) => {
            if (!(specifier in dependencies)) {
                throw new Error(`Unexpected module require in vectors test harness: ${specifier}`);
            }
            return dependencies[specifier];
        },
        console: { debug: noop, log: noop, warn: noop, error: noop },
        $: $,
        jQuery: $,
        toastr,
        document: {
            createElement: () => ({ value: '', text: '' }),
        },
        SillyTavern: {},
        confirm: () => true,
        Date,
        Map,
        Set,
        Error,
        Array,
        Object,
        String,
        Number,
        Boolean,
        Math,
        URL,
        Promise,
        __TAURITAVERN__: {
            api: {
                chat: {
                    current: {
                        handle: () => ({
                            searchMessages: async () => [],
                        }),
                    },
                },
            },
        },
    };
    sandbox.globalThis = sandbox;

    runInNewContext(outputText, sandbox);

    return {
        vectors: sandbox.exports,
        globalThis: sandbox,
        extensionSettings,
        elements,
        $,
        callVectorActionCalls,
        embedKoboldCalls,
        toastrWarnings,
        toastrErrors,
        toastrInfos,
        getSaveSettingsCalls: () => saveSettingsCalls,
    };
}

test('legacy use_alt_endpoint:false with stale alt_endpoint_url is cleared on migration and blocked fail-closed before backend IPC', async () => {
    const legacyUrl = 'https://old-endpoint.example';
    const harness = await loadVectorsHarness({
        initialVectorsSettings: {
            source: 'vllm',
            vllm_model: 'intfloat/e5-mistral-7b-instruct',
            enabled_chats: true,
            protect: 0,
            use_alt_endpoint: false,
            alt_endpoint_url: legacyUrl,
        },
    });

    await harness.vectors.init();

    assert.equal(harness.extensionSettings.vectors.alt_endpoint_url, '');
    assert.equal(harness.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(Object.hasOwn(harness.extensionSettings.vectors, 'use_alt_endpoint'), false);
    assert.equal(harness.getSaveSettingsCalls(), 1);
    assert.equal(harness.$('#vector_altEndpoint_address').val(), '');
    assert.equal(harness.$('#vector_altEndpoint_migration_notice').visible, true);
    assert.ok(
        harness.toastrWarnings.some(w => w.message === harness.vectors.STANDALONE_VECTOR_ENDPOINT_WARNING),
        'migration init should warn active standalone vector users to reconfigure URL',
    );

    harness.toastrWarnings.length = 0;

    // Attempting full chat vectorization must not invoke backend IPC or leak the stale URL.
    await harness.$('#vectors_vectorize_all').trigger('click');
    assert.equal(harness.callVectorActionCalls.length, 0);
    assert.equal(harness.embedKoboldCalls.length, 0);
    assert.ok(
        harness.toastrWarnings.some(w => w.message === harness.vectors.STANDALONE_VECTOR_ENDPOINT_WARNING),
        'blocked vectorization must warn user to reconfigure Embedding endpoint URL',
    );

    harness.toastrWarnings.length = 0;

    // Attempting chat retrieval (rearrangeChat -> queryCollection) must also fail closed.
    await harness.globalThis.vectors_rearrangeChat(
        [
            { name: 'User', mes: 'Message one' },
            { name: 'Assistant', mes: 'Message two' },
        ],
        4096,
        () => {},
        'normal',
    );
    assert.equal(harness.callVectorActionCalls.length, 0);
    assert.ok(
        harness.toastrWarnings.some(w => w.message === harness.vectors.STANDALONE_VECTOR_ENDPOINT_WARNING),
        'blocked query must warn user to reconfigure Embedding endpoint URL',
    );

    // Local index purge must still work and must never leak the old deactivated URL.
    await harness.$('#vectors_purge').trigger('click');
    assert.equal(harness.callVectorActionCalls.length, 1);
    assert.equal(harness.callVectorActionCalls[0].action, 'purge');
    assert.equal(harness.callVectorActionCalls[0].payload.apiUrl, '');
});

test('legacy use_alt_endpoint:false fails closed across llamacpp, ollama, and koboldcpp (including createKoboldCppEmbeddings)', async () => {
    for (const source of ['llamacpp', 'ollama', 'koboldcpp']) {
        const harness = await loadVectorsHarness({
            initialVectorsSettings: {
                source,
                ollama_model: 'mxbai-embed-large',
                enabled_chats: true,
                protect: 0,
                use_alt_endpoint: false,
                alt_endpoint_url: `https://stale-${source}.example`,
            },
        });

        await harness.vectors.init();
        assert.equal(harness.extensionSettings.vectors.alt_endpoint_url, '', `${source}: stale URL must be cleared`);
        assert.equal(harness.extensionSettings.vectors.alt_endpoint_migrated, true, `${source}: migration flag set`);
        assert.equal(Object.hasOwn(harness.extensionSettings.vectors, 'use_alt_endpoint'), false, `${source}: legacy flag deleted`);

        harness.toastrWarnings.length = 0;
        await harness.$('#vectors_vectorize_all').trigger('click');
        await harness.globalThis.vectors_rearrangeChat(
            [
                { name: 'User', mes: 'Message one' },
                { name: 'Assistant', mes: 'Message two' },
            ],
            4096,
            () => {},
            'normal',
        );

        assert.equal(harness.callVectorActionCalls.length, 0, `${source}: must not call vector IPC`);
        assert.equal(harness.embedKoboldCalls.length, 0, `${source}: must not call embedKobold IPC`);
        assert.ok(
            harness.toastrWarnings.some(w => w.message === harness.vectors.STANDALONE_VECTOR_ENDPOINT_WARNING),
            `${source}: must display reconfigure warning`,
        );
    }
});

test('legacy use_alt_endpoint:true preserves explicit alt_endpoint_url and sends requests normally', async () => {
    const explicitUrl = 'https://explicit-vllm.example';
    const harness = await loadVectorsHarness({
        initialVectorsSettings: {
            source: 'vllm',
            vllm_model: 'intfloat/e5-mistral-7b-instruct',
            enabled_chats: true,
            use_alt_endpoint: true,
            alt_endpoint_url: explicitUrl,
        },
    });

    await harness.vectors.init();

    assert.equal(harness.extensionSettings.vectors.alt_endpoint_url, explicitUrl);
    assert.equal(harness.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(Object.hasOwn(harness.extensionSettings.vectors, 'use_alt_endpoint'), false);
    assert.equal(harness.$('#vector_altEndpoint_address').val(), explicitUrl);
    assert.equal(harness.$('#vector_altEndpoint_migration_notice').visible, false);
    assert.equal(harness.toastrWarnings.length, 0);

    await harness.$('#vectors_vectorize_all').trigger('click');

    assert.ok(harness.callVectorActionCalls.length >= 2, 'expected list and insert IPC calls');
    for (const call of harness.callVectorActionCalls) {
        assert.equal(call.payload.apiUrl, explicitUrl);
        assert.equal(call.payload.source, 'vllm');
    }

    // Also verify KoboldCpp preserves explicit URL for embedKobold.
    const koboldUrl = 'https://explicit-kobold.example';
    const koboldHarness = await loadVectorsHarness({
        initialVectorsSettings: {
            source: 'koboldcpp',
            enabled_chats: true,
            use_alt_endpoint: true,
            alt_endpoint_url: koboldUrl,
        },
    });
    await koboldHarness.vectors.init();
    await koboldHarness.$('#vectors_vectorize_all').trigger('click');
    assert.ok(koboldHarness.embedKoboldCalls.length >= 1, 'expected embedKobold call');
    for (const call of koboldHarness.embedKoboldCalls) {
        assert.equal(call.server, koboldUrl);
    }
});

test('reconfiguring a new Embedding endpoint URL in UI after migration takes effect and stays intact across reloads', async () => {
    const harness = await loadVectorsHarness({
        initialVectorsSettings: {
            source: 'llamacpp',
            enabled_chats: true,
            use_alt_endpoint: false,
            alt_endpoint_url: 'https://old-llamacpp.example',
        },
    });

    await harness.vectors.init();
    assert.equal(harness.extensionSettings.vectors.alt_endpoint_url, '');
    assert.equal(harness.$('#vector_altEndpoint_migration_notice').visible, true);

    // Blocked before user enters a new URL.
    await harness.$('#vectors_vectorize_all').trigger('click');
    assert.equal(harness.callVectorActionCalls.length, 0);

    // User manually configures a new standalone URL via the settings input.
    const newUrl = 'https://new-llamacpp.example';
    harness.$('#vector_altEndpoint_address').val(`  ${newUrl}  `);
    await harness.$('#vector_altEndpoint_address').trigger('change');

    assert.equal(harness.extensionSettings.vectors.alt_endpoint_url, newUrl);
    assert.equal(harness.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(Object.hasOwn(harness.extensionSettings.vectors, 'use_alt_endpoint'), false);
    assert.equal(harness.$('#vector_altEndpoint_migration_notice').visible, false);

    // Requests now succeed using the user-configured URL.
    await harness.$('#vectors_vectorize_all').trigger('click');
    assert.ok(harness.callVectorActionCalls.length >= 2);
    for (const call of harness.callVectorActionCalls) {
        assert.equal(call.payload.apiUrl, newUrl);
    }

    // Simulated reload with migrated persisted settings must be idempotent and keep newUrl.
    const reloaded = await loadVectorsHarness({
        initialVectorsSettings: harness.extensionSettings.vectors,
    });
    await reloaded.vectors.init();

    assert.equal(reloaded.extensionSettings.vectors.alt_endpoint_url, newUrl);
    assert.equal(reloaded.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(reloaded.getSaveSettingsCalls(), 0, 'already-migrated settings must not re-save on init');
    assert.equal(reloaded.$('#vector_altEndpoint_migration_notice').visible, false);

    await reloaded.$('#vectors_vectorize_all').trigger('click');
    assert.ok(reloaded.callVectorActionCalls.length >= 2);
    for (const call of reloaded.callVectorActionCalls) {
        assert.equal(call.payload.apiUrl, newUrl);
    }
});

test('fail-closed pure helpers reject unmigrated raw settings without running init()', async () => {
    const harness = await loadVectorsHarness();
    const {
        resolveStandaloneVectorEndpointUrl,
        requireStandaloneVectorEndpointUrl,
        migrateLegacyVectorEndpointSettings,
        updateStandaloneVectorEndpointUrl,
        STANDALONE_VECTOR_ENDPOINT_WARNING,
    } = harness.vectors;

    const unmigratedDisabled = {
        source: 'vllm',
        use_alt_endpoint: false,
        alt_endpoint_url: 'https://old-endpoint.example',
    };
    assert.equal(resolveStandaloneVectorEndpointUrl(unmigratedDisabled), '');
    assert.throws(
        () => requireStandaloneVectorEndpointUrl(unmigratedDisabled),
        (err) => err?.cause === 'api_url_missing',
    );
    assert.ok(
        harness.toastrWarnings.some(w => w.message === STANDALONE_VECTOR_ENDPOINT_WARNING),
        'requireStandaloneVectorEndpointUrl must warn via toastr.warning',
    );

    // Explicit alt_endpoint_migrated: false with use_alt_endpoint: false is also rejected.
    assert.equal(
        resolveStandaloneVectorEndpointUrl({
            source: 'llamacpp',
            alt_endpoint_migrated: false,
            use_alt_endpoint: false,
            alt_endpoint_url: 'https://old-endpoint.example',
        }),
        '',
    );

    // Unmigrated raw object with use_alt_endpoint: true is allowed.
    assert.equal(
        resolveStandaloneVectorEndpointUrl({
            source: 'vllm',
            use_alt_endpoint: true,
            alt_endpoint_url: ' https://allowed.example ',
        }),
        'https://allowed.example',
    );

    // Legacy unmigrated config with omitted use_alt_endpoint must fail closed and clear stale URL on migration.
    const omittedFlagLegacy = {
        source: 'vllm',
        alt_endpoint_url: 'https://omitted-flag.example',
    };
    assert.equal(resolveStandaloneVectorEndpointUrl(omittedFlagLegacy), '');
    harness.toastrWarnings.length = 0;
    assert.throws(
        () => requireStandaloneVectorEndpointUrl(omittedFlagLegacy),
        (err) => err?.cause === 'api_url_missing',
    );
    assert.ok(
        harness.toastrWarnings.some(w => w.message === STANDALONE_VECTOR_ENDPOINT_WARNING),
        'requireStandaloneVectorEndpointUrl must warn for unmigrated config with omitted use_alt_endpoint',
    );
    const omittedFlagMigration = migrateLegacyVectorEndpointSettings(omittedFlagLegacy);
    assert.deepEqual({ ...omittedFlagMigration }, {
        migrated: true,
        clearedLegacyEndpoint: true,
        clearedUrl: 'https://omitted-flag.example',
    });
    assert.equal(omittedFlagLegacy.alt_endpoint_migrated, true);
    assert.equal(omittedFlagLegacy.alt_endpoint_url, '');

    // Second migration pass is strictly idempotent.
    assert.deepEqual({ ...migrateLegacyVectorEndpointSettings(omittedFlagLegacy) }, {
        migrated: false,
        clearedLegacyEndpoint: false,
        clearedUrl: '',
    });

    // Legacy unmigrated config with use_alt_endpoint: undefined also fails closed and clears stale URL.
    const undefinedFlagLegacy = {
        source: 'ollama',
        use_alt_endpoint: undefined,
        alt_endpoint_url: 'http://127.0.0.1:11434',
    };
    assert.equal(resolveStandaloneVectorEndpointUrl(undefinedFlagLegacy), '');
    assert.deepEqual({ ...migrateLegacyVectorEndpointSettings(undefinedFlagLegacy) }, {
        migrated: true,
        clearedLegacyEndpoint: true,
        clearedUrl: 'http://127.0.0.1:11434',
    });
    assert.equal(undefinedFlagLegacy.alt_endpoint_migrated, true);
    assert.equal(undefinedFlagLegacy.alt_endpoint_url, '');
    assert.equal(Object.hasOwn(undefinedFlagLegacy, 'use_alt_endpoint'), false);

    // Fresh empty config without use_alt_endpoint migrates without triggering clearedLegacyEndpoint.
    const freshEmptyStandalone = {
        source: 'ollama',
        alt_endpoint_url: '',
    };
    assert.deepEqual({ ...migrateLegacyVectorEndpointSettings(freshEmptyStandalone) }, {
        migrated: true,
        clearedLegacyEndpoint: false,
        clearedUrl: '',
    });
    assert.equal(freshEmptyStandalone.alt_endpoint_migrated, true);
    assert.equal(freshEmptyStandalone.alt_endpoint_url, '');
    assert.deepEqual({ ...migrateLegacyVectorEndpointSettings(freshEmptyStandalone) }, {
        migrated: false,
        clearedLegacyEndpoint: false,
        clearedUrl: '',
    });

    // Empty / whitespace URL after migration is still blocked fail-closed.
    harness.toastrWarnings.length = 0;
    assert.throws(
        () => requireStandaloneVectorEndpointUrl({
            source: 'vllm',
            alt_endpoint_migrated: true,
            alt_endpoint_url: '   ',
        }),
        (err) => err?.cause === 'api_url_missing',
    );
    assert.equal(harness.toastrWarnings.length, 1);

    // Manual update helper clears legacy toggle and enables the new URL.
    const manuallyUpdated = updateStandaloneVectorEndpointUrl(
        { source: 'vllm', use_alt_endpoint: false, alt_endpoint_url: 'https://old.example' },
        ' https://manual-new.example ',
    );
    assert.equal(manuallyUpdated.alt_endpoint_url, 'https://manual-new.example');
    assert.equal(manuallyUpdated.alt_endpoint_migrated, true);
    assert.equal(Object.hasOwn(manuallyUpdated, 'use_alt_endpoint'), false);
    assert.equal(resolveStandaloneVectorEndpointUrl(manuallyUpdated), 'https://manual-new.example');
});

test('legacy disabled alt_endpoint_url is cleared even when current source is transformers so switching to vllm never reactivates it', async () => {
    const harness = await loadVectorsHarness({
        initialVectorsSettings: {
            source: 'transformers',
            enabled_chats: true,
            use_alt_endpoint: false,
            alt_endpoint_url: 'https://dormant-old-vllm.example',
        },
    });

    await harness.vectors.init();

    assert.equal(harness.extensionSettings.vectors.alt_endpoint_url, '');
    assert.equal(harness.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(Object.hasOwn(harness.extensionSettings.vectors, 'use_alt_endpoint'), false);
    assert.equal(harness.toastrWarnings.length, 0, 'no boot warning while active source is transformers');
    assert.equal(harness.$('#vector_altEndpoint_migration_notice').visible, false);

    // Later switching source to vllm surfaces the migration notice and stays fail-closed.
    harness.$('#vectors_source').val('vllm');
    await harness.$('#vectors_source').trigger('change');
    assert.equal(harness.$('#vector_altEndpoint_address').val(), '');
    assert.equal(harness.$('#vector_altEndpoint_migration_notice').visible, true);

    await harness.$('#vectors_vectorize_all').trigger('click');
    assert.equal(harness.callVectorActionCalls.length, 0);
    assert.ok(
        harness.toastrWarnings.some(w => w.message === harness.vectors.STANDALONE_VECTOR_ENDPOINT_WARNING),
        'switching to vllm without reconfiguring URL must fail closed with warning',
    );
});

test('legacy config omitting use_alt_endpoint and alt_endpoint_migrated fails closed after init() without sending traffic to stale URL', async () => {
    const staleUrl = 'https://omitted-flag.example';

    // Exact minimal historical config: no use_alt_endpoint and no alt_endpoint_migrated.
    const minimalHarness = await loadVectorsHarness({
        initialVectorsSettings: {
            source: 'vllm',
            alt_endpoint_url: staleUrl,
        },
    });

    await minimalHarness.vectors.init();

    assert.equal(minimalHarness.extensionSettings.vectors.alt_endpoint_url, '');
    assert.equal(minimalHarness.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(Object.hasOwn(minimalHarness.extensionSettings.vectors, 'use_alt_endpoint'), false);
    assert.equal(minimalHarness.getSaveSettingsCalls(), 1);
    assert.equal(minimalHarness.$('#vector_altEndpoint_address').val(), '');
    assert.equal(minimalHarness.$('#vector_altEndpoint_migration_notice').visible, true);

    // Enabling chat vectorization without reconfiguring URL must remain fail-closed.
    minimalHarness.$('#vectors_enabled_chats').prop('checked', true);
    await minimalHarness.$('#vectors_enabled_chats').trigger('input');
    minimalHarness.$('#vectors_protect').val('0');
    await minimalHarness.$('#vectors_protect').trigger('input');

    minimalHarness.toastrWarnings.length = 0;
    await minimalHarness.$('#vectors_vectorize_all').trigger('click');
    await minimalHarness.globalThis.vectors_rearrangeChat(
        [
            { name: 'User', mes: 'Sensitive message one' },
            { name: 'Assistant', mes: 'Sensitive reply two' },
        ],
        4096,
        () => {},
        'normal',
    );
    assert.equal(minimalHarness.callVectorActionCalls.length, 0);
    assert.equal(minimalHarness.embedKoboldCalls.length, 0);
    assert.ok(
        minimalHarness.toastrWarnings.some(w => w.message === minimalHarness.vectors.STANDALONE_VECTOR_ENDPOINT_WARNING),
        'blocked vectorization must emit reconfigure warning via toastr.warning',
    );
    assert.equal(minimalHarness.$('#vector_altEndpoint_migration_notice').visible, true);

    // Pre-enabled historical config omitting use_alt_endpoint also warns immediately on init().
    const activeHarness = await loadVectorsHarness({
        initialVectorsSettings: {
            source: 'vllm',
            vllm_model: 'intfloat/e5-mistral-7b-instruct',
            enabled_chats: true,
            protect: 0,
            alt_endpoint_url: staleUrl,
        },
    });

    await activeHarness.vectors.init();

    assert.equal(activeHarness.extensionSettings.vectors.alt_endpoint_url, '');
    assert.equal(activeHarness.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(activeHarness.$('#vector_altEndpoint_migration_notice').visible, true);
    assert.ok(
        activeHarness.toastrWarnings.some(w => w.message === activeHarness.vectors.STANDALONE_VECTOR_ENDPOINT_WARNING),
        'active vllm config with omitted use_alt_endpoint must warn on init()',
    );

    activeHarness.toastrWarnings.length = 0;
    await activeHarness.$('#vectors_vectorize_all').trigger('click');
    assert.equal(activeHarness.callVectorActionCalls.length, 0);
    assert.equal(activeHarness.embedKoboldCalls.length, 0);
    assert.ok(
        activeHarness.toastrWarnings.some(w => w.message === activeHarness.vectors.STANDALONE_VECTOR_ENDPOINT_WARNING),
        'blocked vectorize-all must warn via toastr.warning',
    );
});

test('fresh empty standalone config migrates without clearedLegacyEndpoint, accepts UI URL entry, and stays idempotent across second init()', async () => {
    const createStatefulVectorAction = () => {
        /** @type {Map<string, Set<number>>} */
        const savedByCollection = new Map();
        return async (action, payload) => {
            const collectionId = payload?.collectionId || '';
            if (!savedByCollection.has(collectionId)) {
                savedByCollection.set(collectionId, new Set());
            }
            const hashes = savedByCollection.get(collectionId);
            if (action === 'list') {
                return [...hashes];
            }
            if (action === 'insert') {
                for (const item of payload?.items || []) {
                    hashes.add(item.hash);
                }
                return undefined;
            }
            if (action === 'delete') {
                for (const hash of payload?.hashes || []) {
                    hashes.delete(hash);
                }
                return undefined;
            }
            if (action === 'query') return { hashes: [], metadata: [] };
            if (action === 'query-multi') return {};
            return undefined;
        };
    };

    const harness = await loadVectorsHarness({
        initialVectorsSettings: {
            source: 'ollama',
            alt_endpoint_url: '',
        },
        onVectorAction: createStatefulVectorAction(),
    });

    await harness.vectors.init();

    assert.equal(harness.extensionSettings.vectors.alt_endpoint_url, '');
    assert.equal(harness.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(Object.hasOwn(harness.extensionSettings.vectors, 'use_alt_endpoint'), false);
    assert.equal(harness.getSaveSettingsCalls(), 1);
    assert.equal(harness.$('#vector_altEndpoint_address').val(), '');
    assert.equal(harness.$('#vector_altEndpoint_migration_notice').visible, false);
    assert.equal(harness.toastrWarnings.length, 0);

    // Enable chats and configure a new standalone Ollama endpoint via UI.
    harness.$('#vectors_enabled_chats').prop('checked', true);
    await harness.$('#vectors_enabled_chats').trigger('input');
    const ollamaUrl = 'http://127.0.0.1:11434';
    harness.$('#vector_altEndpoint_address').val(`  ${ollamaUrl}  `);
    await harness.$('#vector_altEndpoint_address').trigger('change');

    assert.equal(harness.extensionSettings.vectors.alt_endpoint_url, ollamaUrl);
    assert.equal(harness.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(harness.$('#vector_altEndpoint_migration_notice').visible, false);

    await harness.$('#vectors_vectorize_all').trigger('click');
    assert.ok(harness.callVectorActionCalls.length >= 2, 'expected list and insert IPC calls');
    for (const call of harness.callVectorActionCalls) {
        assert.equal(call.payload.apiUrl, ollamaUrl);
        assert.equal(call.payload.source, 'ollama');
    }

    // Second init() with persisted migrated settings preserves the new URL idempotently.
    const reloaded = await loadVectorsHarness({
        initialVectorsSettings: harness.extensionSettings.vectors,
        onVectorAction: createStatefulVectorAction(),
    });
    await reloaded.vectors.init();

    assert.equal(reloaded.extensionSettings.vectors.alt_endpoint_url, ollamaUrl);
    assert.equal(reloaded.extensionSettings.vectors.alt_endpoint_migrated, true);
    assert.equal(reloaded.getSaveSettingsCalls(), 0, 'second init() must be idempotent without re-saving');
    assert.equal(reloaded.$('#vector_altEndpoint_migration_notice').visible, false);
    assert.equal(reloaded.toastrWarnings.length, 0);

    await reloaded.$('#vectors_vectorize_all').trigger('click');
    assert.ok(reloaded.callVectorActionCalls.length >= 2);
    for (const call of reloaded.callVectorActionCalls) {
        assert.equal(call.payload.apiUrl, ollamaUrl);
        assert.equal(call.payload.source, 'ollama');
    }
});

test('vectors settings.html exposes standalone endpoint input and migration notice without restoring legacy TC toggle', async () => {
    const html = await readFile(VECTORS_SETTINGS_HTML_URL, 'utf8');
    assert.match(html, /id="vector_altEndpoint_address"/);
    assert.match(html, /id="vector_altEndpoint_migration_notice"/);
    assert.doesNotMatch(html, /vector_altEndpoint_checkbox|use_alt_endpoint/);
});
