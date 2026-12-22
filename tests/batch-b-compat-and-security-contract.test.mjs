import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import test from 'node:test';

import { installHostIdentity } from './helpers/host-identity.mjs';
import { createByteCommitHandlers } from './helpers/ipc-commit-stub.mjs';
import { buildTavernHelperSrcdoc } from '../src/tauri/main/services/tavern-helper/sandbox-prelude.js';
import {
    createTavernHelperHostRuntimeController,
    resolveScopedScriptRuntimeGateState,
    SCOPED_SCRIPT_RUNTIME_GATE_STATE,
} from '../src/tauri/main/services/tavern-helper/host-runtime-gate.js';
import { installCompatHttp } from '../src/tauri/main/routes/install-compat-http.js';
import { stripJsonl } from '../src/tauri/main/kernel/chat-utils.js';
import {
    captureSettingsSaveState,
    reconcileExternalSettingsWrite,
    saveSettingsSnapshot,
} from '../src/scripts/tauri/setting/settings-persistence.js';
import {
    getTrackedWorldInfoRevision,
    recordWorldInfoRevision,
    registerWorldInfoExternalWriteReconciler,
} from '../src/scripts/tauri/world-info/revision.js';
import {
    acceptActiveChatRevision,
    attachPayloadRevision,
    clearActiveChatRevision,
    getActiveChatRevision,
} from '../src/scripts/tauri/chat/commit.js';
import { readRequestBody, toUrl } from '../src/tauri/main/http-utils.js';
import { createInterceptors } from '../src/tauri/main/interceptors.js';

test.beforeEach(t => t.after(installHostIdentity()));

test('buildTavernHelperSrcdoc Node fallback avoids comments, quoted >, early scripts, foreign base, and null origin', (t) => {
    const prevWin = globalThis.window;
    t.after(() => {
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
    });

    // Invalid/opaque origins must NEVER emit <base href="null/">.
    for (const badOrigin of ['null', 'about:blank', 'javascript:alert(1)', 'file://']) {
        globalThis.window = /** @type {any} */ ({ location: { origin: badOrigin } });
        const out = buildTavernHelperSrcdoc({ html: '<div>hi</div>', sessionNonce: 'n1', trustTier: 'trusted' });
        assert.equal(out.includes('<base '), false, `must not emit <base> for ${badOrigin}`);
    }

    // Valid schemes (https:, tauri:, app:) emit <base>.
    for (const goodOrigin of ['https://tauri.localhost', 'tauri://localhost', 'app://localhost']) {
        globalThis.window = /** @type {any} */ ({ location: { origin: goodOrigin } });
        const out = buildTavernHelperSrcdoc({ html: '<div>hi</div>', sessionNonce: 'n2', trustTier: 'trusted' });
        assert.ok(out.includes(`<base href="${goodOrigin}/">`), `expected <base> for ${goodOrigin}`);
    }

    // Fallback to location.href when location.origin is missing or 'null'.
    globalThis.window = /** @type {any} */ ({ location: { origin: 'null', href: 'tauri://localhost/chat/index.html' } });
    const fromHref = buildTavernHelperSrcdoc({ html: '<div>hi</div>', sessionNonce: 'n2b', trustTier: 'trusted' });
    assert.ok(fromHref.includes('<base href="tauri://localhost/">'));

    // Comment <head>, quoted > in <head data-x=">">, early <script>, foreign <base>, and doctype without <head>.
    globalThis.window = /** @type {any} */ ({ location: { origin: 'https://tauri.localhost' } });
    const tricky = '<!-- <head> --><!DOCTYPE html><base href="https://evil.test/"><script>early()</script><head data-x=">"><title>X</title></head><body>ok</body>';
    const built = buildTavernHelperSrcdoc({ html: tricky, sessionNonce: 'n3', trustTier: 'trusted' });
    assert.ok(built.startsWith('<!DOCTYPE html>\n'), 'must start with <!DOCTYPE html> to avoid Quirks Mode');
    assert.equal(built.includes('https://evil.test/'), false, 'trusted mode must strip foreign <base>');
    assert.ok(built.indexOf('id="tt-th-prelude"') < built.indexOf('early()'), 'prelude must precede early card script');
    assert.equal(built.includes('<!-- <head>\n'), false, 'injection must not land inside comment');

    const doctypeNoHead = '<!DOCTYPE html><div>no head</div>';
    const builtNoHead = buildTavernHelperSrcdoc({ html: doctypeNoHead, sessionNonce: 'n4', trustTier: 'isolated' });
    assert.ok(builtNoHead.startsWith('<!DOCTYPE html>\n'));
    assert.ok(builtNoHead.includes('id="tt-th-prelude"'));
});

