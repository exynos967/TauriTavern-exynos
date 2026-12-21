import { installHostIdentity } from './helpers/host-identity.mjs';
import assert from 'node:assert/strict';
import test from 'node:test';
import { createInvokeBroker } from '../src/tauri/main/brokers/invoke-broker.js';
import { createHostInvokePolicies, getInvalidatedCacheCommands } from '../src/tauri/main/kernel/invokes/invoke-policies.js';
import { createInvokeService } from '../src/tauri/main/services/invokes/invoke-service.js';
import { jsonResponse, textResponse } from '../src/tauri/main/http-utils.js';
import { createRouteRegistry } from '../src/tauri/main/router.js';
import { registerExtensionRoutes } from '../src/tauri/main/routes/extensions-routes.js';
import { registerResourceRoutes } from '../src/tauri/main/routes/resource-routes.js';
import { registerSettingsRoutes } from '../src/tauri/main/routes/settings-routes.js';
import { registerWorldInfoRoutes } from '../src/tauri/main/routes/worldinfo-routes.js';
import { invoke as bridgeInvoke } from '../src/tauri-bridge.js';
import {
    advanceSettingsRevisionAfterNativeGlobalWrite,
    captureSettingsSaveState,
} from '../src/scripts/tauri/setting/settings-persistence.js';

const encoder = new TextEncoder();

test.beforeEach(t => t.after(installHostIdentity()));

test('secret_handle caches read_state only and bypasses all other actions', async () => {
    let calls = 0;
    const broker = createInvokeBroker({ policies: createHostInvokePolicies(), transport: async () => ++calls });
    assert.equal(await broker.invoke('secret_handle', { request: { action: 'read_state' } }), 1);
    assert.equal(await broker.invoke('secret_handle', { request: { action: 'read_state' } }), 1);
    for (const action of ['write', 'delete', 'rotate', 'rename', 'find', 'view', 'read_settings']) {
        await broker.invoke('secret_handle', { request: { action } });
    }
    assert.equal(calls, 8);
});

test('InvokeBroker.invalidate without args invalidates keyed policies and protects newer inFlight requests', async () => {
    const read1 = Promise.withResolvers();
    const read2 = Promise.withResolvers();
    let readCount = 0;
    const broker = createInvokeBroker({
        policies: createHostInvokePolicies(),
        transport: async (command) => {
            if (command === 'secret_handle') {
                readCount += 1;
                return readCount === 1 ? read1.promise : read2.promise;
            }
            return null;
        },
    });

    const p1 = broker.invoke('secret_handle', { request: { action: 'read_state' } });
    // Calling invalidate('secret_handle') without args must invalidate 'read_state' too.
    broker.invalidate('secret_handle');

    const p2 = broker.invoke('secret_handle', { request: { action: 'read_state' } });
    // Completing stale p1 must NOT delete p2 from inFlight or write stale value to cache.
    read1.resolve({ version: 1 });
    assert.deepEqual(await p1, { version: 1 });

    // A concurrent read while p2 is still in flight must dedupe onto p2, not trigger readCount === 3.
    const p2Dedupe = broker.invoke('secret_handle', { request: { action: 'read_state' } });
    read2.resolve({ version: 2 });
    assert.deepEqual(await p2, { version: 2 });
    assert.deepEqual(await p2Dedupe, { version: 2 });
    assert.equal(readCount, 2);
});

test('settings cache is invalidated after transport write commands', async () => {
    const calls = [];
    let settingsReads = 0;
    const service = createInvokeService({
        policies: createHostInvokePolicies(),
        invoke: async command => {
            calls.push(command);
            if (command === 'get_sillytavern_settings') return { revision: ++settingsReads };
            return { ok: true };
        },
    });
    assert.equal((await service.safeInvoke('get_sillytavern_settings')).revision, 1);
    for (const [index, writer] of ['finish_settings_commit', 'finish_world_info_commit'].entries()) {
        await service.invokeTransport(writer, {});
        assert.equal((await service.safeInvoke('get_sillytavern_settings')).revision, index + 2);
    }
    assert.equal(calls.filter(command => command === 'get_sillytavern_settings').length, 3);
});

