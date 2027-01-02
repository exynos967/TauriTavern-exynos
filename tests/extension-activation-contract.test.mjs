import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import ts from 'typescript';

const resourceUrl = (extension, path) => `/scripts/extensions/${extension}/${path}`;

async function loadExtensionsHarness({
    discoveredExtensions,
    manifestResponses,
    moduleExports = {},
    onScriptLoad,
    onStylePreload,
    onHydrateDrawers,
    globals = {},
}) {
    const noop = () => {};
    const clickHandlers = new Map();
    const jquery = (selector) => ({
        append() { return this; },
        prepend() { return this; },
        addClass() { return this; },
        css() { return this; },
        val() { return this; },
        prop() { return this; },
        find() { return this; },
        off() { return this; },
        one() { return this; },
        on(event, handler) {
            if (typeof selector === 'string' && event === 'click') {
                clickHandlers.set(selector, handler);
            }
            return this;
        },
        get: noop,
        toggleClass() { return this; },
    });
    const dependencies = {
        '../lib.js': { getHljs: noop, Popper: { createPopper: noop } },
        '../script.js': {
            saveSettings: async () => true,
            CLIENT_VERSION: 'SillyTavern:1.18.0:TauriTavern',
            eventSource: { emit: noop },
            event_types: {
                EXTENSIONS_FIRST_LOAD: 'extensions_first_load',
                EXTENSION_SETTINGS_LOADED: 'extension_settings_loaded',
            },
        },
        './popup.js': {
            POPUP_RESULT: { AFFIRMATIVE: 1, NEGATIVE: 0, CANCELLED: null },
            POPUP_TYPE: { TEXT: 1, CONFIRM: 2, INPUT: 3 },
            Popup: class FakePopup {
                static util = { popups: [] };
                static show = { confirm: async () => 1 };
                constructor(content, type, inputValue, options = {}) {
                    this.content = { scrollTop: 0, querySelector: () => null };
                    this.options = options;
                    this.result = undefined;
                }
                async show() { return 1; }
            },
        },
        './user.js': { isAdmin: () => false },
        './util/AccountStorage.js': { accountStorage: { getItem: () => null, setItem: noop } },
        './util/command-error-utils.js': { isCommandCancelled: () => false },
        './util/user-facing-error.js': { toUserFacingErrorText: error => String(error) },
        './templates.js': { renderTemplateAsync: async () => '' },
        './popup-menu.js': { initPopupMenu: noop },
        './utils.js': {
            delay: ms => ms ? new Promise(() => {}) : Promise.resolve(),
            equalsIgnoreCaseAndAccents: (left, right) => left.toLowerCase() === right.toLowerCase(),
            isSubsetOf: (superset, subset) => subset.every(item => superset.includes(item)),
            versionCompare: () => true,
        },
        './i18n.js': { t: String.raw, getCurrentLocale: () => 'en', addLocaleData: noop },
        './extensions/runtime/third-party-runtime.js': { createThirdPartyStylesheetResolver: () => ({}) },
        './extensions/runtime/asset-loader.js': {
            createExtensionAssetLoader: () => ({
                addExtensionScript: onScriptLoad ?? noop,
                preloadExtensionStyle: onStylePreload ?? noop,
                addExtensionStyle: noop,
            }),
        },
        './extensions/runtime/resource-paths.js': {
            getExtensionResourceUrl: resourceUrl,
            isThirdPartyExtension: extension => extension.startsWith('third-party/'),
        },
        '../tauri/main/services/asset-loader/lazy-assets.js': {
            ensureJQueryUiLoaded: async () => {},
            ensureSelect2Loaded: async () => {},
        },
        '../tauri/main/services/drawer-runtime/drawer-hydrator.js': {
            prefetchDrawerPartials: noop,
            ensureAllDrawersHydrated: async () => {
                await onHydrateDrawers?.();
            },
        },
        '../tauri/main/services/chat-surface/runtime.js': {
            getChatSurfaceParticipantRegistry: () => ({ isFrozen: () => false }),
        },
        './tauri/host-invoke.js': {
            hostInvoke: async (command) => {
                if (command === 'get_extensions') {
                    const list = typeof discoveredExtensions === 'function'
                        ? discoveredExtensions()
                        : discoveredExtensions;
                    return list.map((ext) => ({
                        name: ext.name,
                        extension_type: ext.type ?? 'system',
                    }));
                }
                throw new Error(`Unexpected command: ${command}`);
            },
        },
        ...moduleExports,
    };

    const source = await readFile(new URL('../src/scripts/extensions.js', import.meta.url), 'utf8');
    const { outputText } = ts.transpileModule(source, {
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
    });
    const extensions = {};
    runInNewContext(outputText, {
        exports: extensions,
        require: specifier => dependencies[specifier] ?? {},
        console: { debug: noop, log: noop, warn: noop, error: noop },
        setInterval: noop,
        structuredClone,
        AbortController,
        URL,
        CSS: { escape: value => String(value) },
        toastr: { info: noop, success: noop, warning: noop, error: noop, clear: noop },
        location: { reload: noop },
        document: { body: {} },
        $: jquery,
        fetch: async url => {
            const response = manifestResponses[url];
            if (response) {
                return response;
            }
            return { ok: false, status: 404, statusText: 'Not Found' };
        },
        ...globals,
    });
    extensions.__clickHandlers = clickHandlers;
    return extensions;
}

