import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import ts from 'typescript';

const resourceUrl = (extension, path) => `/scripts/extensions/${extension}/${path}`;

async function loadExtensionsHarness({
    discoveredNames,
    manifestResponses,
    moduleExports = {},
    onScriptLoad,
    onHydrateDrawers,
}) {
    const noop = () => {};
    const jquery = {
        append() { return this; },
        css() { return this; },
        val() { return this; },
        prop() { return this; },
        on() { return this; },
        get: noop,
        toggleClass: noop,
    };
    const dependencies = {
        '../lib.js': { getHljs: noop, Popper: { createPopper: noop } },
        '../script.js': {
            CLIENT_VERSION: 'SillyTavern:1.18.0:TauriTavern',
            eventSource: { emit: noop },
            event_types: { EXTENSIONS_FIRST_LOAD: 'extensions_first_load' },
        },
        './templates.js': { renderTemplateAsync: noop },
        './popup-menu.js': { initPopupMenu: noop },
        './utils.js': {
            delay: noop,
            equalsIgnoreCaseAndAccents: (left, right) => left.toLowerCase() === right.toLowerCase(),
        },
        './i18n.js': { t: String.raw },
        './extensions/runtime/third-party-runtime.js': { createThirdPartyStylesheetResolver: () => ({}) },
        './extensions/runtime/asset-loader.js': {
            createExtensionAssetLoader: () => ({
                addExtensionScript: onScriptLoad ?? noop,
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
            ensureAllDrawersHydrated: async () => {
                await onHydrateDrawers?.();
            },
        },
        '../tauri/main/services/tavern-helper/host-runtime-gate.js': {
            awaitScopedScriptRuntimeReconcile: async () => {},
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
        console: { debug: noop, log: noop, warn: noop },
        setInterval: noop,
        document: { body: {} },
        $: () => jquery,
        fetch: async url => {
            if (url === '/api/extensions/discover') {
                return { ok: true, json: async () => discoveredNames.map(name => ({ name, type: 'local' })) };
            }
            const response = manifestResponses[url];
            if (response) {
                return response;
            }
            return { ok: false, status: 404, statusText: 'Not Found' };
        },
    });
    return extensions;
}

test('discovery excludes unavailable manifests and activation preserves chatSurface hook errors', async () => {
    const failure = new Error('Duplicate discriminator value "undefined"');
    const name = 'third-party/Custom-ChatSurface';
    const missing = 'third-party/Deleted-Extension';
    const invalid = 'third-party/Invalid-Manifest';
    const manifest = { js: 'index.js', hooks: { activate: 'activate', chatSurface: 'onChatSurface' } };
    let hookCalls = 0;
    let hydratedDrawersBeforeDeferred = 0;

    const extensions = await loadExtensionsHarness({
        discoveredNames: [name, missing, invalid],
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
    assert.equal(hydratedDrawersBeforeDeferred, 0);

    await assert.doesNotReject(extensions.activateDeferredThirdPartyExtensions());
    assert.equal(hookCalls, 2);
    assert.equal(hydratedDrawersBeforeDeferred, 1);
});

test('loading_order normalizes missing and invalid values strictly to 0 without breaking total order', async () => {
    const manifestMap = {
        'third-party/first': { display_name: 'Z-Early', loading_order: -1000, js: 'index.js' },
        'third-party/missing-order': { display_name: 'C-Missing', js: 'index.js' },
        'third-party/invalid-suffix': { display_name: 'D-Suffix', loading_order: '12abc', js: 'index.js' },
        'third-party/invalid-exp': { display_name: 'E-Exp', loading_order: '1e3', js: 'index.js' },
        'third-party/invalid-array': { display_name: 'F-Array', loading_order: [12], js: 'index.js' },
        'third-party/zero-str': { display_name: 'G-Zero', loading_order: '0', js: 'index.js' },
        'third-party/middle': { display_name: 'A-Middle', loading_order: 10, js: 'index.js' },
        'third-party/late': { display_name: 'B-Late', loading_order: 100, js: 'index.js' },
    };
    const activationOrder = [];
    const manifestResponses = Object.fromEntries(
        Object.entries(manifestMap).map(([name, manifest]) => [
            resourceUrl(name, 'manifest.json'),
            { ok: true, json: async () => manifest },
        ]),
    );

    const extensions = await loadExtensionsHarness({
        discoveredNames: [
            'third-party/late',
            'third-party/invalid-array',
            'third-party/missing-order',
            'third-party/middle',
            'third-party/invalid-exp',
            'third-party/zero-str',
            'third-party/invalid-suffix',
            'third-party/first',
        ],
        manifestResponses,
        onScriptLoad: async (name) => { activationOrder.push(name); },
    });

    await extensions.startOfflineExtensionsDiscovery();
    await extensions.activateDeferredThirdPartyExtensions({ parallelism: 1 });
    assert.deepEqual(activationOrder, [
        'third-party/first',
        'third-party/missing-order',
        'third-party/invalid-suffix',
        'third-party/invalid-exp',
        'third-party/invalid-array',
        'third-party/zero-str',
        'third-party/middle',
        'third-party/late',
    ]);
});

test('JS-Slash-Runner renderer capability follows its code block setting', async () => {
    const name = 'third-party/JS-Slash-Runner';
    const extensions = await loadExtensionsHarness({
        discoveredNames: [name],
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
});

test('ST-Prompt-Template delegation follows enablement and explicit internal disable', async () => {
    const name = 'third-party/ST-Prompt-Template';
    const extensions = await loadExtensionsHarness({
        discoveredNames: [name],
        manifestResponses: {
            [resourceUrl(name, 'manifest.json')]: { ok: true, json: async () => ({ js: 'index.js' }) },
        },
    });
    await extensions.startOfflineExtensionsDiscovery();
    assert.equal(extensions.isPromptTemplateDelegatedToThirdParty(), true);
    extensions.extension_settings['ST-Prompt-Template'] = { enabled: false };
    assert.equal(extensions.isPromptTemplateDelegatedToThirdParty(), false);
});

test('renderer conflict is reported only when both code block renderers are enabled', async () => {
    const jsSlashRunner = 'third-party/JS-Slash-Runner';
    const littleWhiteBox = 'third-party/LittleWhiteBox';
    const extensions = await loadExtensionsHarness({
        discoveredNames: [jsSlashRunner, littleWhiteBox],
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
