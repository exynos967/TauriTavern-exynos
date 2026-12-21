import { installHostIdentity } from './helpers/host-identity.mjs';
import test from 'node:test';
import assert from 'node:assert/strict';

import { jsonResponse, textResponse } from '../src/tauri/main/http-utils.js';
import { createRouteRegistry } from '../src/tauri/main/router.js';
import { registerSettingsRoutes } from '../src/tauri/main/routes/settings-routes.js';
import { createInvokeService } from '../src/tauri/main/services/invokes/invoke-service.js';
import { createHostInvokePolicies } from '../src/tauri/main/kernel/invokes/invoke-policies.js';
import {
    capturePresetRevisions,
    captureSinglePresetRevision,
    createPresetRevisionStore,
    extractPresetFromSettingsSnapshot,
    getPresetRevision,
    isPresetConflictError,
    resetPresetRevisionsForTest,
    savePresetWithOptimisticLock,
} from '../src/scripts/util/preset-revision-store.js';

test.beforeEach(t => t.after(installHostIdentity()));

const encoder = new TextEncoder();

/**
 * In-memory authoritative CAS backend mirroring `SqlitePresetRepository::save_preset_with_revision`,
 * `preset_commands::save_preset`, and `SettingsService::get_sillytavern_settings`, wired behind the
 * real production `registerSettingsRoutes` + `createInvokeService` stack.
 */
function createProductionPresetStack(initialPresets = {}) {
    /** @type {Map<string, Map<string, { preset: Record<string, any>; revision: number }>>} */
    const table = new Map();
    let revisionWatermark = 0;

    const canonicalApi = (apiId) => (apiId === 'koboldhorde' ? 'kobold' : String(apiId || '').trim());

    for (const [apiId, entries] of Object.entries(initialPresets)) {
        const bucket = new Map();
        for (const [name, preset] of Object.entries(entries)) {
            bucket.set(name, { preset: structuredClone({ ...preset, name }), revision: 1 });
            revisionWatermark = Math.max(revisionWatermark, 1);
        }
        table.set(canonicalApi(apiId), bucket);
    }

    let settingsReadCount = 0;
    let saveInvokeCount = 0;

    const serializeSettingsPayload = () => {
        const openaiNames = [];
        const openaiSettings = [];
        const koboldNames = [];
        const koboldSettings = [];
        const instruct = [];
        /** @type {Record<string, Record<string, number>>} */
        const presetRevisions = {};

        for (const [apiId, bucket] of table.entries()) {
            const revBucket = {};
            for (const [name, row] of bucket.entries()) {
                revBucket[name] = row.revision;
                if (apiId === 'openai') {
                    openaiNames.push(name);
                    openaiSettings.push(JSON.stringify(row.preset));
                } else if (apiId === 'kobold') {
                    koboldNames.push(name);
                    koboldSettings.push(JSON.stringify(row.preset));
                } else if (apiId === 'instruct') {
                    instruct.push(structuredClone(row.preset));
                }
            }
            if (Object.keys(revBucket).length > 0) {
                presetRevisions[apiId] = revBucket;
            }
        }

        return {
            settings: JSON.stringify({}),
            openai_setting_names: openaiNames,
            openai_settings: openaiSettings,
            koboldai_setting_names: koboldNames,
            koboldai_settings: koboldSettings,
            instruct,
            preset_revisions: presetRevisions,
        };
    };

    const invokeService = createInvokeService({
        policies: createHostInvokePolicies(),
        invoke: async (command, args) => {
            switch (command) {
                case 'get_sillytavern_settings':
                    settingsReadCount += 1;
                    return encoder.encode(JSON.stringify(serializeSettingsPayload()));
                case 'save_preset': {
                    saveInvokeCount += 1;
                    const { name, apiId, preset_json, expected_revision } = args.dto;
                    const key = canonicalApi(apiId);
                    if (!table.has(key)) table.set(key, new Map());
                    const bucket = table.get(key);
                    const existing = bucket.get(name);
                    const currentRevision = existing ? existing.revision : 0;
                    if (expected_revision !== undefined && expected_revision !== null && expected_revision !== currentRevision) {
                        throw {
                            Conflict: `Preset \`${key}/${name}\` revision conflict: expected revision ${expected_revision}, current revision ${currentRevision}`,
                        };
                    }
                    const parsed = JSON.parse(preset_json);
                    const nextRevision = Math.max(revisionWatermark, currentRevision) + 1;
                    revisionWatermark = nextRevision;
                    bucket.set(name, {
                        preset: structuredClone({ ...parsed, name }),
                        revision: nextRevision,
                    });
                    return { name, revision: nextRevision };
                }
                case 'delete_preset': {
                    const { name, apiId } = args.dto;
                    const key = canonicalApi(apiId);
                    const deleted = table.get(key)?.get(name);
                    if (deleted) {
                        revisionWatermark = Math.max(revisionWatermark, deleted.revision);
                        table.get(key)?.delete(name);
                    }
                    return null;
                }
                default:
                    throw new Error(`Unexpected invoke command: ${command}`);
            }
        },
    });

    const router = createRouteRegistry();
    registerSettingsRoutes(router, invokeService, { jsonResponse, textResponse });

    /** @type {typeof fetch} */
    const routeFetch = async (input, init = {}) => {
        const path = typeof input === 'string' ? input : input.toString();
        const method = init.method || 'GET';
        const body = typeof init.body === 'string' && init.body.length > 0 ? JSON.parse(init.body) : {};
        const response = await router.handle({ method, path, body, init });
        assert.ok(response, `Route must handle ${method} ${path}`);
        return response;
    };

    return {
        routeFetch,
        getStored(apiId, name) {
            return table.get(canonicalApi(apiId))?.get(name) ?? null;
        },
        getMetrics() {
            return { settingsReadCount, saveInvokeCount };
        },
    };
}