test('host-runtime-gate resolves immediately to NATIVE when extensions are disabled or first-boot settings are absent', async () => {
    const baseExt = {
        extensionNames: [],
        extension_settings: {},
        isOfflineExtensionsDiscoveryReady: () => false,
        isScopedScriptRuntimeDelegatedToThirdParty: () => false,
    };

    const viaSnapshot = await resolveScopedScriptRuntimeGateState({
        loadExtensions: async () => baseExt,
        loadSettingsSnapshot: async () => ({ enable_extensions: false }),
    });
    assert.equal(viaSnapshot, SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);

    const viaFirstBootNotFound = await resolveScopedScriptRuntimeGateState({
        loadExtensions: async () => baseExt,
        loadSettingsSnapshot: async () => ({ enable_extensions: true, result: 'file not find' }),
    });
    assert.equal(viaFirstBootNotFound, SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);

    const viaEmptySettings = await resolveScopedScriptRuntimeGateState({
        loadExtensions: async () => baseExt,
        loadSettingsSnapshot: async () => ({ enable_extensions: true, settings: '' }),
    });
    assert.equal(viaEmptySettings, SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);

    const stillUnknown = await resolveScopedScriptRuntimeGateState({
        loadExtensions: async () => baseExt,
        loadSettingsSnapshot: async () => ({ enable_extensions: true, settings: '{}' }),
    });
    assert.equal(stillUnknown, SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN);

    let mounted = 0;
    const ctrl = createTavernHelperHostRuntimeController({
        eventSource: { on() {}, removeListener() {} },
        eventTypes: {},
        mountNativeRuntime: () => { mounted += 1; return { dispose() {} }; },
        resolveGateState: () => resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => baseExt,
            loadSettingsSnapshot: async () => ({ enable_extensions: false }),
        }),
        registerReconciler: () => () => {},
    });
    ctrl.install();
    await ctrl.reconcile();
    assert.equal(ctrl.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
    assert.equal(ctrl.isMounted(), true);
    assert.equal(mounted, 1);
    ctrl.dispose();
});

