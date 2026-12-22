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
        '../lib.js': { Popper: { createPopper: noop } },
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
            isSubsetOf: (superset, subset) => subset.every(item => superset.includes(item)),
            versionCompare: () => true,
        },
        './i18n.js': { t: String.raw, getCurrentLocale: () => 'en', addLocaleData: noop },
        './extensions/runtime/asset-loader.js': {
            createExtensionAssetLoader: () => ({
                addExtensionScript: onScriptLoad ?? noop,
                addExtensionStyle: noop,
            }),
        },
        './extensions/runtime/resource-paths.js': {
            getExtensionResourceUrl: resourceUrl,
        },
        './tauri/host-invoke.js': {
            hostInvoke: async (command) => {
                if (command === 'get_extensions') {
                    return discoveredExtensions.map((ext) => ({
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
        console: { debug: noop, log: noop, warn: noop },
        setInterval: noop,
        structuredClone,
        document: { body: {} },
        $: () => jquery,
        fetch: async url => {
            if (url === '/api/extensions/discover') {
                return { ok: true, json: async () => discoveredExtensions };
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