test('code_render migrates legacy disabled once when enabled, retries failed persist, and respects disabled code-render extension', async () => {
    let saves = 0;
    let shouldFailSave = true;
    const runner = 'third-party/JS-Slash-Runner';
    const ext = await loadExtensionsHarness({
        discoveredExtensions: [{ name: runner, type: 'local' }],
        manifestResponses: { [resourceUrl(runner, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) } },
        moduleExports: {
            '../script.js': {
                saveSettings: async () => {
                    saves++;
                    if (shouldFailSave) {
                        throw new Error('disk busy');
                    }
                },
            },
        },
    });
    await ext.startOfflineExtensionsDiscovery();
    ext.applyExtensionSettings({
        extension_settings: {
            disabledExtensions: ['code-render'],
            code_render: { enabled: false, replace_last_message_by_default: true },
        },
    });
    assert.deepEqual({ ...ext.extension_settings.code_render }, { enabled: false, replace_last_message_by_default: true });
    assert.equal(await ext.persistCodeRenderMigration(), false);
    assert.equal(saves, 0);

    ext.applyExtensionSettings({
        extension_settings: {
            disabledExtensions: [],
            code_render: { enabled: false, replace_last_message_by_default: true },
        },
    });
    assert.equal(ext.isCodeRenderDelegatedToThirdPartyRenderer(), true);
    assert.deepEqual({ ...ext.extension_settings.code_render }, { schema_version: 2, enabled: true, replace_last_message_by_default: true });
    assert.equal(await ext.persistCodeRenderMigration(), false);
    assert.equal(saves, 1);

    shouldFailSave = false;
    assert.equal(await ext.persistCodeRenderMigration(), true);
    assert.equal(await ext.persistCodeRenderMigration(), false);
    for (const schema_version of [2, 3]) {
        ext.applyExtensionSettings({ extension_settings: { code_render: { schema_version, enabled: false } } });
        assert.equal(await ext.persistCodeRenderMigration(), false);
        assert.equal(ext.extension_settings.code_render.enabled, false);
    }
    assert.equal(saves, 2);
});

test('discovery excludes unavailable or invalid built-in manifests and skips disabled built-in extensions', async () => {
    const enabled = 'code-render';
    const disabled = 'vectors';
    const missing = 'deleted-extension';
    const invalid = 'invalid-manifest';
    const activated = [];

    const extensions = await loadExtensionsHarness({
        discoveredExtensions: [
            { name: enabled, type: 'system' },
            { name: disabled, type: 'system' },
            { name: missing, type: 'system' },
            { name: invalid, type: 'system' },
        ],
        manifestResponses: {
            [resourceUrl(enabled, 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'Code Render', js: 'index.js' }) },
            [resourceUrl(disabled, 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'Vectors', js: 'index.js' }) },
            [resourceUrl(missing, 'manifest.json')]: { ok: false, status: 404, statusText: 'Not Found' },
            [resourceUrl(invalid, 'manifest.json')]: { ok: true, json: async () => null },
        },
        onScriptLoad: async (name) => { activated.push(name); },
    });

    extensions.applyExtensionSettings({
        extension_settings: {
            disabledExtensions: [disabled],
        },
    });

    const discovered = await extensions.startOfflineExtensionsDiscovery();
    assert.deepEqual(Array.from(discovered, extension => extension.name), [enabled, disabled]);
    assert.deepEqual(Array.from(extensions.extensionNames), [enabled, disabled]);
    assert.deepEqual(Object.keys(extensions.extensionTypes), [enabled, disabled]);
    assert.deepEqual({ ...extensions.findExtension(enabled) }, { name: enabled, enabled: true });
    assert.deepEqual({ ...extensions.findExtension(disabled) }, { name: disabled, enabled: false });
    assert.equal(extensions.findExtension(missing), null);
    assert.equal(extensions.findExtension(invalid), null);
    assert.deepEqual({ ...extensions.getExtensionManifest(enabled) }, { display_name: 'Code Render', js: 'index.js' });

    await extensions.activateStartupSystemExtensions({ parallelism: 1 });
    assert.deepEqual(activated, [enabled]);
});