test('compat routes reconcile settings, worldinfo, and chat state machines to avoid 409', async (t) => {
    const prevWin = globalThis.window;
    const prevDoc = globalThis.document;
    t.after(() => {
        clearActiveChatRevision();
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
        if (prevDoc === undefined) delete globalThis.document;
        else globalThis.document = prevDoc;
    });

    const rev1 = {
        hash_algorithm: 'sha256',
        settings_hash: 'h1',
        section_hashes: { appearance: 'a1', presets: 'p1', layout: 'l1', persona_state: 'ps1', core: 'c1' },
    };
    const rev2 = {
        hash_algorithm: 'sha256',
        settings_hash: 'h2',
        section_hashes: { appearance: 'a1', presets: 'p1', layout: 'l1', persona_state: 'ps1', core: 'c2' },
    };
    const rev3 = {
        hash_algorithm: 'sha256',
        settings_hash: 'h3',
        section_hashes: { appearance: 'a3', presets: 'p3', layout: 'l3', persona_state: 'ps3', core: 'c3' },
    };
    let seenExpectedSectionHashes = null;
    let sectionCommitCalls = 0;

    const settingsCommit = createByteCommitHandlers('settings', () => ({
        result: 'ok',
        tauritavern_settings_revision: rev2,
    }));
    const worldCommit = createByteCommitHandlers('world_info', () => ({ ok: true, revision: 9 }));
    const chatCommit = createByteCommitHandlers('chat', () => ({ revision: 12 }));

    const invoke = async (command, args, options) => {
        if (command === 'commit_settings_sections') {
            sectionCommitCalls += 1;
            seenExpectedSectionHashes = args.request.expectedSectionHashes;
            return { result: 'ok', tauritavern_settings_revision: rev3 };
        }
        if (command === 'restore_settings_snapshot') return null;
        if (command === 'get_sillytavern_settings') {
            return new TextEncoder().encode(JSON.stringify({
                settings: '{"extension_settings":{"variables":{"global":{"k":"restored"}}}}',
                tauritavern_settings_revision: rev3,
            }));
        }
        if (command === 'delete_world_info') return null;
        if (command === 'import_world_info') return { name: 'ImportedBook', revision: 4 };
        if (command === 'delete_chat' || command === 'delete_group_chat') return null;
        if (command === 'rename_chat') return 'renamed-chat';
        if (command === 'rename_group_chat') return 'renamed-group';
        const domain = args?.request?.domain ?? options?.headers?.['commit-domain'];
        if (domain === 'settings') return settingsCommit[command](args, options);
        if (domain === 'world_info') return worldCommit[command](args, options);
        if (domain === 'chat') return chatCommit[command](args, options);
        throw new Error(`Unexpected IPC: ${command}`);
    };

    const targetWin = {
        location: new URL('http://tauri.localhost/'),
        fetch: async () => new Response('native'),
        __TAURI_INTERNALS__: { invoke },
        __TAURITAVERN__: { invoke: { safeInvoke: invoke, invalidateAll() {} } },
    };
    globalThis.window = /** @type {any} */ (targetWin);
    globalThis.document = /** @type {any} */ ({ visibilityState: 'visible' });
    installCompatHttp({
        safeInvoke: invoke,
        invokeTransport: invoke,
        stripJsonl,
        invalidateInvokeAll() {},
        resolveCharacterId: async () => 'Alice',
    }, targetWin);

    // 1. Settings save + restore-snapshot advance revision, section hashes, and baselines
    // so reverting back to pre-external value is NEVER silently 0-IPC dropped.
    const settingsObj = { main_api: 'openai', extension_settings: { x: 1 } };
    captureSettingsSaveState(settingsObj, rev1);
    const saveRes = await targetWin.fetch('/api/settings/save', {
        method: 'POST',
        body: JSON.stringify({ main_api: 'openai', extension_settings: { x: 2 } }),
    });
    assert.equal(saveRes.status, 200);
    // Reverting to x: 1 (the pre-external value) MUST still commit via IPC because baseline is now x: 2.
    sectionCommitCalls = 0;
    await saveSettingsSnapshot({ main_api: 'openai', extension_settings: { x: 1 } }, {});
    assert.equal(sectionCommitCalls, 1, 'reverting to pre-external value must not be silently dropped');
    assert.equal(seenExpectedSectionHashes.core, 'c2');

    // When reconcileExternalSettingsWrite receives no persistedSettings, baseline is invalidated (no 0-IPC drop).
    reconcileExternalSettingsWrite(rev2, null, null);
    sectionCommitCalls = 0;
    await saveSettingsSnapshot({ main_api: 'openai', extension_settings: { x: 1 } }, {});
    assert.equal(sectionCommitCalls, 1, 'missing persistedSettings must invalidate sectionBaselineSerialized');

    const restoreRes = await targetWin.fetch('/api/settings/restore-snapshot', {
        method: 'POST',
        body: JSON.stringify({ name: 'snap-1.json' }),
    });
    assert.equal(restoreRes.status, 200);
    settingsObj.extension_settings.x = 4;
    await saveSettingsSnapshot(settingsObj, {});
    assert.equal(seenExpectedSectionHashes.core, 'c3');

    // 2. WorldInfo edit / delete / import invoke registered persistence reconciler & update tracked revision.
    const reconciledCalls = [];
    registerWorldInfoExternalWriteReconciler((bookName, rev) => {
        reconciledCalls.push([bookName, rev]);
        if (typeof rev === 'number' && Number.isSafeInteger(rev) && rev >= 0) recordWorldInfoRevision(bookName, rev);
        else recordWorldInfoRevision(bookName, undefined);
    });
    t.after(() => registerWorldInfoExternalWriteReconciler(null));
    recordWorldInfoRevision('LoreA', 5);
    const editWiRes = await targetWin.fetch('/api/worldinfo/edit', {
        method: 'POST',
        body: JSON.stringify({ name: 'LoreA', data: { entries: {} } }),
    });
    assert.equal(editWiRes.status, 200);
    assert.deepEqual(reconciledCalls.at(-1), ['LoreA', 9]);
    assert.equal(getTrackedWorldInfoRevision('LoreA'), 9);

    registerWorldInfoExternalWriteReconciler(null);
    const delWiRes = await targetWin.fetch('/api/worldinfo/delete', {
        method: 'POST',
        body: JSON.stringify({ name: 'LoreA' }),
    });
    assert.equal(delWiRes.status, 200);
    assert.equal(getTrackedWorldInfoRevision('LoreA'), undefined);

    const impForm = new FormData();
    impForm.append('avatar', new File(['{}'], 'ImportedBook.json', { type: 'application/json' }));
    impForm.append('convertedData', '{"entries":{}}');
    const impRes = await targetWin.fetch('/api/worldinfo/import', { method: 'POST', body: impForm });
    assert.equal(impRes.status, 200);
    assert.equal(getTrackedWorldInfoRevision('ImportedBook'), 4);

    // 3. Chat save / rename / delete reconcile activeChatSession revision.
    const charTarget = { kind: 'character', characterId: 'Alice', fileName: 'chat-1' };
    const payload = [{ chat_metadata: {} }];
    attachPayloadRevision(payload, charTarget, 3);
    acceptActiveChatRevision(charTarget, payload);
    assert.equal(getActiveChatRevision(charTarget), 3);

    const chatSaveRes = await targetWin.fetch('/api/chats/save', {
        method: 'POST',
        body: JSON.stringify({ avatar_url: 'Alice.png', file_name: 'chat-1.jsonl', chat: payload }),
    });
    assert.equal(chatSaveRes.status, 200);
    assert.equal(getActiveChatRevision(charTarget), 12);

    const chatRenameRes = await targetWin.fetch('/api/chats/rename', {
        method: 'POST',
        body: JSON.stringify({ avatar_url: 'Alice.png', original_file: 'chat-1.jsonl', renamed_file: 'renamed-chat.jsonl' }),
    });
    assert.equal(chatRenameRes.status, 200);
    assert.equal(getActiveChatRevision(charTarget), undefined);
    const renamedTarget = { kind: 'character', characterId: 'Alice', fileName: 'renamed-chat' };
    assert.equal(getActiveChatRevision(renamedTarget), 12);

    const chatDelRes = await targetWin.fetch('/api/chats/delete', {
        method: 'POST',
        body: JSON.stringify({ avatar_url: 'Alice.png', chatfile: 'renamed-chat.jsonl' }),
    });
    assert.equal(chatDelRes.status, 200);
    assert.equal(getActiveChatRevision(renamedTarget), undefined);
});

