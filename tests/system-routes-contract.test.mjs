import assert from 'node:assert/strict';
import test from 'node:test';

import { setActiveHostContext } from '../src/tauri/main/context/runtime-context.js';
import { createHostInvokePolicies } from '../src/tauri/main/kernel/invokes/invoke-policies.js';
import { createInvokeService } from '../src/tauri/main/services/invokes/invoke-service.js';
import {
    cancelDataArchiveJob,
    discardExportDataArchive,
    exportUserBackupArchive,
    getDataArchiveJobStatus,
    saveExportDataArchive,
    startExportDataArchive,
    startExportUserBackupArchive,
} from '../src/scripts/tauri/ipc/archive-export-ipc.js';
import { readSecretsState } from '../src/scripts/tauri/ipc/settings-ipc.js';
import {
    fetchBootstrapMetadata,
    getCsrfToken,
    pingBackend,
} from '../src/scripts/tauri/ipc/system-ipc.js';

test('system IPC provides local ping and CSRF token responses', () => {
    assert.deepEqual(pingBackend(), { result: 'ok' });
    assert.deepEqual(getCsrfToken(), { token: 'tauri-dummy-token' });
});

test('fetchBootstrapMetadata primes secret_handle read_state cache and normalizes characters', async () => {
    let secretReadCalls = 0;
    const invokeService = createInvokeService({
        policies: createHostInvokePolicies(),
        invoke: async (command, args) => {
            if (command === 'get_bootstrap_metadata') {
                return {
                    ios_policy: { scope: 'desktop' },
                    available_chat_completion_sources: ['openai'],
                    supports_native_chat_compiler: true,
                    groups: [],
                    avatars: ['user.png'],
                    secret_state: { api_key_openai: [{ id: 'k1', active: true }] },
                    characters: [
                        {
                            name: 'Seraphina',
                            avatar: 'Seraphina.png',
                            shallow: true,
                            json_data: JSON.stringify({
                                spec: 'chara_card_v2',
                                data: { name: 'Seraphina', description: 'Archivist' },
                            }),
                        },
                    ],
                };
            }
            if (command === 'secret_handle' && args?.request?.action === 'read_state') {
                secretReadCalls += 1;
                return { api_key_openai: [] };
            }
            throw new Error(`Unexpected command: ${command}`);
        },
    });

    const metadata = await fetchBootstrapMetadata({
        invoke: invokeService.safeInvoke,
        broker: invokeService.invokeBroker,
    });

    assert.equal(metadata.characters.length, 1);
    assert.equal(metadata.characters[0].name, 'Seraphina');
    assert.equal(metadata.characters[0].description, 'Archivist');
    assert.equal(metadata.characters[0].avatar, 'Seraphina.png');
    assert.equal(metadata.characters[0].talkativeness, 0.5);
    assert.equal(metadata.characters[0].fav, false);

    // Subsequent secret state read must hit the InvokeBroker cache primed by fetchBootstrapMetadata.
    const cachedSecrets = await readSecretsState({ invoke: invokeService.safeInvoke });
    assert.deepEqual(cachedSecrets, { api_key_openai: [{ id: 'k1', active: true }] });
    assert.equal(secretReadCalls, 0);
});

test('fetchBootstrapMetadata uses singleton active host context when deps are omitted', async (t) => {
    t.after(() => setActiveHostContext(null));

    const primed = [];
    const normalizedInput = [];
    setActiveHostContext(/** @type {any} */ ({
        safeInvoke: async (command) => {
            assert.equal(command, 'get_bootstrap_metadata');
            return {
                characters: [{ name: 'Alice', avatar: 'Alice.png' }],
                secret_state: null,
            };
        },
        invokeBroker: {
            prime: (...args) => primed.push(args),
        },
        normalizeCharacter: (character) => {
            normalizedInput.push(character);
            return { ...character, normalizedByContext: true };
        },
    }));

    const metadata = await fetchBootstrapMetadata();
    assert.deepEqual(primed, [], 'null secret_state must not prime broker cache');
    assert.equal(normalizedInput.length, 1);
    assert.deepEqual(metadata.characters, [{ name: 'Alice', avatar: 'Alice.png', normalizedByContext: true }]);
});