test('startup hints eligible plugin styles before deferred activation without running scripts', async () => {
    const manifests = {
        'third-party/theme': { css: 'theme.css', js: 'main.js' },
        'third-party/off': { css: 'off.css' },
        'third-party/missing': { css: 'missing.css', dependencies: ['absent'] },
        'third-party/extras': { css: 'extras.css', requires: ['unavailable'] },
    };
    const events = [];
    const ext = await loadExtensionsHarness({
        discoveredExtensions: Object.keys(manifests).map(name => ({ name, type: 'local' })),
        manifestResponses: Object.fromEntries(Object.entries(manifests).map(([name, manifest]) =>
            [resourceUrl(name, 'manifest.json'), { ok: true, json: async () => ({ display_name: name, ...manifest }) }])),
        onStylePreload: name => events.push('hint:' + name),
        onScriptLoad: name => events.push('script:' + name),
    });
    ext.applyExtensionSettings({ extension_settings: { disabledExtensions: ['third-party/off'] } });
    await ext.startOfflineExtensionsDiscovery();
    await ext.activateStartupSystemExtensions();
    assert.deepEqual(events, ['hint:third-party/theme']);
    await ext.activateDeferredThirdPartyExtensions();
    assert.deepEqual(events, ['hint:third-party/theme', 'script:third-party/theme']);
});

test('startup overlaps locale reads, retries failed hints and merges in script order after drawer hydration', async () => {
    const events = [];
    const names = ['third-party/first', 'third-party/second', 'third-party/disabled'];
    const manifests = {};
    let release;
    const gate = new Promise(resolve => { release = resolve; });
    for (const [order, name] of names.entries()) {
        manifests[resourceUrl(name, 'manifest.json')] = { ok: true, json: async () => ({
            display_name: name, js: 'index.js', loading_order: order, i18n: { default: 'en.json' },
        }) };
        let attempts = 0;
        manifests[resourceUrl(name, 'en.json')] = { ok: true, json: async () => {
            events.push('read:' + order);
            if (order === 0) await gate;
            if (order === 1 && !attempts++) throw new Error('hint failed');
            return { order };
        } };
    }
    const ext = await loadExtensionsHarness({
        discoveredExtensions: names.map(name => ({ name, type: 'local' })),
        manifestResponses: manifests,
        onHydrateDrawers: () => events.push('hydrated'),
        onScriptLoad: name => events.push('script:' + names.indexOf(name)),
        moduleExports: {
            './i18n.js': { t: String.raw, getCurrentLocale: () => 'en', addLocaleData: (_, data) => events.push('merge:' + data.order) },
        },
    });
    ext.applyExtensionSettings({ extension_settings: { disabledExtensions: [names[2]] } });
    await ext.startOfflineExtensionsDiscovery();
    await ext.activateStartupSystemExtensions();
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(events, ['read:0', 'read:1']);
    release();
    await ext.activateDeferredThirdPartyExtensions();
    assert.deepEqual(events, ['read:0', 'read:1', 'hydrated', 'merge:0', 'script:0', 'read:1', 'merge:1', 'script:1']);
});

test('loading_order normalizes missing and invalid values strictly to 0 without breaking total order', async () => {
    const manifestMap = {
        first: { display_name: 'Z-Early', loading_order: -1000, js: 'index.js' },
        'missing-order': { display_name: 'C-Missing', js: 'index.js' },
        'invalid-suffix': { display_name: 'D-Suffix', loading_order: '12abc', js: 'index.js' },
        'invalid-exp': { display_name: 'E-Exp', loading_order: '1e3', js: 'index.js' },
        'invalid-array': { display_name: 'F-Array', loading_order: [12], js: 'index.js' },
        'zero-str': { display_name: 'G-Zero', loading_order: '0', js: 'index.js' },
        middle: { display_name: 'A-Middle', loading_order: 10, js: 'index.js' },
        late: { display_name: 'B-Late', loading_order: 100, js: 'index.js' },
    };
    const activationOrder = [];
    const manifestResponses = Object.fromEntries(
        Object.entries(manifestMap).map(([name, manifest]) => [
            resourceUrl(name, 'manifest.json'),
            { ok: true, json: async () => manifest },
        ]),
    );

    const extensions = await loadExtensionsHarness({
        discoveredExtensions: [
            'late',
            'invalid-array',
            'missing-order',
            'middle',
            'invalid-exp',
            'zero-str',
            'invalid-suffix',
            'first',
        ].map(name => ({ name, type: 'system' })),
        manifestResponses,
        onScriptLoad: async (name) => { activationOrder.push(name); },
    });

    await extensions.startOfflineExtensionsDiscovery();
    await extensions.activateStartupSystemExtensions({ parallelism: 1 });
    assert.deepEqual(activationOrder, [
        'first',
        'missing-order',
        'invalid-suffix',
        'invalid-exp',
        'invalid-array',
        'zero-str',
        'middle',
        'late',
    ]);
});