test('interceptors and http-utils handle null init, URL cloning, $.ajax serialization, File body, and cross-realm FormData', async () => {
    const routed = [];
    const interceptors = createInterceptors({
        originalFetch: async () => new Response('native'),
        canHandleRequest: (url) => url.pathname.startsWith('/api/'),
        toUrl,
        routeRequest: async (url, _input, init) => {
            routed.push({
                href: url.href,
                method: init.method,
                contentType: init.headers ? new Headers(init.headers).get('Content-Type') : null,
                body: init.body,
            });
            return new Response(JSON.stringify({ ok: true }), { headers: { 'Content-Type': 'application/json' } });
        },
    });

    const fakeDeferred = () => {
        let okFn;
        let failFn;
        let res;
        let rej;
        const p = new Promise((r, j) => { res = r; rej = j; });
        const deferred = {
            done(fn) { okFn = fn; return deferred; },
            fail(fn) { failFn = fn; return deferred; },
            resolveWith(ctx, args) { okFn?.apply(ctx, args); res(args[0]); },
            rejectWith(ctx, args) { failFn?.apply(ctx, args); rej(args[2]); },
            promise: () => p,
        };
        return deferred;
    };

    const mockWin = {
        location: new URL('http://tauri.localhost/'),
        fetch: async () => new Response('native'),
        jQuery: {
            Deferred: fakeDeferred,
            param: (obj) => new URLSearchParams(obj).toString(),
            ajax: () => 'native-ajax',
        },
    };
    interceptors.patchFetch(/** @type {any} */ (mockWin));
    interceptors.patchJQueryAjax(/** @type {any} */ (mockWin));

    // 1. fetch(url, null) does not throw.
    const resNullInit = await mockWin.fetch('/api/ping', /** @type {any} */ (null));
    assert.deepEqual(await resNullInit.json(), { ok: true });

    // 2. toUrl clones caller URL; $.ajax GET query params never mutate caller's URL object.
    const callerUrl = new URL('http://tauri.localhost/api/items');
    await mockWin.jQuery.ajax(callerUrl, { method: 'GET', data: { q: 'hello' } });
    assert.equal(callerUrl.search, '');
    assert.equal(routed.at(-1).href, 'http://tauri.localhost/api/items?q=hello');

    // 3. $.ajax POST serializes plain object via $.param and adds default form Content-Type.
    await mockWin.jQuery.ajax('/api/form', { method: 'POST', data: { a: '1', b: 'two' } });
    assert.equal(routed.at(-1).body, 'a=1&b=two');
    assert.equal(routed.at(-1).contentType, 'application/x-www-form-urlencoded; charset=UTF-8');

    // 4. $.ajax POST with FormData / contentType: false does not force urlencoded Content-Type or serialize FormData.
    const fd = new FormData();
    fd.append('k', 'v');
    await mockWin.jQuery.ajax('/api/upload', { method: 'POST', data: fd, contentType: false, processData: false });
    assert.equal(routed.at(-1).body, fd);
    assert.equal(routed.at(-1).contentType, null);

    // 5. isBlobLike handles File directly.
    const directFile = new File(['{"x":42}'], 'x.json', { type: 'application/json' });
    assert.deepEqual(await readRequestBody(null, { body: directFile }), { x: 42 });

    // 6. Cross-realm FormData fake (fails FormData.prototype.entries.call, uses value.entries()) rehomes foreign File to current-realm File/Blob.
    const foreignFile = {
        [Symbol.toStringTag]: 'File',
        name: 'card.json',
        type: 'application/json',
        lastModified: 12345,
        arrayBuffer: async () => new TextEncoder().encode('{"card":1}').buffer,
    };
    const foreignFormData = {
        [Symbol.toStringTag]: 'FormData',
        entries() {
            return [['avatar', foreignFile], ['mode', 'import']][Symbol.iterator]();
        },
    };
    const decodedForm = await readRequestBody(null, { body: foreignFormData });
    assert.ok(decodedForm instanceof FormData);
    assert.equal(decodedForm.get('mode'), 'import');
    const rehomed = decodedForm.get('avatar');
    assert.ok(rehomed instanceof Blob, 'rehomed entry must satisfy host instanceof Blob');
    assert.ok(rehomed instanceof File, 'rehomed entry must satisfy host instanceof File');
    assert.equal(rehomed.name, 'card.json');
    assert.equal(await rehomed.text(), '{"card":1}');
});

