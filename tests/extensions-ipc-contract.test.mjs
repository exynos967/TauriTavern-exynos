import assert from 'node:assert/strict';
import test from 'node:test';
import * as extensions from '../src/scripts/tauri/ipc/extensions-ipc.js';
import { createHostInvokePolicies } from '../src/tauri/main/kernel/invokes/invoke-policies.js';
import { createInvokeService } from '../src/tauri/main/services/invokes/invoke-service.js';

const ref = { extensionName: 'third-party/Example', global: true };

function installHost(t, invoke) {
    const service = createInvokeService({ invoke, policies: createHostInvokePolicies() });
    const previous = { window: globalThis.window, document: globalThis.document };
    globalThis.window = { __TAURITAVERN__: { invoke: service } };
    globalThis.document = { documentElement: { lang: 'zh-CN' } };
    t.after(() => {
        for (const [key, value] of Object.entries(previous)) {
            if (value === undefined) delete globalThis[key];
            else globalThis[key] = value;
        }
    });
    return () => service.safeInvoke('get_extensions');
}

test('extension reads preserve discovery cache; every successful mutation refreshes it', async t => {
    let revision = 0;
    const url = 'https://example.org/Example.git';
    const branches = [{ name: 'main', commit: 'abc', current: true, label: '' }];
    const discover = installHost(t, async (command, args) => {
        if (command === 'get_extensions') return ++revision;
        assert.equal(args.locale, 'zh-cn');
        if (command === 'install_extension') {
            assert.deepEqual(args, { url, global: true, branch: 'main', locale: 'zh-cn' });
            return { display_name: 'Example', folder_name: 'Example', extension_path: 'extensions/Example' };
        }
        assert.equal(args.extensionName, ref.extensionName);
        if (command === 'move_extension') {
            assert.deepEqual(args, { extensionName: ref.extensionName, source: 'global', destination: 'local', locale: 'zh-cn' });
            return;
        }
        assert.equal(args.global, true);
        switch (command) {
            case 'get_extension_version':
                return { current_branch_name: 'main', current_commit_hash: 'abc', is_up_to_date: false, remote_url: url };
            case 'get_extension_branches': return branches;
            case 'update_extension': return { is_up_to_date: false, short_commit_hash: 'def' };
            case 'switch_extension_branch': assert.equal(args.branch, 'next'); return;
            case 'delete_extension': return;
            default: assert.fail(command);
        }
    });
    assert.equal(await discover(), 1);
    assert.deepEqual(await extensions.getExtensionVersion(ref), {
        currentBranchName: 'main', currentCommitHash: 'abc', isUpToDate: false, remoteUrl: url,
    });
    assert.deepEqual(await extensions.getExtensionBranches(ref), branches);
    assert.equal(await discover(), 1);
    const installed = await extensions.installExtension({ url, global: true, branch: ' main ' });
    assert.equal(installed.folderName, 'Example');
    assert.equal(installed.extensionPath, 'extensions/Example');
    assert.equal(await discover(), 2);
    assert.deepEqual(await extensions.updateExtension(ref), { isUpToDate: false, shortCommitHash: 'def' });
    assert.equal(await discover(), 3);
    await extensions.switchExtensionBranch({ ...ref, branch: 'next' });
    assert.equal(await discover(), 4);
    await extensions.moveExtension({ extensionName: ref.extensionName, source: 'global', destination: 'local' });
    assert.equal(await discover(), 5);
    await extensions.deleteExtension(ref);
    assert.equal(await discover(), 6);
});

test('aborted version checks skip dispatch or ignore a late host error', async t => {
    const started = Promise.withResolvers();
    const pending = Promise.withResolvers();
    let calls = 0;
    installHost(t, () => {
        calls++;
        started.resolve();
        return pending.promise;
    });
    assert.equal(await extensions.getExtensionVersion(ref, AbortSignal.abort()), null);
    assert.equal(calls, 0);
    const controller = new AbortController();
    const check = extensions.getExtensionVersion(ref, controller.signal);
    await started.promise;
    controller.abort();
    assert.equal(await check, null);
    pending.reject(new Error('late network error'));
    assert.equal(calls, 1);
});