test('discovery excludes unavailable manifests and activation preserves chatSurface hook errors', async () => {
    const failure = new Error('Duplicate discriminator value "undefined"');
    const name = 'third-party/Custom-ChatSurface';
    const missing = 'third-party/Deleted-Extension';
    const invalid = 'third-party/Invalid-Manifest';
    const manifest = { js: 'index.js', hooks: { activate: 'activate', chatSurface: 'onChatSurface' } };
    let hookCalls = 0;
    let hydratedDrawersBeforeDeferred = 0;

    const extensions = await loadExtensionsHarness({
        discoveredExtensions: [name, missing, invalid].map(name => ({ name, type: 'local' })),
        manifestResponses: {
            [resourceUrl(missing, 'manifest.json')]: { ok: false, status: 404, statusText: 'Not Found' },
            [resourceUrl(invalid, 'manifest.json')]: { ok: true, json: async () => null },
            [resourceUrl(name, 'manifest.json')]: { ok: true, json: async () => manifest },
        },
        moduleExports: {
            [resourceUrl(name, manifest.js)]: {
                activate() {
                    hookCalls++;
                    throw failure;
                },
            },
        },
        onHydrateDrawers: () => { hydratedDrawersBeforeDeferred++; },
    });

    const discovered = await extensions.startOfflineExtensionsDiscovery();
    assert.deepEqual(Array.from(discovered, extension => extension.name), [name]);
    assert.deepEqual(Array.from(extensions.extensionNames), [name]);
    assert.deepEqual(Object.keys(extensions.extensionTypes), [name]);
    assert.equal(extensions.findExtension(missing), null);
    assert.equal(extensions.findExtension(invalid), null);
    await assert.rejects(extensions.activateRequiredChatSurfaceExtensions(), error => error === failure);
    assert.equal(hookCalls, 1);
    assert.equal(hydratedDrawersBeforeDeferred, 1);

    await assert.doesNotReject(extensions.activateDeferredThirdPartyExtensions());
    assert.equal(hookCalls, 2);
    assert.equal(hydratedDrawersBeforeDeferred, 1);
});

test('JS-Slash-Runner renderer capability follows its code block setting', async () => {
    const name = 'third-party/JS-Slash-Runner';
    const extensions = await loadExtensionsHarness({
        discoveredExtensions: [name].map(name => ({ name, type: 'local' })),
        manifestResponses: {
            [resourceUrl(name, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) },
        },
    });
    await extensions.startOfflineExtensionsDiscovery();

    assert.deepEqual(
        Array.from(extensions.getEnabledChatSurfaceRendererCapabilities(), ({ extensionName, participantId }) => ({ extensionName, participantId })),
        [{ extensionName: 'JS-Slash-Runner', participantId: 'js-slash-runner/message-runtime' }],
    );
    assert.equal(extensions.isCodeRenderDelegatedToThirdPartyRenderer(), true);

    extensions.extension_settings.tavern_helper = { render: { enabled: false } };
    assert.equal(extensions.getEnabledChatSurfaceRendererCapabilities().length, 1);
    assert.equal(extensions.isCodeRenderDelegatedToThirdPartyRenderer(), false);
    extensions.extension_settings.disabledExtensions.push(name);
    assert.equal(extensions.getEnabledChatSurfaceRendererCapabilities().length, 0);
    assert.equal(extensions.isCodeRenderDelegatedToThirdPartyRenderer(), false);
});

test('runner activation loads script and enable/disable hooks run in order', async () => {
    const name = 'third-party/JS-Slash-Runner';
    const order = [];
    const ext = await loadExtensionsHarness({
        discoveredExtensions: [{ name, type: 'local' }],
        manifestResponses: {
            [resourceUrl(name, 'manifest.json')]: { ok: true, json: async () =>
                ({ js: 'index.js', hooks: { disable: 'disable', enable: 'enable' } }) },
        },
        onScriptLoad: () => order.push('load'),
        moduleExports: {
            [resourceUrl(name, 'index.js')]: {
                enable: () => order.push('enable'),
                disable: () => order.push('disable'),
            },
            './utils.js': {
                delay: ms => ms ? new Promise(() => {}) : Promise.resolve(),
                equalsIgnoreCaseAndAccents: (a, b) => a === b,
                versionCompare: () => true,
                isSubsetOf: () => true,
            },
        },
    });
    await ext.activateOfflineExtensions();
    assert.deepEqual(order, ['load']);
    order.length = 0;
    await ext.disableExtension(name, false);
    assert.equal(ext.extension_settings.disabledExtensions.includes(name), true);
    await ext.enableExtension(name, false);
    assert.equal(ext.extension_settings.disabledExtensions.includes(name), false);
    assert.deepEqual(order, ['disable', 'enable']);
});

