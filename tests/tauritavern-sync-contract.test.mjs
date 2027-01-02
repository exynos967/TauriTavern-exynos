import assert from 'node:assert/strict';
import test from 'node:test';

const importSyncJobEvents = () => import(new URL(
    '../src/scripts/tauri/setting/setting-panel/sync-job-events.js',
    import.meta.url,
).href);
const importSyncState = () => import(new URL(
    '../src/scripts/tauri/setting/setting-panel/sync-state.js',
    import.meta.url,
).href);

function installLocalStorage(initial = {}) {
    const store = new Map(Object.entries(initial));
    globalThis.localStorage = {
        getItem: key => store.get(key) ?? null,
        setItem: (key, value) => store.set(key, String(value)),
        removeItem: key => store.delete(key),
    };
    return globalThis.localStorage;
}

async function withMutedWarnings(task) {
    const warn = console.warn;
    console.warn = () => {};
    try {
        return await task();
    } finally {
        console.warn = warn;
    }
}

test('sync job events expose only user-relevant progress and completion', async () => {
    const { resolveSyncJobEventAction, syncFailureRequiresReload } = await importSyncJobEvents();
    const progress = {
        direction: 'Push',
        phase: 'Uploading',
        files_done: 1,
        files_total: 2,
        bytes_done: 3,
        bytes_total: 4,
        current_path: 'characters/a.png',
    };

    assert.deepEqual(resolveSyncJobEventAction({
        status: 'progress',
        job: {
            endpoint: { type: 'remote_server', server_device_id: 'server-1' },
            origin: { type: 'manual' },
        },
        progress,
    }), {
        type: 'progress',
        title: 'LT-Sync progress',
        payload: progress,
    });

    const remoteRequest = {
        status: 'completed',
        job: {
            endpoint: { type: 'lan_peer', device_id: 'peer-1' },
            intent: 'pull_to_local',
            origin: { type: 'remote_request', peer_id: 'peer-1' },
        },
        result: {
            status: 'completed',
            summary: { files_total: 1, bytes_total: 2, files_deleted: 0 },
        },
    };
    assert.deepEqual(resolveSyncJobEventAction(remoteRequest), {
        type: 'report',
        report: {
            job: remoteRequest.job,
            result: remoteRequest.result,
        },
    });
    assert.deepEqual(resolveSyncJobEventAction({
        ...remoteRequest,
        job: {
            endpoint: { type: 'remote_server', server_device_id: 'server-1' },
            origin: { type: 'scheduled' },
        },
    }), { type: 'ignore' });

    assert.equal(syncFailureRequiresReload({
        status: 'failed',
        failure_kind: 'after_partial_local_mutation',
    }), true);
    assert.equal(syncFailureRequiresReload({
        status: 'failed',
        failure_kind: 'without_local_mutation',
    }), false);
});