test('write routes immediately invalidate settings, secrets, extensions, and worldinfo caches', async () => {
    let settingsRev = 0;
    let secretRev = 0;
    let extRev = 0;
    let creditsRev = 0;
    const service = createInvokeService({
        policies: createHostInvokePolicies(),
        invoke: async (command, args) => {
            switch (command) {
                case 'get_sillytavern_settings':
                    return encoder.encode(JSON.stringify({ revision: ++settingsRev }));
                case 'begin_settings_commit':
                case 'begin_world_info_commit':
                    return { sessionId: 'sess-1', maxFrameBytes: 4096 };
                case 'append_settings_commit_chunk':
                case 'append_world_info_commit_chunk':
                    return args?.byteLength ?? 0;
                case 'finish_settings_commit':
                    return { result: 'ok', tauritavern_settings_revision: { hash_algorithm: 'sha256', settings_hash: `h${settingsRev + 1}` } };
                case 'finish_world_info_commit':
                    return { ok: true };
                case 'secret_handle':
                    if (args?.request?.action === 'read_state') return { version: ++secretRev };
                    return 'secret-1';
                case 'get_openrouter_credits':
                    return { remaining: ++creditsRev };
                case 'get_extensions':
                    return [{ name: `ext-${++extRev}`, extension_type: 'system' }];
                default:
                    return { ok: true };
            }
        },
    });

    const router = createRouteRegistry();
    const responses = { jsonResponse, textResponse };
    registerSettingsRoutes(router, service, responses);
    registerExtensionRoutes(router, service, responses);
    registerWorldInfoRoutes(router, service, responses);
    registerResourceRoutes(router, service, responses);

    // 1. Settings: cached read, then /api/settings/save, /api/worldinfo/edit, /api/themes/save bust cache immediately.
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/settings/get' })).json()).revision, 1);
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/settings/get' })).json()).revision, 1);
    await router.handle({ method: 'POST', path: '/api/settings/save', body: '{}' });
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/settings/get' })).json()).revision, 2);
    await router.handle({ method: 'POST', path: '/api/worldinfo/edit', body: '{"name":"Book","data":{}}' });
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/settings/get' })).json()).revision, 3);
    await router.handle({ method: 'POST', path: '/api/themes/save', body: { name: 'Dark' } });
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/settings/get' })).json()).revision, 4);
    await router.handle({ method: 'POST', path: '/api/worldinfo/delete', body: { name: 'Book' } });
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/settings/get' })).json()).revision, 5);
    await router.handle({ method: 'POST', path: '/api/avatars/delete', body: { avatar: 'alice.png' } });
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/settings/get' })).json()).revision, 6);

    // 2. Secrets: cached read_state + credits, then write/delete/rotate/rename all bust secret cache.
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/secrets/read' })).json()).version, 1);
    assert.equal((await (await router.handle({ method: 'POST', path: '/api/secrets/read' })).json()).version, 1);
    assert.equal((await service.safeInvoke('get_openrouter_credits')).remaining, 1);

    let expectedSecretRev = 1;
    for (const req of [
        { path: '/api/secrets/write', body: { key: 'api_key_openrouter', value: 'sk-1' } },
        { path: '/api/secrets/delete', body: { key: 'api_key_openrouter', id: 's1' } },
        { path: '/api/secrets/rotate', body: { key: 'api_key_openrouter', id: 's1' } },
        { path: '/api/secrets/rename', body: { key: 'api_key_openrouter', id: 's1', label: 'Primary' } },
    ]) {
        await router.handle({ method: 'POST', ...req });
        expectedSecretRev += 1;
        assert.equal((await (await router.handle({ method: 'POST', path: '/api/secrets/read' })).json()).version, expectedSecretRev);
    }
    assert.equal((await service.safeInvoke('get_openrouter_credits')).remaining, 2);

    // 3. Extensions: cached discover, data-migration import busts get_extensions cache, and retired third-party routes are absent.
    assert.equal((await (await router.handle({ method: 'GET', path: '/api/extensions/discover' })).json())[0].name, 'ext-1');
    assert.equal((await (await router.handle({ method: 'GET', path: '/api/extensions/discover' })).json())[0].name, 'ext-1');
    await router.handle({ method: 'POST', path: '/api/extensions/data-migration/import', body: {} });
    assert.equal((await (await router.handle({ method: 'GET', path: '/api/extensions/discover' })).json())[0].name, 'ext-2');
    for (const retiredPath of [
        '/api/extensions/install',
        '/api/extensions/update',
        '/api/extensions/delete',
        '/api/extensions/version',
        '/api/extensions/move',
        '/api/extensions/branches',
        '/api/extensions/switch',
    ]) {
        assert.equal(router.canHandle('POST', retiredPath), false, `${retiredPath} must be retired`);
    }
});

