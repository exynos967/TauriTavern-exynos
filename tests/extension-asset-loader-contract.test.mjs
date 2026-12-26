import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import test from 'node:test';

import { createExtensionAssetLoader } from '../src/scripts/extensions/runtime/asset-loader.js';
import { resolveExtensionAssetPath } from '../src/scripts/extensions/runtime/manifest-assets.js';

const SCRIPT_HOOK_GLOBAL_KEY = '__TT_ASSET_LOADER_SCRIPT_STUBS__';
const scriptStubs = new Map();
globalThis[SCRIPT_HOOK_GLOBAL_KEY] = scriptStubs;

const moduleHook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (specifier.startsWith('tt-ext-script:')) {
            return { url: specifier, shortCircuit: true };
        }
        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (url.startsWith('tt-ext-script:')) {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const stub = globalThis.${SCRIPT_HOOK_GLOBAL_KEY}.get(${JSON.stringify(url)});
                    if (stub) {
                        await stub();
                    }
                    export const loaded = true;
                `,
            };
        }
        return nextLoad(url, context);
    },
});

test.after(() => {
    moduleHook.deregister();
    delete globalThis[SCRIPT_HOOK_GLOBAL_KEY];
});

function installFakeTimers(t) {
    let now = 0;
    let nextId = 1;
    /** @type {Map<number, { fireAt: number; callback: Function }>} */
    const timers = new Map();
    const originalSetTimeout = globalThis.setTimeout;
    const originalClearTimeout = globalThis.clearTimeout;

    globalThis.setTimeout = (callback, delay = 0, ...args) => {
        const id = nextId++;
        timers.set(id, {
            fireAt: now + Math.max(0, Number(delay) || 0),
            callback: () => callback(...args),
        });
        return id;
    };
    globalThis.clearTimeout = (id) => {
        timers.delete(id);
    };

    t.after(() => {
        timers.clear();
        globalThis.setTimeout = originalSetTimeout;
        globalThis.clearTimeout = originalClearTimeout;
    });

    return {
        pendingCount() {
            return timers.size;
        },
        tick(ms) {
            const target = now + ms;
            while (true) {
                let earliestId = null;
                let earliest = null;
                for (const [id, entry] of timers.entries()) {
                    if (entry.fireAt <= target && (!earliest || entry.fireAt < earliest.fireAt)) {
                        earliest = entry;
                        earliestId = id;
                    }
                }
                if (earliestId === null) {
                    break;
                }
                timers.delete(earliestId);
                now = earliest.fireAt;
                earliest.callback();
            }
            now = target;
        },
    };
}

function installFakeDocument(t, { onAppendHead, onAppendBody } = {}) {
    const byId = new Map();
    const headChildren = [];
    const bodyChildren = [];
    const removedElements = [];

    function makeElement(tagName) {
        const el = {
            tagName: tagName.toUpperCase(),
            id: '',
            rel: '',
            relList: { supports: rel => rel === 'preload' },
            type: '',
            href: '',
            src: '',
            async: false,
            dataset: {},
            onload: null,
            onerror: null,
            _parent: null,
            remove() {
                removedElements.push(el);
                if (el.id && byId.get(el.id) === el) {
                    byId.delete(el.id);
                }
                if (el._parent) {
                    const idx = el._parent.indexOf(el);
                    if (idx !== -1) el._parent.splice(idx, 1);
                    el._parent = null;
                }
            },
        };
        return el;
    }

    const fakeDocument = {
        createElement(tagName) {
            return makeElement(tagName);
        },
        getElementById(id) {
            return byId.get(id) ?? null;
        },
        head: {
            appendChild(el) {
                el._parent = headChildren;
                headChildren.push(el);
                if (el.id) byId.set(el.id, el);
                onAppendHead?.(el);
                return el;
            },
        },
        body: {
            appendChild(el) {
                el._parent = bodyChildren;
                bodyChildren.push(el);
                if (el.id) byId.set(el.id, el);
                onAppendBody?.(el);
                return el;
            },
        },
    };

    const previousDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
    Object.defineProperty(globalThis, 'document', {
        configurable: true,
        writable: true,
        value: fakeDocument,
    });
    t.after(() => {
        if (previousDocument) {
            Object.defineProperty(globalThis, 'document', previousDocument);
        } else {
            delete globalThis.document;
        }
    });

    return { document: fakeDocument, headChildren, bodyChildren, removedElements };
}

async function flushMicrotasks(rounds = 8) {
    for (let i = 0; i < rounds; i += 1) {
        await Promise.resolve();
    }
}

test('stylesheet hint uses the real compatibility URL and its failure does not block activation', async t => {
    const dom = installFakeDocument(t, { onAppendHead: link => {
        if (link.rel === 'stylesheet') link.onload();
    } });
    const loader = createExtensionAssetLoader({
        sanitizeSelector: value => value,
        getExtensionResourceUrl: (name, path) => '/' + name + '/' + path,
        isThirdPartyExtension: () => true,
        resolveThirdPartyStylesheetUrl: async url => url + '?ttCompat=layer',
    });
    const manifest = { css: ['colors.css'] };
    await loader.preloadExtensionStyle('theme', manifest);
    const [hint] = dom.headChildren;
    assert.equal(hint.rel, 'preload');
    assert.equal(hint.as, 'style');
    assert.equal(hint.href, '/theme/colors.css?ttCompat=layer');
    hint.onerror();
    assert.equal(dom.headChildren.length, 0);
    await loader.addExtensionStyle('theme', manifest);
    assert.equal(dom.headChildren[0].rel, 'stylesheet');
    assert.equal(dom.headChildren[0].href, hint.href);
});

test('resolveExtensionAssetPath and asset loader reject invalid multi-element, empty, blank, and non-string manifest assets', async (t) => {
    installFakeTimers(t);
    const dom = installFakeDocument(t);

    assert.equal(resolveExtensionAssetPath('style.css'), 'style.css');
    assert.equal(resolveExtensionAssetPath(['style.css']), 'style.css');

    for (const invalid of [
        ['a.css', 'b.css'],
        [],
        '',
        '   ',
        ['   '],
        [42],
        42,
        null,
        undefined,
        {},
    ]) {
        assert.equal(resolveExtensionAssetPath(invalid), null, `expected null for ${JSON.stringify(invalid)}`);
    }

    let resourceUrlCalls = 0;
    const loader = createExtensionAssetLoader({
        sanitizeSelector: (value) => value.replace(/[^a-z0-9_-]/gi, '_'),
        getExtensionResourceUrl: () => {
            resourceUrlCalls += 1;
            return 'http://tauri.localhost/should-not-resolve';
        },
        isThirdPartyExtension: () => false,
        resolveThirdPartyStylesheetUrl: async (url) => url,
    });

    for (const badField of [['a.css', 'b.css'], [], '   ', ['  '], 123, { path: 'a.css' }]) {
        await assert.rejects(
            loader.addExtensionStyle('broken-style-ext', { css: badField }),
            /manifest field "css" must be a string or single-item string array/,
        );
    }

    for (const badField of [['a.js', 'b.js'], [], '   ', [''], 456, { path: 'a.js' }]) {
        await assert.rejects(
            loader.addExtensionScript('broken-script-ext', { js: badField }),
            /manifest field "js" must be a string or single-item string array/,
        );
    }

    assert.equal(resourceUrlCalls, 0);
    assert.equal(dom.headChildren.length, 0);
    assert.equal(dom.bodyChildren.length, 0);
});

test('addExtensionStyle skips idempotently when loaded and allows reinstall after error or load timeout', async (t) => {
    const clock = installFakeTimers(t);
    const appendedLinks = [];
    const dom = installFakeDocument(t, {
        onAppendHead(el) {
            appendedLinks.push(el);
        },
    });

    let resolveUrlCalls = 0;
    let preprocessCalls = 0;
    const loader = createExtensionAssetLoader({
        sanitizeSelector: (value) => value,
        getExtensionResourceUrl: (name, path) => {
            resolveUrlCalls += 1;
            return `http://tauri.localhost/scripts/extensions/${name}/${path}`;
        },
        isThirdPartyExtension: () => false,
        resolveThirdPartyStylesheetUrl: async (url) => {
            preprocessCalls += 1;
            return url;
        },
        styleLoadTimeoutMs: 500,
    });

    // 1. First attempt fails via link.onerror -> marked unloaded, not stuck.
    const firstAttempt = loader.addExtensionStyle('sample-ext', { css: ['style.css'] });
    await flushMicrotasks();
    assert.equal(appendedLinks.length, 1);
    appendedLinks[0].onerror({ type: 'network-error' });
    await assert.rejects(firstAttempt, /stylesheet load failed \(network-error\)/);
    assert.equal(appendedLinks[0].dataset.tauritavernLoaded, 'false');
    assert.equal(clock.pendingCount(), 0);

    // 2. Second attempt removes failed link, then times out -> marked unloaded.
    const secondAttempt = loader.addExtensionStyle('sample-ext', { css: ['style.css'] });
    await flushMicrotasks();
    assert.equal(dom.removedElements.includes(appendedLinks[0]), true);
    assert.equal(appendedLinks.length, 2);
    clock.tick(500);
    await assert.rejects(secondAttempt, /stylesheet load timed out after 500ms/);
    assert.equal(appendedLinks[1].dataset.tauritavernLoaded, 'false');

    // Late onload on the timed-out link must not flip dataset to loaded.
    appendedLinks[1].onload();
    assert.equal(appendedLinks[1].dataset.tauritavernLoaded, 'false');

    // 3. Third attempt removes timed-out link, succeeds on onload, and marks loaded.
    const thirdAttempt = loader.addExtensionStyle('sample-ext', { css: 'style.css' });
    await flushMicrotasks();
    assert.equal(dom.removedElements.includes(appendedLinks[1]), true);
    assert.equal(appendedLinks.length, 3);
    appendedLinks[2].onload();
    await thirdAttempt;
    assert.equal(appendedLinks[2].dataset.tauritavernLoaded, 'true');
    assert.equal(clock.pendingCount(), 0);

    // 4. Fourth attempt is an idempotent no-op (does not remove, resolve URL, or append).
    const callsBeforeIdempotent = resolveUrlCalls;
    await loader.addExtensionStyle('sample-ext', { css: 'style.css' });
    assert.equal(resolveUrlCalls, callsBeforeIdempotent);
    assert.equal(appendedLinks.length, 3);
    assert.equal(dom.headChildren.length, 1);
    assert.equal(preprocessCalls, 0);
});