test('ST-Prompt-Template delegation requires active extension and follows explicit internal disable', async () => {
    const name = 'third-party/ST-Prompt-Template';
    const extensions = await loadExtensionsHarness({
        discoveredExtensions: [name].map(name => ({ name, type: 'local' })),
        manifestResponses: {
            [resourceUrl(name, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) },
        },
    });
    await extensions.startOfflineExtensionsDiscovery();
    assert.equal(extensions.isPromptTemplateDelegatedToThirdParty(), false);
    await extensions.activateDeferredThirdPartyExtensions();
    assert.equal(extensions.isPromptTemplateDelegatedToThirdParty(), true);
    extensions.extension_settings['ST-Prompt-Template'] = { enabled: false };
    assert.equal(extensions.isPromptTemplateDelegatedToThirdParty(), false);
});

test('renderer conflict is reported only when both code block renderers are enabled', async () => {
    const jsSlashRunner = 'third-party/JS-Slash-Runner';
    const littleWhiteBox = 'third-party/LittleWhiteBox';
    const extensions = await loadExtensionsHarness({
        discoveredExtensions: [jsSlashRunner, littleWhiteBox].map(name => ({ name, type: 'local' })),
        manifestResponses: {
            [resourceUrl(jsSlashRunner, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) },
            [resourceUrl(littleWhiteBox, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) },
        },
    });
    await extensions.startOfflineExtensionsDiscovery();

    await assert.rejects(
        extensions.activateRequiredChatSurfaceExtensions(),
        error => error instanceof extensions.ChatSurfaceRendererConflictError,
    );

    extensions.extension_settings.LittleWhiteBox = { renderEnabled: false };
    await assert.doesNotReject(extensions.activateRequiredChatSurfaceExtensions());
});

test('hot-installed ChatSurface extension stays deferred until reload, keeps native runtime active, and cannot be sneak-activated by later installs', async () => {
    const codeRender = 'code-render';
    const runner = 'third-party/JS-Slash-Runner';
    const helper = 'third-party/Normal-Helper';
    const discovered = [{ name: codeRender, type: 'system' }];
    const manifestResponses = {
        [resourceUrl(codeRender, 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'Code Render', js: 'index.js' }) },
        [resourceUrl(runner, 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'JS Slash Runner', js: 'index.js' }) },
        [resourceUrl(helper, 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'Normal Helper', js: 'index.js' }) },
    };
    const activated = [];
    const infoToasts = [];
    let reloads = 0;

    const ext = await loadExtensionsHarness({
        discoveredExtensions: () => discovered,
        manifestResponses,
        onScriptLoad: async (name) => { activated.push(name); },
        moduleExports: {
            './tauri/ipc/extensions-ipc.js': {
                installExtension: async ({ url }) => {
                    if (url.includes('JS-Slash-Runner')) {
                        discovered.push({ name: runner, type: 'local' });
                        return { display_name: 'JS Slash Runner', folderName: 'JS-Slash-Runner', extensionPath: '/ext/JS-Slash-Runner' };
                    }
                    discovered.push({ name: helper, type: 'local' });
                    return { display_name: 'Normal Helper', folderName: 'Normal-Helper', extensionPath: '/ext/Normal-Helper' };
                },
            },
            './util/AccountStorage.js': {
                accountStorage: { getItem: () => '1', setItem: () => {} },
            },
        },
        globals: {
            toastr: {
                info: (message, title, options) => { infoToasts.push({ message, title, options }); },
                success: () => {},
                warning: () => {},
                error: () => {},
                clear: () => {},
            },
            location: { reload: () => { reloads++; } },
        },
    });

    await ext.activateStartupSystemExtensions();
    assert.deepEqual(activated, [codeRender]);

    // Hot-install JS-Slash-Runner while session is running (even with empty chat / unfrozen registry).
    assert.equal(await ext.installExtension('https://example.com/JS-Slash-Runner', false), true);
    assert.deepEqual(activated, [codeRender]);
    assert.equal(ext.getEnabledChatSurfaceRendererCapabilities().length, 0);
    assert.equal(ext.isCodeRenderDelegatedToThirdPartyRenderer(), false);

    // Sticky clickable reload toast must be surfaced for standalone install.
    const stickyToast = infoToasts.find(item => item.options?.timeOut === 0 && item.options?.extendedTimeOut === 0);
    assert.ok(stickyToast, 'expected sticky reload toast after deferred ChatSurface install');
    assert.equal(typeof stickyToast.options.onclick, 'function');
    stickyToast.options.onclick();
    assert.equal(reloads, 1);

    // Installing another ordinary extension in an empty chat must NOT sneak-activate the deferred ChatSurface extension.
    assert.equal(await ext.installExtension('https://example.com/Normal-Helper', false), true);
    assert.deepEqual(activated, [codeRender, helper]);
    await ext.activateDeferredThirdPartyExtensions();
    assert.deepEqual(activated, [codeRender, helper]);
    assert.equal(ext.isCodeRenderDelegatedToThirdPartyRenderer(), false);
});