test('archive-export IPC validates user backup handles and forwards archive export commands', async () => {
    const calls = [];
    const invokeFn = async (command, args) => {
        calls.push({ command, args });
        if (command === 'export_user_backup_archive') {
            return { delivered: true, includes_secrets: false };
        }
        if (command === 'start_export_data_archive') {
            return '  job-42  ';
        }
        throw new Error(`Unexpected command: ${command}`);
    };

    await assert.rejects(
        () => exportUserBackupArchive('   ', invokeFn),
        (err) => err?.status === 400 && /handle is required/i.test(err?.message),
    );
    assert.deepEqual(calls, []);

    const backup = await exportUserBackupArchive('  default-user  ', invokeFn);
    assert.deepEqual(backup, { ok: true, delivered: true, includes_secrets: false });
    assert.deepEqual(calls[0], { command: 'export_user_backup_archive', args: { handle: 'default-user' } });

    const jobId = await startExportDataArchive(invokeFn);
    assert.equal(jobId, 'job-42');
    assert.deepEqual(calls[1], { command: 'start_export_data_archive', args: undefined });

    await assert.rejects(
        () => startExportDataArchive(async () => '   '),
        /Export job id is missing/,
    );
});

test('archive-export IPC supports cancellable user backup job lifecycle wrappers', async () => {
    const calls = [];
    const invokeFn = async (command, args) => {
        calls.push({ command, args });
        if (command === 'start_export_user_backup_archive') {
            return { job_id: '  backup-job-7  ', includes_secrets: args.handle === 'admin' };
        }
        if (command === 'get_data_archive_job_status') {
            return { job_id: args.job_id, state: 'running', stage: 'archiving', progress_percent: 42.5, message: 'Packing' };
        }
        if (command === 'cancel_data_archive_job') {
            return undefined;
        }
        if (command === 'discard_export_data_archive') {
            return undefined;
        }
        if (command === 'save_export_data_archive') {
            return { delivered: args.job_id === 'backup-job-7' };
        }
        throw new Error(`Unexpected command: ${command}`);
    };

    await assert.rejects(
        () => startExportUserBackupArchive('   ', invokeFn),
        (err) => err?.status === 400 && /handle is required/i.test(err?.message),
    );
    await assert.rejects(
        () => getDataArchiveJobStatus('   ', invokeFn),
        (err) => err?.status === 400 && /job id is required/i.test(err?.message),
    );
    await assert.rejects(
        () => cancelDataArchiveJob('', invokeFn),
        (err) => err?.status === 400 && /job id is required/i.test(err?.message),
    );
    await assert.rejects(
        () => discardExportDataArchive('   ', invokeFn),
        (err) => err?.status === 400 && /job id is required/i.test(err?.message),
    );
    await assert.rejects(
        () => saveExportDataArchive('   ', invokeFn),
        (err) => err?.status === 400 && /job id is required/i.test(err?.message),
    );
    assert.deepEqual(calls, []);

    const startedNoSecrets = await startExportUserBackupArchive('  default-user  ', invokeFn);
    assert.deepEqual(startedNoSecrets, { job_id: 'backup-job-7', includes_secrets: false });
    assert.deepEqual(calls[0], { command: 'start_export_user_backup_archive', args: { handle: 'default-user' } });

    const startedWithSecrets = await startExportUserBackupArchive(' admin ', invokeFn);
    assert.deepEqual(startedWithSecrets, { job_id: 'backup-job-7', includes_secrets: true });
    assert.deepEqual(calls[1], { command: 'start_export_user_backup_archive', args: { handle: 'admin' } });

    await assert.rejects(
        () => startExportUserBackupArchive('default-user', async () => ({ job_id: '   ', includes_secrets: false })),
        /User backup export job id is missing/,
    );

    const status = await getDataArchiveJobStatus('  backup-job-7  ', invokeFn);
    assert.deepEqual(status, {
        job_id: 'backup-job-7',
        state: 'running',
        stage: 'archiving',
        progress_percent: 42.5,
        message: 'Packing',
    });
    assert.deepEqual(calls[2], { command: 'get_data_archive_job_status', args: { job_id: 'backup-job-7' } });

    assert.deepEqual(await getDataArchiveJobStatus('backup-job-7', async () => null), {});

    await cancelDataArchiveJob('  backup-job-7  ', invokeFn);
    assert.deepEqual(calls[3], { command: 'cancel_data_archive_job', args: { job_id: 'backup-job-7' } });

    const delivered = await saveExportDataArchive('  backup-job-7  ', invokeFn);
    assert.deepEqual(delivered, { delivered: true });
    assert.deepEqual(calls[4], { command: 'save_export_data_archive', args: { job_id: 'backup-job-7' } });

    const notDelivered = await saveExportDataArchive('other-job', invokeFn);
    assert.deepEqual(notDelivered, { delivered: false });
    assert.deepEqual(calls[5], { command: 'save_export_data_archive', args: { job_id: 'other-job' } });

    await discardExportDataArchive('  backup-job-7  ', invokeFn);
    assert.deepEqual(calls[6], { command: 'discard_export_data_archive', args: { job_id: 'backup-job-7' } });
});