test('reconcileExternalWorldInfoWrite clears pending debounced queue so stale edits cannot overwrite or resurrect books', async (t) => {
    const prevWin = globalThis.window;
    const prevDoc = globalThis.document;
    const prevToastr = globalThis.toastr;
    t.after(() => {
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
        if (prevDoc === undefined) delete globalThis.document;
        else globalThis.document = prevDoc;
        if (prevToastr === undefined) delete globalThis.toastr;
        else globalThis.toastr = prevToastr;
    });

    const commits = [];
    const invoke = async (command, args, options) => {
        commits.push({ command, args, options });
        return { ok: true, revision: 99 };
    };
    globalThis.window = /** @type {any} */ ({
        location: new URL('http://tauri.localhost/'),
        __TAURI_INTERNALS__: { invoke },
        __TAURITAVERN__: { invoke: { safeInvoke: invoke, invalidateAll() {} } },
    });
    globalThis.document = /** @type {any} */ ({ visibilityState: 'visible' });
    globalThis.toastr = /** @type {any} */ ({ error() {}, warning() {} });

    const hook = registerHooks({
        resolve(specifier, context, nextResolve) {
            if (context.parentURL?.endsWith('/src/scripts/world-info-persistence.js')) {
                if (specifier === './events.js') return { url: 'tt-batch-b-wi:events.js', shortCircuit: true };
                if (specifier === './constants.js') return { url: 'tt-batch-b-wi:constants.js', shortCircuit: true };
                if (specifier === './utils.js') return { url: 'tt-batch-b-wi:utils.js', shortCircuit: true };
                if (specifier === '../tauri/main/services/lifecycle/lifecycle-flush-service.js') {
                    return { url: 'tt-batch-b-wi:lifecycle.js', shortCircuit: true };
                }
            }
            return nextResolve(specifier, context);
        },
        load(url, context, nextLoad) {
            if (url === 'tt-batch-b-wi:events.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        export const event_types = {
                            WORLDINFO_UPDATED: 'worldinfo_updated',
                            CHAT_CHANGED: 'chat_changed',
                            CHAT_LOADED: 'chat_loaded',
                            GENERATION_STARTED: 'generation_started',
                            GENERATE_BEFORE_COMBINE_PROMPTS: 'generate_before_combine_prompts',
                        };
                        export const eventSource = { makeFirst() {}, async emit() {} };
                    `,
                };
            }
            if (url === 'tt-batch-b-wi:constants.js') {
                return { format: 'module', shortCircuit: true, source: 'export const debounce_timeout = { relaxed: 5000 };' };
            }
            if (url === 'tt-batch-b-wi:utils.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        export function debounce(fn, wait) {
                            let timer = null;
                            const wrapped = (...args) => {
                                if (timer !== null) clearTimeout(timer);
                                timer = setTimeout(() => { timer = null; fn(...args); }, wait);
                                timer.unref?.();
                            };
                            wrapped.cancel = () => { if (timer !== null) { clearTimeout(timer); timer = null; } };
                            return wrapped;
                        }
                        export function cancelDebounce(fn) { fn?.cancel?.(); }
                    `,
                };
            }
            if (url === 'tt-batch-b-wi:lifecycle.js') {
                return { format: 'module', shortCircuit: true, source: 'export function registerLifecycleFlushHandler() {}' };
            }
            return nextLoad(url, context);
        },
    });
    t.after(() => hook.deregister());

    const {
        discardWorldInfoDocument,
        flushWorldInfoSaves,
        reconcileExternalWorldInfoWrite,
        saveWorldInfo,
    } = await import('../src/scripts/world-info-persistence.js');

    t.after(() => discardWorldInfoDocument('PendingBook'));

    // Queue a debounced (non-immediate) edit, then simulate an external write/delete reconciliation.
    await saveWorldInfo('PendingBook', { entries: { 0: { uid: 0, content: 'stale' } } }, false);
    reconcileExternalWorldInfoWrite('PendingBook', 10);

    // Flushing pending saves must NOT commit the discarded stale edit.
    await flushWorldInfoSaves('test_flush', ['PendingBook']);
    assert.equal(commits.length, 0);
    assert.equal(getTrackedWorldInfoRevision('PendingBook'), 10);
});