test('sync dataset selection migrates legacy keys and policy versions safely without throwing', async () => {
    const { getSyncDatasetSelection } = await importSyncState();
    const v1Catalog = {
        policyVersion: 1,
        supportedDatasetIds: ['characters', 'chats'],
        defaultDatasetIds: ['characters'],
    };
    const legacy = JSON.stringify({ policy_version: 1, dataset_ids: ['chats'] });
    const storage = installLocalStorage({
        'tauritavern:sync_v2_dataset_selection': legacy,
    });

    assert.deepEqual(await withMutedWarnings(() => getSyncDatasetSelection(v1Catalog)), {
        policy_version: 1,
        dataset_ids: ['chats'],
    });
    assert.equal(storage.getItem('tauritavern:sync_v2_dataset_selection'), null);
    assert.equal(storage.getItem('tauritavern:sync_dataset_selection'), legacy);

    // Policy v1 -> v2 upgrade preserves supported non-sensitive datasets, drops unknown IDs,
    // and never auto-adds or silently carries sensitive/backup datasets or expands scope.
    const v2Catalog = {
        policyVersion: 2,
        supportedDatasetIds: ['settings.core', 'chat.character.history', 'world.compiler_ir', 'secrets.api_keys', 'backups'],
        defaultDatasetIds: ['settings.core', 'chat.character.history', 'world.compiler_ir'],
    };
    const upgradeStorage = installLocalStorage({
        'tauritavern:sync_dataset_selection': JSON.stringify({
            policy_version: 1,
            dataset_ids: ['settings.core', 'removed.legacy', 'secrets.api_keys', 'backups'],
        }),
        'tauritavern:sync_v2_dataset_selection': legacy,
    });
    const migrated = await withMutedWarnings(() => getSyncDatasetSelection(v2Catalog));
    assert.deepEqual(migrated, {
        policy_version: 2,
        dataset_ids: ['settings.core'],
    });
    assert.equal(upgradeStorage.getItem('tauritavern:sync_v2_dataset_selection'), null);
    assert.equal(upgradeStorage.getItem('tauritavern:sync_dataset_selection'), JSON.stringify(migrated));

    // Policy v1 selection with no compatible non-sensitive datasets falls back to safe defaults.
    const emptyIntersectionStorage = installLocalStorage({
        'tauritavern:sync_dataset_selection': JSON.stringify({
            policy_version: 1,
            dataset_ids: ['removed.legacy', 'secrets.api_keys', 'backups'],
        }),
    });
    const recoveredEmpty = await withMutedWarnings(() => getSyncDatasetSelection(v2Catalog));
    assert.deepEqual(recoveredEmpty, {
        policy_version: 2,
        dataset_ids: v2Catalog.defaultDatasetIds,
    });
    assert.equal(
        emptyIntersectionStorage.getItem('tauritavern:sync_dataset_selection'),
        JSON.stringify(recoveredEmpty),
    );

    // Corrupt JSON or invalid current-version selection recovers cleanly instead of crashing.
    for (const raw of ['{bad', 'null', '[]', JSON.stringify({ policy_version: 2, dataset_ids: ['unknown'] })]) {
        const corruptStorage = installLocalStorage({
            'tauritavern:sync_dataset_selection': raw,
            'tauritavern:sync_v2_dataset_selection': legacy,
        });
        const recovered = await withMutedWarnings(() => getSyncDatasetSelection(v2Catalog));
        assert.deepEqual(recovered, {
            policy_version: 2,
            dataset_ids: v2Catalog.defaultDatasetIds,
        });
        assert.equal(corruptStorage.getItem('tauritavern:sync_v2_dataset_selection'), null);
        assert.equal(
            corruptStorage.getItem('tauritavern:sync_dataset_selection'),
            JSON.stringify(recovered),
        );
    }
});

test('LAN pairing links and sync pair URI classifier enforce lumentavern:// scheme explicitly', async () => {
    const { classifySyncPairUri, parseLanSyncPairUri } = await importSyncState();
    const lanUri = 'lumentavern://lan-sync/pair?v=2&url=https%3A%2F%2F192.168.1.2%3A4567&spki=test-pin';
    const ltUri = 'lumentavern://lt-sync/pair?v=2&url=https%3A%2F%2Fsync.example.com&token=abc';
    const legacyTtUri = 'tauritavern://tt-sync/pair?v=2&url=https%3A%2F%2Fsync.example.com&token=abc';

    assert.deepEqual(parseLanSyncPairUri(lanUri), {
        baseUrl: 'https://192.168.1.2:4567', spki: 'test-pin', deviceId: null,
    });
    assert.equal(parseLanSyncPairUri(`${lanUri}&device_id=peer-1`).deviceId, 'peer-1');
    assert.throws(() => parseLanSyncPairUri(lanUri.replace('lumentavern://', 'tauritavern://')), /must start with lumentavern:\/\//);
    assert.throws(() => parseLanSyncPairUri(lanUri.replace('lan-sync/pair', 'lt-sync/pair')), /not a LAN Sync pairing link/);
    assert.throws(() => parseLanSyncPairUri(lanUri.replace('v=2', 'v=1')), /must be v=2/);
    assert.throws(() => parseLanSyncPairUri(lanUri.replace('&spki=test-pin', '')), /missing spki/);

    assert.deepEqual(classifySyncPairUri(`  ${ltUri}  `), { kind: 'lt-sync', uri: ltUri });
    assert.deepEqual(classifySyncPairUri(`  ${lanUri}  `), { kind: 'lan-sync', uri: lanUri });
    assert.throws(() => classifySyncPairUri(lanUri.replace('&spki=test-pin', '')), /missing spki/);
    assert.throws(
        () => classifySyncPairUri(legacyTtUri),
        /Legacy TT-Sync pairing links \(tauritavern:\/\/tt-sync\/pair\) are no longer supported/,
    );
    for (const invalid of [
        '',
        'not a url',
        'https://example.com/pair',
        'tauritavern://lan-sync/pair?v=2&url=https%3A%2F%2F192.168.1.2%3A4567&spki=test-pin',
        'lumentavern://lt-sync/other',
    ]) {
        assert.throws(
            () => classifySyncPairUri(invalid),
            /Unrecognized pairing link\. Expected lumentavern:\/\/lt-sync\/pair or lumentavern:\/\/lan-sync\/pair\./,
        );
    }
});