test('tauritavern settings and direct tauri-bridge writes invalidate host InvokeBroker caches', async () => {
    let ttSettingsRev = 0;
    let stSettingsRev = 0;
    let secretRev = 0;
    let creditsRev = 0;

    const rawInvoke = async (command, args) => {
        switch (command) {
            case 'get_tauritavern_settings':
                return { rev: ++ttSettingsRev };
            case 'get_sillytavern_settings':
                return { rev: ++stSettingsRev };
            case 'secret_handle':
                if (args?.request?.action === 'read_state') return { rev: ++secretRev };
                return 'ok';
            case 'get_openrouter_credits':
                return { rev: ++creditsRev };
            default:
                return { ok: true };
        }
    };

    const service = createInvokeService({
        policies: createHostInvokePolicies(),
        invoke: rawInvoke,
    });

    // 1. update_tauritavern_settings / set_keys_exposure / set_request_proxy / import_data_archive_from_picker via safeInvoke.
    assert.equal((await service.safeInvoke('get_tauritavern_settings')).rev, 1);
    assert.equal((await service.safeInvoke('get_tauritavern_settings')).rev, 1);
    await service.safeInvoke('update_tauritavern_settings', { dto: { close_to_tray_on_close: true } });
    assert.equal((await service.safeInvoke('get_tauritavern_settings')).rev, 2);

    assert.equal((await service.safeInvoke('secret_handle', { request: { action: 'read_state' } })).rev, 1);
    await service.invokeTransport(/** @type {any} */ ('set_keys_exposure'), { allowed: true, locale: 'en' });
    assert.equal((await service.safeInvoke('get_tauritavern_settings')).rev, 3);
    assert.equal((await service.safeInvoke('secret_handle', { request: { action: 'read_state' } })).rev, 2);

    assert.equal((await service.safeInvoke('get_openrouter_credits')).rev, 1);
    await service.invokeTransport(/** @type {any} */ ('set_request_proxy'), { settings: { enabled: false }, locale: 'en' });
    assert.equal((await service.safeInvoke('get_tauritavern_settings')).rev, 4);
    assert.equal((await service.safeInvoke('get_openrouter_credits')).rev, 2);

    // Read-only sync_handle action must NOT spuriously bust cache, while tt_pull MUST bust caches.
    assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 1);
    await service.safeInvoke('sync_handle', { request: { action: 'lan_get_status' } });
    assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 1);
    await service.safeInvoke('sync_handle', { request: { action: 'tt_pull' } });
    assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 2);
    assert.equal((await service.safeInvoke('get_tauritavern_settings')).rev, 5);

    // 2. Direct raw tauri-bridge invoke (e.g. settings-persistence / world-info-persistence) invalidates window.__TAURITAVERN__.invoke.
    const prevWindow = globalThis.window;
    globalThis.window = /** @type {any} */ ({
        __TAURI_INTERNALS__: { invoke: rawInvoke },
        __TAURITAVERN__: {
            invoke: {
                safeInvoke: service.safeInvoke,
                invalidate: service.invalidateInvoke,
                invalidateAll: service.invalidateInvokeAll,
            },
        },
    });
    try {
        assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 2);
        await bridgeInvoke('finish_settings_commit', { sessionId: 's', expectedSize: 2 });
        assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 3);

        // Native Rust global-variable settings revision transition also invalidates settings cache.
        const revA = { hash_algorithm: 'sha256', settings_hash: 'hash-a' };
        const revB = { hash_algorithm: 'sha256', settings_hash: 'hash-b' };
        captureSettingsSaveState({ extension_settings: { variables: { global: {} } } }, revA);
        advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revA, current: revB }, { score: 1 });
        assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 4);
    } finally {
        if (prevWindow === undefined) delete globalThis.window;
        else globalThis.window = prevWindow;
    }
});