test('activateOfflineExtensions enforces single ChatSurface code-block renderer conflict check', async () => {
    const jsSlashRunner = 'third-party/JS-Slash-Runner';
    const littleWhiteBox = 'third-party/LittleWhiteBox';
    const activated = [];
    const ext = await loadExtensionsHarness({
        discoveredExtensions: [
            { name: jsSlashRunner, type: 'local' },
            { name: littleWhiteBox, type: 'local' },
        ],
        manifestResponses: {
            [resourceUrl(jsSlashRunner, 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'JS Slash Runner', js: 'index.js' }) },
            [resourceUrl(littleWhiteBox, 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'LittleWhiteBox', js: 'index.js' }) },
        },
        onScriptLoad: async (name) => { activated.push(name); },
    });

    await assert.rejects(
        ext.activateOfflineExtensions(),
        error => error instanceof ext.ChatSurfaceRendererConflictError,
    );
    assert.deepEqual(activated, []);
});

test('persistCodeRenderMigration retries when saveSettings returns false without throwing', async () => {
    let saveResult = false;
    let saves = 0;
    const ext = await loadExtensionsHarness({
        discoveredExtensions: [{ name: 'code-render', type: 'system' }],
        manifestResponses: {
            [resourceUrl('code-render', 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) },
        },
        moduleExports: {
            '../script.js': {
                saveSettings: async () => {
                    saves++;
                    return saveResult;
                },
                CLIENT_VERSION: 'SillyTavern:1.18.0:TauriTavern',
                eventSource: { emit: () => {} },
                event_types: { EXTENSIONS_FIRST_LOAD: 'extensions_first_load' },
            },
        },
    });

    ext.applyExtensionSettings({
        extension_settings: {
            disabledExtensions: [],
            code_render: { enabled: false },
        },
    });
    assert.equal(await ext.persistCodeRenderMigration(), false);
    assert.equal(saves, 1);

    saveResult = true;
    assert.equal(await ext.persistCodeRenderMigration(), true);
    assert.equal(saves, 2);
    assert.equal(await ext.persistCodeRenderMigration(), false);
    assert.equal(saves, 2);
});