test('A-06: dual windows loading the same preset serialize via expectedRevision — first succeeds with incremented revision, stale second fails with 409 preserving first write', async () => {
    const stack = createProductionPresetStack({
        openai: {
            Shared: { temperature: 0.7, marker: 'initial' },
        },
    });

    // Two independent browser windows each maintain their own revision store.
    const windowAStore = createPresetRevisionStore();
    const windowBStore = createPresetRevisionStore();

    // Both windows load settings through production /api/settings/get and capture revision 1.
    const loadForWindow = async (store) => {
        const res = await stack.routeFetch('/api/settings/get', { method: 'POST', body: '{}' });
        assert.equal(res.status, 200);
        const snapshot = await res.json();
        store.captureFromSettingsSnapshot(snapshot.preset_revisions);
        return snapshot;
    };

    await loadForWindow(windowAStore);
    await loadForWindow(windowBStore);
    assert.equal(windowAStore.get('openai', 'Shared'), 1);
    assert.equal(windowBStore.get('openai', 'Shared'), 1);

    // Window A saves first -> sends expectedRevision: 1 -> succeeds with revision 2.
    const saveA = await savePresetWithOptimisticLock({
        apiId: 'openai',
        name: 'Shared',
        preset: { temperature: 1.15, marker: 'window-a-win' },
        existsLocally: true,
        store: windowAStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    assert.deepEqual(saveA.data, { name: 'Shared', revision: 2 });
    assert.equal(windowAStore.get('openai', 'Shared'), 2);
    assert.deepEqual(stack.getStored('openai', 'Shared'), {
        preset: { name: 'Shared', temperature: 1.15, marker: 'window-a-win' },
        revision: 2,
    });

    // Window B attempts to save with stale baseline (revision 1) -> rejected with 409 Conflict.
    const invokesBeforeB = stack.getMetrics().saveInvokeCount;
    await assert.rejects(
        () => savePresetWithOptimisticLock({
            apiId: 'openai',
            name: 'Shared',
            preset: { temperature: 0.25, marker: 'window-b-stale' },
            existsLocally: true,
            store: windowBStore,
            fetchFn: stack.routeFetch,
            allowConflictPrompt: false,
        }),
        (error) => {
            assert.ok(isPresetConflictError(error));
            assert.equal(error.status, 409);
            assert.equal(error.expectedRevision, 1);
            assert.equal(error.resolution, 'unresolved');
            return true;
        },
    );
    // Exactly one save attempt: no silent overwrite, no retry loop.
    assert.equal(stack.getMetrics().saveInvokeCount, invokesBeforeB + 1);
    // Window A's committed content and revision remain completely intact.
    assert.deepEqual(stack.getStored('openai', 'Shared'), {
        preset: { name: 'Shared', temperature: 1.15, marker: 'window-a-win' },
        revision: 2,
    });

    // Window B chooses "reload" recovery on conflict -> fetches latest revision 2 without overwriting, then saves cleanly to revision 3.
    let reloadedPreset = null;
    await assert.rejects(
        () => savePresetWithOptimisticLock({
            apiId: 'openai',
            name: 'Shared',
            preset: { temperature: 0.25, marker: 'window-b-stale' },
            existsLocally: true,
            store: windowBStore,
            fetchFn: stack.routeFetch,
            onConflict: () => 'reload',
            reloadLatest: async () => {
                const refreshed = await loadForWindow(windowBStore);
                reloadedPreset = extractPresetFromSettingsSnapshot(refreshed, 'openai', 'Shared').preset;
            },
        }),
        (error) => isPresetConflictError(error) && error.resolution === 'reloaded',
    );
    assert.equal(windowBStore.get('openai', 'Shared'), 2);
    assert.equal(reloadedPreset?.marker, 'window-a-win');
    assert.equal(stack.getStored('openai', 'Shared')?.preset.marker, 'window-a-win');

    // Now Window B saves on top of fresh revision 2 -> succeeds and advances to revision 3.
    const saveBAfterReload = await savePresetWithOptimisticLock({
        apiId: 'openai',
        name: 'Shared',
        preset: { ...reloadedPreset, temperature: 0.85, marker: 'window-b-merged' },
        existsLocally: true,
        store: windowBStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    assert.deepEqual(saveBAfterReload.data, { name: 'Shared', revision: 3 });
    assert.equal(windowBStore.get('openai', 'Shared'), 3);
    assert.equal(stack.getStored('openai', 'Shared')?.preset.marker, 'window-b-merged');

    // Window A (now stale at revision 2) explicitly confirms single force overwrite -> advances to revision 4 cleanly.
    const invokesBeforeForce = stack.getMetrics().saveInvokeCount;
    const forcedA = await savePresetWithOptimisticLock({
        apiId: 'openai',
        name: 'Shared',
        preset: { temperature: 1.3, marker: 'window-a-forced' },
        existsLocally: true,
        store: windowAStore,
        fetchFn: stack.routeFetch,
        onConflict: () => 'force',
    });
    assert.equal(forcedA.forced, true);
    assert.deepEqual(forcedA.data, { name: 'Shared', revision: 4 });
    // Exactly two requests: initial stale attempt (409) + single explicit force attempt (200).
    assert.equal(stack.getMetrics().saveInvokeCount, invokesBeforeForce + 2);
    assert.equal(windowAStore.get('openai', 'Shared'), 4);
    assert.equal(stack.getStored('openai', 'Shared')?.preset.marker, 'window-a-forced');
});

test('A-06: concurrent brand-new preset creation sends expectedRevision=0 and rejects racing creator with 409', async () => {
    const stack = createProductionPresetStack({});
    const windowAStore = createPresetRevisionStore();
    const windowBStore = createPresetRevisionStore();

    const createdA = await savePresetWithOptimisticLock({
        apiId: 'instruct',
        name: 'NewTemplate',
        preset: { name: 'NewTemplate', input_sequence: '<|A|>', output_sequence: '<|end|>' },
        existsLocally: false,
        store: windowAStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    assert.deepEqual(createdA.data, { name: 'NewTemplate', revision: 1 });
    assert.equal(windowAStore.get('instruct', 'NewTemplate'), 1);

    // Racing Window B also believes preset is brand-new (existsLocally: false -> expectedRevision: 0) -> 409 Conflict.
    await assert.rejects(
        () => savePresetWithOptimisticLock({
            apiId: 'instruct',
            name: 'NewTemplate',
            preset: { name: 'NewTemplate', input_sequence: '<|B|>', output_sequence: '<|end|>' },
            existsLocally: false,
            store: windowBStore,
            fetchFn: stack.routeFetch,
            allowConflictPrompt: false,
        }),
        (error) => isPresetConflictError(error) && error.status === 409 && error.expectedRevision === 0,
    );
    assert.equal(stack.getStored('instruct', 'NewTemplate')?.preset.input_sequence, '<|A|>');
    assert.equal(stack.getStored('instruct', 'NewTemplate')?.revision, 1);

    // Deleting clears baseline so re-creation passes expectedRevision=0 and allocates a strictly
    // higher monotonic revision (> deletedRevision), blocking stale pre-delete ABA writes with 409.
    const deletedRevision = stack.getStored('instruct', 'NewTemplate')?.revision ?? 0;
    const deleteRes = await stack.routeFetch('/api/presets/delete', {
        method: 'POST',
        body: JSON.stringify({ apiId: 'instruct', name: 'NewTemplate' }),
    });
    assert.equal(deleteRes.status, 200);
    windowAStore.delete('instruct', 'NewTemplate');

    const recreated = await savePresetWithOptimisticLock({
        apiId: 'instruct',
        name: 'NewTemplate',
        preset: { name: 'NewTemplate', input_sequence: '<|recreated|>', output_sequence: '<|end|>' },
        existsLocally: false,
        store: windowAStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    assert.equal(recreated.data.name, 'NewTemplate');
    assert.ok(
        (recreated.data.revision ?? 0) > deletedRevision,
        `recreated revision ${recreated.data.revision} must be strictly greater than deleted revision ${deletedRevision}`,
    );
    assert.equal(stack.getStored('instruct', 'NewTemplate')?.preset.input_sequence, '<|recreated|>');

    // A stale window holding deletedRevision (1) from before deletion must be rejected with 409.
    const staleAbaStore = createPresetRevisionStore();
    staleAbaStore.set('instruct', 'NewTemplate', deletedRevision);
    await assert.rejects(
        () => savePresetWithOptimisticLock({
            apiId: 'instruct',
            name: 'NewTemplate',
            preset: { name: 'NewTemplate', input_sequence: '<|stale-aba|>', output_sequence: '<|end|>' },
            existsLocally: true,
            store: staleAbaStore,
            fetchFn: stack.routeFetch,
            allowConflictPrompt: false,
        }),
        (error) => isPresetConflictError(error) && error.status === 409 && error.expectedRevision === deletedRevision,
    );
    assert.equal(stack.getStored('instruct', 'NewTemplate')?.preset.input_sequence, '<|recreated|>');
});

test('R3-02: single-preset reload latest updates only target preset revision without polluting sibling stale presets', async () => {
    const stack = createProductionPresetStack({
        openai: {
            PresetA: { temperature: 0.5, marker: 'a-v1' },
            PresetB: { temperature: 0.6, marker: 'b-v1' },
        },
        instruct: {
            TemplateC: { input_sequence: 'c-v1' },
        },
    });

    const localStore = createPresetRevisionStore();
    const remoteStore = createPresetRevisionStore();

    // Both windows load initial settings: A@1, B@1, TemplateC@1.
    const initialLocal = await (await stack.routeFetch('/api/settings/get', { method: 'POST', body: '{}' })).json();
    localStore.captureFromSettingsSnapshot(initialLocal.preset_revisions);
    const initialRemote = await (await stack.routeFetch('/api/settings/get', { method: 'POST', body: '{}' })).json();
    remoteStore.captureFromSettingsSnapshot(initialRemote.preset_revisions);

    assert.equal(localStore.get('openai', 'PresetA'), 1);
    assert.equal(localStore.get('openai', 'PresetB'), 1);
    assert.equal(localStore.get('instruct', 'TemplateC'), 1);

    // Remote window updates PresetA, PresetB, and TemplateC.
    const remoteSaveA = await savePresetWithOptimisticLock({
        apiId: 'openai',
        name: 'PresetA',
        preset: { temperature: 0.9, marker: 'a-remote' },
        existsLocally: true,
        store: remoteStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    const remoteSaveB = await savePresetWithOptimisticLock({
        apiId: 'openai',
        name: 'PresetB',
        preset: { temperature: 1.1, marker: 'b-remote' },
        existsLocally: true,
        store: remoteStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    const remoteSaveC = await savePresetWithOptimisticLock({
        apiId: 'instruct',
        name: 'TemplateC',
        preset: { name: 'TemplateC', input_sequence: 'c-remote' },
        existsLocally: true,
        store: remoteStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    assert.ok((remoteSaveA.data.revision ?? 0) > 1);
    assert.ok((remoteSaveB.data.revision ?? 0) > 1);
    assert.ok((remoteSaveC.data.revision ?? 0) > 1);

    // Local window saves stale PresetA -> 409 -> chooses single-preset Reload Latest.
    // Mirrors preset-manager.js / openai.js: apply body first, then sync ONLY PresetA's revision.
    const localBodies = {
        PresetA: { temperature: 0.5, marker: 'a-v1' },
        PresetB: { temperature: 0.6, marker: 'b-v1' },
    };
    await assert.rejects(
        () => savePresetWithOptimisticLock({
            apiId: 'openai',
            name: 'PresetA',
            preset: { temperature: 0.2, marker: 'a-local-stale' },
            existsLocally: true,
            store: localStore,
            fetchFn: stack.routeFetch,
            onConflict: () => 'reload',
            reloadLatest: async () => {
                const res = await stack.routeFetch('/api/settings/get', { method: 'POST', body: '{}' });
                const snapshot = await res.json();
                const extracted = extractPresetFromSettingsSnapshot(snapshot, 'openai', 'PresetA');
                assert.equal(extracted.found, true);
                localBodies.PresetA = extracted.preset;
                localStore.captureSingleFromSettingsSnapshot('openai', 'PresetA', snapshot.preset_revisions);
            },
        }),
        (error) => isPresetConflictError(error) && error.resolution === 'reloaded',
    );

    // PresetA adopted remote body + revision, while untouched PresetB and TemplateC keep baseline 1.
    assert.equal(localBodies.PresetA.marker, 'a-remote');
    assert.equal(localStore.get('openai', 'PresetA'), remoteSaveA.data.revision);
    assert.equal(localStore.get('openai', 'PresetB'), 1);
    assert.equal(localStore.get('instruct', 'TemplateC'), 1);

    // Saving stale local PresetB must STILL send expectedRevision=1 and be rejected with 409!
    await assert.rejects(
        () => savePresetWithOptimisticLock({
            apiId: 'openai',
            name: 'PresetB',
            preset: { ...localBodies.PresetB, marker: 'b-local-stale-clobber' },
            existsLocally: true,
            store: localStore,
            fetchFn: stack.routeFetch,
            allowConflictPrompt: false,
        }),
        (error) => isPresetConflictError(error) && error.status === 409 && error.expectedRevision === 1,
    );
    assert.equal(stack.getStored('openai', 'PresetB')?.preset.marker, 'b-remote');

    // Cross-API preset TemplateC is equally protected at baseline 1.
    await assert.rejects(
        () => savePresetWithOptimisticLock({
            apiId: 'instruct',
            name: 'TemplateC',
            preset: { name: 'TemplateC', input_sequence: 'c-stale-clobber' },
            existsLocally: true,
            store: localStore,
            fetchFn: stack.routeFetch,
            allowConflictPrompt: false,
        }),
        (error) => isPresetConflictError(error) && error.status === 409 && error.expectedRevision === 1,
    );
    assert.equal(stack.getStored('instruct', 'TemplateC')?.preset.input_sequence, 'c-remote');

    // Verify top-level `captureSinglePresetRevision` updates/clears strictly the target entry.
    resetPresetRevisionsForTest();
    try {
        capturePresetRevisions({ openai: { PresetA: 1, PresetB: 1 }, kobold: { Classic: 4 } });
        assert.equal(captureSinglePresetRevision('openai', 'PresetA', { openai: { PresetA: 7, PresetB: 9 } }), 7);
        assert.equal(getPresetRevision('openai', 'PresetA'), 7);
        assert.equal(getPresetRevision('openai', 'PresetB'), 1);
        assert.equal(getPresetRevision('kobold', 'Classic'), 4);

        // Missing target clears only that target entry while leaving siblings intact.
        assert.equal(captureSinglePresetRevision('openai', 'PresetA', { openai: { PresetB: 99 } }), undefined);
        assert.equal(getPresetRevision('openai', 'PresetA'), undefined);
        assert.equal(getPresetRevision('openai', 'PresetB'), 1);
        assert.equal(getPresetRevision('kobold', 'Classic'), 4);
    } finally {
        resetPresetRevisionsForTest();
    }
});

test('R3-04: deleting and recreating a preset with the same name never reuses pre-delete revision and blocks stale ABA saves', async () => {
    const stack = createProductionPresetStack({
        openai: {
            Shared: { temperature: 0.7, marker: 'initial-v1' },
        },
    });
    const windowAStore = createPresetRevisionStore();
    const windowBStore = createPresetRevisionStore();

    const snapA = await (await stack.routeFetch('/api/settings/get', { method: 'POST', body: '{}' })).json();
    windowAStore.captureFromSettingsSnapshot(snapA.preset_revisions);
    const snapB = await (await stack.routeFetch('/api/settings/get', { method: 'POST', body: '{}' })).json();
    windowBStore.captureFromSettingsSnapshot(snapB.preset_revisions);
    assert.equal(windowAStore.get('openai', 'Shared'), 1);
    assert.equal(windowBStore.get('openai', 'Shared'), 1);

    // Window A deletes Shared@1 and recreates Shared with existsLocally: false (expectedRevision=0).
    const delRes = await stack.routeFetch('/api/presets/delete', {
        method: 'POST',
        body: JSON.stringify({ apiId: 'openai', name: 'Shared' }),
    });
    assert.equal(delRes.status, 200);
    windowAStore.delete('openai', 'Shared');

    const recreated = await savePresetWithOptimisticLock({
        apiId: 'openai',
        name: 'Shared',
        preset: { temperature: 1.25, marker: 'recreated-fresh' },
        existsLocally: false,
        store: windowAStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    assert.ok((recreated.data.revision ?? 0) > 1);
    assert.equal(windowAStore.get('openai', 'Shared'), recreated.data.revision);

    // Stale Window B still holds expectedRevision=1 from before deletion -> must be rejected with 409.
    await assert.rejects(
        () => savePresetWithOptimisticLock({
            apiId: 'openai',
            name: 'Shared',
            preset: { temperature: 0.1, marker: 'stale-window-b-aba' },
            existsLocally: true,
            store: windowBStore,
            fetchFn: stack.routeFetch,
            allowConflictPrompt: false,
        }),
        (error) => isPresetConflictError(error) && error.status === 409 && error.expectedRevision === 1,
    );
    assert.deepEqual(stack.getStored('openai', 'Shared'), {
        preset: { name: 'Shared', temperature: 1.25, marker: 'recreated-fresh' },
        revision: recreated.data.revision,
    });
});

test('A-06: koboldhorde aliases normalize to canonical kobold revisions and legacy stores without preset_revisions stay compatible', async () => {
    const stack = createProductionPresetStack({
        kobold: {
            Classic: { temp: 0.8 },
        },
    });
    const store = createPresetRevisionStore();
    const res = await stack.routeFetch('/api/settings/get', { method: 'POST', body: '{}' });
    store.captureFromSettingsSnapshot((await res.json()).preset_revisions);

    assert.equal(store.get('koboldhorde', 'Classic'), 1);

    const saved = await savePresetWithOptimisticLock({
        apiId: 'koboldhorde',
        name: 'Classic',
        preset: { temp: 0.95 },
        existsLocally: true,
        store,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    assert.deepEqual(saved.data, { name: 'Classic', revision: 2 });
    assert.equal(store.get('kobold', 'Classic'), 2);
    assert.equal(store.get('koboldhorde', 'Classic'), 2);

    // Legacy window that loaded before server emitted preset_revisions can still save existing preset
    // without fabricating a guessed expectedRevision, then immediately adopts authoritative revision.
    const legacyStore = createPresetRevisionStore();
    legacyStore.captureFromSettingsSnapshot(undefined);
    const legacySaved = await savePresetWithOptimisticLock({
        apiId: 'kobold',
        name: 'Classic',
        preset: { temp: 1.05 },
        existsLocally: true,
        store: legacyStore,
        fetchFn: stack.routeFetch,
        allowConflictPrompt: false,
    });
    assert.deepEqual(legacySaved.data, { name: 'Classic', revision: 3 });
    assert.equal(legacyStore.get('kobold', 'Classic'), 3);
});