test('addExtensionStyle times out hung third-party stylesheet preprocessing without wedging retries', async (t) => {
    const clock = installFakeTimers(t);
    const appendedLinks = [];
    installFakeDocument(t, {
        onAppendHead(el) {
            appendedLinks.push(el);
        },
    });

    const firstPreprocessGate = Promise.withResolvers();
    let preprocessAttempt = 0;
    const loader = createExtensionAssetLoader({
        sanitizeSelector: (value) => value.replace(/\//g, '_'),
        getExtensionResourceUrl: (name, path) => `http://tauri.localhost/scripts/extensions/${name}/${path}`,
        isThirdPartyExtension: (name) => name.startsWith('third-party/'),
        resolveThirdPartyStylesheetUrl: async (url) => {
            preprocessAttempt += 1;
            if (preprocessAttempt === 1) {
                return firstPreprocessGate.promise;
            }
            return `blob:preprocessed:${url}`;
        },
        styleLoadTimeoutMs: 400,
    });

    // 1. Preprocessing hangs past styleLoadTimeoutMs -> rejects with preprocessing timeout and appends no link.
    const timedOutAttempt = loader.addExtensionStyle('third-party/my-theme', { css: 'theme.css' });
    await flushMicrotasks();
    assert.equal(preprocessAttempt, 1);
    assert.equal(appendedLinks.length, 0);

    clock.tick(399);
    await flushMicrotasks();
    assert.equal(clock.pendingCount(), 1);

    clock.tick(1);
    await assert.rejects(timedOutAttempt, /stylesheet preprocessing timed out after 400ms/);
    assert.equal(appendedLinks.length, 0);

    // Late resolution of the timed-out preprocessor must be ignored and must not append a stale link.
    firstPreprocessGate.resolve('blob:stale');
    await flushMicrotasks();
    assert.equal(appendedLinks.length, 0);

    // 2. Retry succeeds cleanly using the preprocessed URL and caches loaded state.
    const retryAttempt = loader.addExtensionStyle('third-party/my-theme', { css: 'theme.css' });
    await flushMicrotasks();
    assert.equal(preprocessAttempt, 2);
    assert.equal(appendedLinks.length, 1);
    assert.equal(
        appendedLinks[0].href,
        'blob:preprocessed:http://tauri.localhost/scripts/extensions/third-party/my-theme/theme.css',
    );
    appendedLinks[0].onload();
    await retryAttempt;
    assert.equal(appendedLinks[0].dataset.tauritavernLoaded, 'true');

    // 3. Subsequent call skips preprocessing and DOM insertion idempotently.
    await loader.addExtensionStyle('third-party/my-theme', { css: 'theme.css' });
    assert.equal(preprocessAttempt, 2);
    assert.equal(appendedLinks.length, 1);
});

test('addExtensionScript skips idempotently when loaded and allows reinstall after script error, module rejection, or top-level await timeout', async (t) => {
    const clock = installFakeTimers(t);
    const appendedScripts = [];
    const dom = installFakeDocument(t, {
        onAppendBody(el) {
            appendedScripts.push(el);
        },
    });
    t.after(() => scriptStubs.clear());

    let attempt = 0;
    const loader = createExtensionAssetLoader({
        sanitizeSelector: (value) => value,
        getExtensionResourceUrl: (name, path) => {
            attempt += 1;
            return `tt-ext-script:${name}/${path}?attempt=${attempt}`;
        },
        isThirdPartyExtension: () => false,
        resolveThirdPartyStylesheetUrl: async (url) => url,
        scriptLoadTimeoutMs: 600,
    });

    // 1. script.onerror failure marks dataset false so retry can replace it.
    scriptStubs.set('tt-ext-script:ext-one/index.js?attempt=1', async () => {});
    const onErrorAttempt = loader.addExtensionScript('ext-one', { js: ['index.js'] });
    await flushMicrotasks();
    assert.equal(appendedScripts.length, 1);
    appendedScripts[0].onerror({ type: 'script-error' });
    await assert.rejects(onErrorAttempt, /script load failed \(script-error\)/);
    assert.equal(appendedScripts[0].dataset.tauritavernLoaded, 'false');
    assert.equal(clock.pendingCount(), 0);

    // 2. Dynamic import() rejection (e.g. module throws during top-level execution) marks dataset false.
    scriptStubs.set('tt-ext-script:ext-one/index.js?attempt=2', async () => {
        throw new Error('top-level module crash');
    });
    const moduleCrashAttempt = loader.addExtensionScript('ext-one', { js: 'index.js' });
    await flushMicrotasks();
    assert.equal(dom.removedElements.includes(appendedScripts[0]), true);
    assert.equal(appendedScripts.length, 2);
    appendedScripts[1].onload();
    await assert.rejects(moduleCrashAttempt, /top-level module crash/);
    assert.equal(appendedScripts[1].dataset.tauritavernLoaded, 'false');
    assert.equal(clock.pendingCount(), 0);

    // 3. Hung top-level await in module times out even after script.onload fired, marking dataset false.
    const hungModuleGate = Promise.withResolvers();
    scriptStubs.set('tt-ext-script:ext-one/index.js?attempt=3', () => hungModuleGate.promise);
    const timeoutAttempt = loader.addExtensionScript('ext-one', { js: 'index.js' });
    await flushMicrotasks();
    assert.equal(dom.removedElements.includes(appendedScripts[1]), true);
    assert.equal(appendedScripts.length, 3);
    appendedScripts[2].onload();
    await flushMicrotasks();

    clock.tick(600);
    await assert.rejects(timeoutAttempt, /script load timed out after 600ms/);
    assert.equal(appendedScripts[2].dataset.tauritavernLoaded, 'false');
    hungModuleGate.resolve();

    // 4. Retry succeeds once both script.onload and import(scriptUrl) resolve, then subsequent call skips idempotently.
    const readyGate = Promise.withResolvers();
    scriptStubs.set('tt-ext-script:ext-one/index.js?attempt=4', () => readyGate.promise);
    const successAttempt = loader.addExtensionScript('ext-one', { js: 'index.js' });
    await flushMicrotasks();
    assert.equal(dom.removedElements.includes(appendedScripts[2]), true);
    assert.equal(appendedScripts.length, 4);
    appendedScripts[3].onload();
    await flushMicrotasks();
    // Still waiting for top-level await in module to settle before marking loaded.
    assert.notEqual(appendedScripts[3].dataset.tauritavernLoaded, 'true');

    readyGate.resolve();
    await successAttempt;
    assert.equal(appendedScripts[3].dataset.tauritavernLoaded, 'true');
    assert.equal(clock.pendingCount(), 0);

    const attemptsBeforeIdempotent = attempt;
    await loader.addExtensionScript('ext-one', { js: 'index.js' });
    assert.equal(attempt, attemptsBeforeIdempotent);
    assert.equal(appendedScripts.length, 4);
    assert.equal(dom.bodyChildren.length, 1);
});