test('enableExtension and disableExtension roll back only their own entry on concurrent failure or saveSettings === false', async () => {
    const extA = 'third-party/Ext-A';
    const extB = 'third-party/Ext-B';
    const runner = 'third-party/JS-Slash-Runner';
    let releaseA;
    let saveShouldFail = false;
    let reloads = 0;

    const ext = await loadExtensionsHarness({
        discoveredExtensions: [
            { name: extA, type: 'local' },
            { name: extB, type: 'local' },
            { name: runner, type: 'local' },
        ],
        manifestResponses: {
            [resourceUrl(extA, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js', hooks: { enable: 'onEnable' } }) },
            [resourceUrl(extB, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) },
            [resourceUrl(runner, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) },
        },
        moduleExports: {
            [resourceUrl(extA, 'index.js')]: {
                onEnable: async () => {
                    await new Promise((resolve) => { releaseA = resolve; });
                    throw new Error('enable hook failed');
                },
            },
            '../script.js': {
                saveSettings: async () => !saveShouldFail,
                CLIENT_VERSION: 'SillyTavern:1.18.0:TauriTavern',
                eventSource: { emit: () => {} },
                event_types: { EXTENSIONS_FIRST_LOAD: 'extensions_first_load' },
            },
        },
        globals: {
            location: { reload: () => { reloads++; } },
        },
    });

    await ext.activateOfflineExtensions();
    ext.extension_settings.disabledExtensions = [extA, extB];

    // Start enabling A (paused in hook) and enable B concurrently; A fails and must NOT re-disable B.
    const enableAPromise = ext.enableExtension(extA, true);
    await Promise.resolve();
    await ext.enableExtension(extB, false);
    assert.deepEqual([...ext.extension_settings.disabledExtensions], []);

    releaseA();
    await assert.rejects(enableAPromise, /enable hook failed/);
    assert.deepEqual([...ext.extension_settings.disabledExtensions], [extA]);
    assert.equal(reloads, 0);

    // disableExtension with saveSettings() === false must roll back disabledExtensions and NOT reload.
    saveShouldFail = true;
    await assert.rejects(ext.disableExtension(runner, true), /Failed to save extension settings/);
    assert.equal(ext.extension_settings.disabledExtensions.includes(runner), false);
    assert.equal(reloads, 0);

    // Succeeding enable/disable still does not get broken by prior rollback.
    saveShouldFail = false;
    await ext.disableExtension(runner, false);
    assert.equal(ext.extension_settings.disabledExtensions.includes(runner), true);
});

test('showExtensionsDetails cancelled close skips bulk toggle commit and does not reload', async () => {
    const extA = 'third-party/Ext-A';
    let saveCalls = 0;
    let reloads = 0;
    let capturedPopup = null;
    let toggleAllHandler = null;

    const makeFakeElement = (tag) => {
        const el = {
            tagName: tag,
            classList: { add: () => {}, remove: () => {}, toggle: () => {} },
            dataset: {},
            children: [],
            listeners: {},
            textContent: '',
            title: '',
            append(...items) { this.children.push(...items); },
            appendChild(item) { this.children.push(item); return item; },
            addEventListener(event, fn) {
                this.listeners[event] = fn;
                if (this.title === 'Bulk toggle third-party extensions.' && event === 'click') {
                    toggleAllHandler = fn;
                }
            },
            remove() {},
        };
        return el;
    };

    const POPUP_RESULT = { AFFIRMATIVE: 1, NEGATIVE: 0, CANCELLED: null };
    class TestPopup {
        static util = { popups: [] };
        constructor(content, type, inputValue, options = {}) {
            this.content = { scrollTop: 0, querySelector: () => null };
            this.options = options;
            this.result = undefined;
            capturedPopup = this;
        }
        show() {
            return new Promise((resolve) => {
                this._resolve = resolve;
            });
        }
        async closeWith(result) {
            this.result = result;
            const ok = await this.options.onClosing?.(this);
            if (ok) {
                this._resolve(result);
            }
        }
    }

    const ext = await loadExtensionsHarness({
        discoveredExtensions: [{ name: extA, type: 'local' }],
        manifestResponses: {
            [resourceUrl(extA, 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'Ext A', js: 'index.js' }) },
        },
        moduleExports: {
            './popup.js': {
                POPUP_RESULT,
                POPUP_TYPE: { TEXT: 1, CONFIRM: 2, INPUT: 3 },
                Popup: TestPopup,
            },
            '../script.js': {
                saveSettings: async () => {
                    saveCalls++;
                    return true;
                },
                CLIENT_VERSION: 'SillyTavern:1.18.0:TauriTavern',
                eventSource: { emit: () => {} },
                event_types: { EXTENSIONS_FIRST_LOAD: 'extensions_first_load' },
            },
            './tauri/ipc/extensions-ipc.js': {
                getExtensionVersion: async () => null,
            },
        },
        globals: {
            document: {
                body: {},
                createElement: makeFakeElement,
                querySelector: () => null,
            },
            location: { reload: () => { reloads++; } },
        },
    });

    await ext.activateOfflineExtensions();
    const showDetails = ext.__clickHandlers.get('#extensions_details');
    assert.equal(typeof showDetails, 'function');

    // Open popup, trigger bulk toggle, then cancel (Esc / completeCancelled).
    const cancelledRun = showDetails();
    assert.ok(capturedPopup);
    assert.equal(typeof toggleAllHandler, 'function');
    toggleAllHandler();
    await capturedPopup.closeWith(POPUP_RESULT.CANCELLED);
    await cancelledRun;

    assert.equal(ext.extension_settings.disabledExtensions.includes(extA), false);
    assert.equal(saveCalls, 0);
    assert.equal(reloads, 0);

    // Reopen, trigger bulk toggle, and confirm close -> commits toggle, saves, and reloads.
    const confirmedRun = showDetails();
    toggleAllHandler();
    await capturedPopup.closeWith(POPUP_RESULT.AFFIRMATIVE);
    await confirmedRun;

    assert.equal(ext.extension_settings.disabledExtensions.includes(extA), true);
    assert.ok(saveCalls >= 1);
    assert.equal(reloads, 1);
});

test('lumentavern-version default-disabled migration disables upgraded configs, cleans legacy tauritavern-version, skips startup activation, and retries failed persist', async () => {
    const activated = [];
    const listeners = new Map();
    let saves = 0;
    let saveMode = 'throw';

    const eventSource = {
        emit: async (type) => {
            const list = [...(listeners.get(type) ?? [])];
            for (const entry of list) {
                if (entry.once) {
                    listeners.get(type)?.delete(entry);
                }
                await entry.fn();
            }
        },
        once: (type, fn) => {
            if (!listeners.has(type)) listeners.set(type, new Set());
            listeners.get(type).add({ fn, once: true });
        },
        on: (type, fn) => {
            if (!listeners.has(type)) listeners.set(type, new Set());
            listeners.get(type).add({ fn, once: false });
        },
        removeListener: (type, fn) => {
            const set = listeners.get(type);
            if (!set) return;
            for (const entry of set) {
                if (entry.fn === fn) set.delete(entry);
            }
        },
    };

    const ext = await loadExtensionsHarness({
        discoveredExtensions: [
            { name: 'code-render', type: 'system' },
            { name: 'lumentavern-version', type: 'system' },
        ],
        manifestResponses: {
            [resourceUrl('code-render', 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'Code Render', js: 'index.js' }) },
            [resourceUrl('lumentavern-version', 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'LumenTavern Version', js: 'index.js' }) },
        },
        onScriptLoad: async (name) => { activated.push(name); },
        moduleExports: {
            '../script.js': {
                saveSettings: async () => {
                    saves++;
                    if (saveMode === 'throw') throw new Error('disk busy');
                    if (saveMode === 'false') return false;
                    return true;
                },
                CLIENT_VERSION: 'SillyTavern:1.18.0:LumenTavern',
                eventSource,
                event_types: {
                    APP_READY: 'app_ready',
                    EXTENSIONS_FIRST_LOAD: 'extensions_first_load',
                    EXTENSION_SETTINGS_LOADED: 'extension_settings_loaded',
                    SETTINGS_UPDATED: 'settings_updated',
                },
            },
        },
    });

    // Legacy user without default_disabled_migrated and without tauritavern-version in disabledExtensions.
    ext.applyExtensionSettings({
        extension_settings: {
            disabledExtensions: ['caption'],
        },
    });
    assert.deepEqual([...ext.extension_settings.disabledExtensions], ['caption', 'lumentavern-version']);
    assert.deepEqual({ ...ext.extension_settings.lumentavern_version }, { default_disabled_migrated: true });

    // Legacy user with retired tauritavern-version in disabledExtensions -> replaced with lumentavern-version.
    ext.applyExtensionSettings({
        extension_settings: {
            disabledExtensions: ['caption', 'tauritavern-version'],
        },
    });
    assert.deepEqual([...ext.extension_settings.disabledExtensions], ['caption', 'lumentavern-version']);
    assert.deepEqual({ ...ext.extension_settings.lumentavern_version }, { default_disabled_migrated: true });

    await ext.startOfflineExtensionsDiscovery();
    await ext.activateStartupSystemExtensions({ parallelism: 1 });
    assert.deepEqual(activated, ['code-render']);

    // APP_READY triggers migration persist; throwing saveSettings fails silently and stays pending for retry.
    await ext.initExtensions();
    await eventSource.emit('app_ready');
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(saves, 1);

    // Returning false also keeps migration pending.
    saveMode = 'false';
    assert.equal(await ext.persistExtensionMigrations(), false);
    assert.equal(saves, 2);

    // Succeeding save clears pending flag so subsequent calls are no-ops.
    saveMode = 'ok';
    assert.equal(await ext.persistExtensionMigrations(), true);
    assert.equal(saves, 3);
    assert.equal(await ext.persistExtensionMigrations(), false);
    assert.equal(saves, 3);
});