test('C2 incremental settings, global-variable, and chat mutation commands invalidate host caches', async () => {
    // 1. commit_settings_sections matches finish_settings_commit invalidations (settings + personas).
    assert.deepEqual(
        getInvalidatedCacheCommands('commit_settings_sections'),
        getInvalidatedCacheCommands('finish_settings_commit'),
    );
    assert.deepEqual(
        getInvalidatedCacheCommands('commit_settings_sections'),
        ['get_sillytavern_settings', 'get_personas'],
    );

    // 2. chat_state_handle:set_global_variables invalidates get_sillytavern_settings; reads do not.
    assert.deepEqual(
        getInvalidatedCacheCommands('chat_state_handle', { request: { action: 'set_global_variables', variables: {} } }),
        ['get_sillytavern_settings'],
    );
    assert.deepEqual(
        getInvalidatedCacheCommands('chat_state_handle', { request: { action: 'get_state' } }),
        [],
    );

    // 3. All 5 incremental chat mutation commands match finish_chat_commit invalidation rules.
    const expectedChatTargets = getInvalidatedCacheCommands('finish_chat_commit');
    assert.ok(expectedChatTargets.length > 0, 'finish_chat_commit must declare chat summary invalidations');
    for (const cmd of [
        'append_chat_message',
        'update_chat_message',
        'delete_chat_messages',
        'switch_chat_swipe',
        'update_chat_metadata',
    ]) {
        assert.deepEqual(getInvalidatedCacheCommands(cmd), expectedChatTargets, `${cmd} must match finish_chat_commit`);
    }

    // 4. End-to-end broker cache invalidation via invokeService and direct tauri-bridge invoke.
    let stSettingsRev = 0;
    const rawInvoke = async (command) => {
        if (command === 'get_sillytavern_settings') return { rev: ++stSettingsRev };
        return { ok: true };
    };
    const service = createInvokeService({
        policies: createHostInvokePolicies(),
        invoke: rawInvoke,
    });

    assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 1);
    assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 1);
    await service.invokeTransport('commit_settings_sections', { request: { sections: {} } });
    assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 2);

    await service.safeInvoke('chat_state_handle', { request: { action: 'get_state' } });
    assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 2);
    await service.safeInvoke('chat_state_handle', { request: { action: 'set_global_variables', variables: { a: 1 } } });
    assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 3);

    const prevWindow = globalThis.window;
    globalThis.window = /** @type {any} */ ({
        __TAURI_INTERNALS__: { invoke: rawInvoke },
        __TAURITAVERN__: {
            invoke: {
                safeInvoke: service.safeInvoke,
                invalidate: service.invalidateInvoke,
                invalidateAll: service.invalidateInvokeAll,
            },
        },
    });
    try {
        await bridgeInvoke('commit_settings_sections', { request: { sections: {} } });
        assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 4);

        await bridgeInvoke('chat_state_handle', { request: { action: 'set_global_variables', variables: { a: 2 } } });
        assert.equal((await service.safeInvoke('get_sillytavern_settings')).rev, 5);
    } finally {
        if (prevWindow === undefined) delete globalThis.window;
        else globalThis.window = prevWindow;
    }
});
