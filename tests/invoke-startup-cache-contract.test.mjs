import assert from 'node:assert/strict';
import test from 'node:test';
import { createInvokeBroker } from '../src/tauri/main/brokers/invoke-broker.js';
import { createHostInvokePolicies } from '../src/tauri/main/kernel/invokes/invoke-policies.js';
import { createInvokeService } from '../src/tauri/main/services/invokes/invoke-service.js';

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