test('lumentavern-version remains enabled after migration when user re-enables it', async () => {
    const activated = [];
    let saves = 0;

    const ext = await loadExtensionsHarness({
        discoveredExtensions: [
            { name: 'lumentavern-version', type: 'system' },
        ],
        manifestResponses: {
            [resourceUrl('lumentavern-version', 'manifest.json')]: { ok: true, json: async () => ({ display_name: 'LumenTavern Version', js: 'index.js' }) },
        },
        onScriptLoad: async (name) => { activated.push(name); },
        moduleExports: {
            '../script.js': {
                saveSettings: async () => {
                    saves++;
                    return true;
                },
                CLIENT_VERSION: 'SillyTavern:1.18.0:LumenTavern',
                eventSource: { emit: () => {} },
                event_types: { EXTENSIONS_FIRST_LOAD: 'extensions_first_load' },
            },
        },
    });

    ext.applyExtensionSettings({
        extension_settings: {
            disabledExtensions: ['caption'],
            lumentavern_version: { default_disabled_migrated: true },
        },
    });
    assert.deepEqual([...ext.extension_settings.disabledExtensions], ['caption']);
    assert.equal(await ext.persistExtensionMigrations(), false);
    assert.equal(saves, 0);

    await ext.startOfflineExtensionsDiscovery();
    await ext.activateStartupSystemExtensions({ parallelism: 1 });
    assert.deepEqual(activated, ['lumentavern-version']);
});
