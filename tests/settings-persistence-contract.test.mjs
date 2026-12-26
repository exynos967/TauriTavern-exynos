import { registerHooks } from 'node:module';
import { installHostIdentity } from './helpers/host-identity.mjs';
import { createByteCommitHandlers } from './helpers/ipc-commit-stub.mjs';
import test from 'node:test';
import assert from 'node:assert/strict';
import {
    advanceSettingsRevisionAfterNativeGlobalWrite,
    applyPersonaSnapshot,
    captureSettingsSaveState,
    createDebouncedGlobalVariablesPersister,
    flushGlobalVariables,
    getCommittedSettingsGlobalVariables,
    isSettingsConflictError,
    mergeGlobalVariablesThreeWay,
    reconcileExternalSettingsWrite,
    reconcileNativeSettingsWrite,
    registerGlobalVariablesFlusher,
    saveSettingsSnapshot,
} from '../src/scripts/tauri/setting/settings-persistence.js';
import {
    SETTINGS_SECTION_KEYS,
    diffDirtySections,
    digestCanonicalJsonValue,
    digestSettingsSections,
    partitionSettingsIntoSections,
} from '../src/scripts/tauri/setting/settings-sections.js';
import {
    exportUserBackupArchive,
    startExportDataArchive,
    startExportUserBackupArchive,
} from '../src/scripts/tauri/ipc/archive-export-ipc.js';
import { createLifecycleFlushService, TAURI_GRACEFUL_EXIT_EVENT } from '../src/tauri/main/services/lifecycle/lifecycle-flush-service.js';

test.beforeEach(t => t.after(installHostIdentity()));

const revision = { token: 'loaded' };
const originalWindow = globalThis.window;

test.afterEach(() => {
    if (originalWindow === undefined) delete globalThis.window;
    else globalThis.window = originalWindow;
});

function installSettingsCommitMock(onFinish) {
    const handlers = createByteCommitHandlers('settings', onFinish);
    globalThis.window = {
        __TAURI_INTERNALS__: {
            invoke: async (command, args, options) => {
                if (Object.prototype.hasOwnProperty.call(handlers, command)) {
                    return handlers[command](args, options);
                }
                throw new Error(`Unexpected IPC command: ${command}`);
            },
        },
    };
}

test('edits made during a save belong to the next snapshot and revision', async () => {
    const settings = { extension_settings: { history: ['before'] } };
    captureSettingsSaveState(settings, revision);
    const next = { token: 'saved' };
    const acknowledgement = Promise.withResolvers();
    const requests = [];
    installSettingsCommitMock(({ metadata, text }) => {
        requests.push({
            body: JSON.parse(text),
            revision: metadata.expectedRevision,
        });
        return requests.length === 1
            ? acknowledgement.promise
            : { tauritavern_settings_revision: next };
    });

    const saving = saveSettingsSnapshot(settings, {});
    settings.extension_settings.history.push('during');
    acknowledgement.resolve({ tauritavern_settings_revision: next });
    await saving;
    await saveSettingsSnapshot(settings, {});

    assert.deepEqual(requests[0].body.extension_settings.history, ['before']);
    assert.deepEqual(requests[1].body.extension_settings.history, ['before', 'during']);
    assert.deepEqual(requests.map(request => request.revision), [revision, next]);
});

test('Persona refreshes preserve pending edits and partial saves retry only failed cards', async () => {
    const settings = { power_user: { personas: { local: 'Before', remote: 'Remote', failed: 'Before' } } };
    captureSettingsSaveState(settings, revision);
    settings.power_user.personas.local = 'Edited';
    settings.power_user.personas.failed = 'Retry';
    applyPersonaSnapshot(settings.power_user, {
        local: { name: 'Before' }, remote: { name: 'Synced' }, failed: { name: 'Before' },
    });
    assert.equal(settings.power_user.personas.local, 'Edited');
    assert.equal(settings.power_user.personas.remote, 'Synced');

    const requests = [];
    installSettingsCommitMock(({ text }) => {
        requests.push(JSON.parse(text));
        if (requests.length === 1) {
            applyPersonaSnapshot(settings.power_user, {
                local: { name: 'Edited' }, failed: { name: 'Before' }, arrived: { name: 'New' },
            });
            return { tauritavern_settings_revision: revision, persona_errors: { failed: 'Unavailable' } };
        }
        return { tauritavern_settings_revision: revision };
    });
    const result = await saveSettingsSnapshot(settings, {});
    assert.equal(result.personaErrors.failed, 'Unavailable');
    await saveSettingsSnapshot(settings, {});
    assert.deepEqual(requests[0].power_user.personas, { local: 'Edited', failed: 'Retry' });
    assert.deepEqual(requests[1].power_user.personas, { failed: 'Retry' });
    applyPersonaSnapshot(settings.power_user, {});
    assert.deepEqual(settings.power_user.personas, {});
});

test('409 conflict command errors map to SettingsConflictError', async () => {
    const settings = { extension_settings: {} };
    captureSettingsSaveState(settings, revision);
    installSettingsCommitMock(() => {
        throw { Conflict: 'Settings changed on disk' };
    });
    await assert.rejects(
        () => saveSettingsSnapshot(settings, {}),
        error => isSettingsConflictError(error) && /Settings changed on disk/.test(error.message),
    );
});

test('advanceSettingsRevisionAfterNativeGlobalWrite advances revision via CAS and rejects stale transitions', async () => {
    const rev0 = { hash_algorithm: 'sha256', settings_hash: 'hash-0' };
    const rev1 = { hash_algorithm: 'sha256', settings_hash: 'hash-1' };
    const revExternal = { hash_algorithm: 'sha256', settings_hash: 'hash-external' };
    const rev2 = { hash_algorithm: 'sha256', settings_hash: 'hash-2' };
    const settings = { extension_settings: { variables: { global: { score: 1 } } } };
    captureSettingsSaveState(settings, rev0);

    // Mismatched previous (e.g. external disk mutation) must NOT advance cached revision.
    assert.equal(
        advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revExternal, current: rev1 }).applied,
        false,
    );
    // Matching previous advances cached revision atomically.
    assert.equal(
        advanceSettingsRevisionAfterNativeGlobalWrite({ previous: rev0, current: rev1 }, { score: 2 }).applied,
        true,
    );
    // Replaying the old transition after advancing must be rejected.
    assert.equal(
        advanceSettingsRevisionAfterNativeGlobalWrite({ previous: rev0, current: rev2 }).applied,
        false,
    );

    const seenRevisions = [];
    installSettingsCommitMock(({ metadata }) => {
        seenRevisions.push(metadata.expectedRevision);
        return { tauritavern_settings_revision: rev2 };
    });
    await saveSettingsSnapshot(settings, {});
    assert.deepEqual(seenRevisions, [rev1]);
});

test('out-of-order native global write (B->C) converges after late JS settings save (A->B) without false 409', async () => {
    const revA = { hash_algorithm: 'sha256', settings_hash: 'hash-a' };
    const revB = { hash_algorithm: 'sha256', settings_hash: 'hash-b' };
    const revC = { hash_algorithm: 'sha256', settings_hash: 'hash-c' };
    const revD = { hash_algorithm: 'sha256', settings_hash: 'hash-d' };
    const revExt = { hash_algorithm: 'sha256', settings_hash: 'hash-ext' };
    const settings = { extension_settings: { variables: { global: { a: 0, b: 1 } } } };
    captureSettingsSaveState(settings, revA);

    const firstAck = Promise.withResolvers();
    const seenRevisions = [];
    installSettingsCommitMock(({ metadata }) => {
        seenRevisions.push(metadata.expectedRevision);
        return seenRevisions.length === 1
            ? firstAck.promise
            : { tauritavern_settings_revision: revD };
    });

    // 1. JS save A -> B is in flight (e.g. awaiting persona writes).
    const firstSave = saveSettingsSnapshot(settings, {});
    // 2. Native Rust global write B -> C returns before A -> B settles, carrying C's globals.
    const buffered = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revB, current: revC }, { a: 1, b: 1 });
    assert.equal(buffered.applied, false);
    // Unrelated external transition must never disrupt the A -> B -> C chain.
    assert.equal(
        advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revExt, current: revD }, { ext: 9 }).applied,
        false,
    );
    // 3. Late JS save A -> B settles and drains buffered B -> C (including C's global baseline).
    firstAck.resolve({ tauritavern_settings_revision: revB });
    const firstResult = await firstSave;
    assert.deepEqual(firstResult.drainedGlobalVariables, {
        previousCommittedGlobals: { a: 0, b: 1 },
        authoritativeGlobals: { a: 1, b: 1 },
    });

    // 4. Subsequent JS save carries revC (NOT stale revB) and committed baseline reflects C.
    assert.deepEqual(getCommittedSettingsGlobalVariables(), { a: 1, b: 1 });
    await saveSettingsSnapshot(settings, {});
    assert.deepEqual(seenRevisions, [revA, revC]);
});

test('R11-01/02/03: uncommitted JS save is not treated as baseline, out-of-order native writes do not resurrect deleted keys, and 3-way merge preserves nested disjoint keys', async () => {
    const revA = { hash_algorithm: 'sha256', settings_hash: 'r11-a' };
    const revB = { hash_algorithm: 'sha256', settings_hash: 'r11-b' };
    const revC = { hash_algorithm: 'sha256', settings_hash: 'r11-c' };

    // R11-01: In-flight JS save with { b: 1 } fails with 409 after native write A -> B ({ a: 1 }) wins.
    captureSettingsSaveState({ extension_settings: { variables: { global: {} } } }, revA);
    const conflictGate = Promise.withResolvers();
    installSettingsCommitMock(() => conflictGate.promise);
    const losingSave = saveSettingsSnapshot({ extension_settings: { variables: { global: { b: 1 } } }, power_user: {} }, {});
    const nativeWin = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revA, current: revB }, { a: 1 });
    assert.equal(nativeWin.applied, true);
    assert.deepEqual(nativeWin.previousCommittedGlobals, {});
    assert.deepEqual(nativeWin.authoritativeGlobals, { a: 1 });
    const mergedR1101 = mergeGlobalVariablesThreeWay(nativeWin.previousCommittedGlobals, { b: 1 }, nativeWin.authoritativeGlobals);
    assert.deepEqual(mergedR1101.value, { a: 1, b: 1 });
    assert.equal(mergedR1101.hasLocalDivergence, true);
    conflictGate.reject({ Conflict: 'Stale revision' });
    await assert.rejects(() => losingSave, isSettingsConflictError);
    assert.deepEqual(getCommittedSettingsGlobalVariables(), { a: 1 });

    // R11-02: Two native writes out-of-order (B -> C deletes `a`, adds `b:1` arrives before A -> B `{ a: 1 }`).
    captureSettingsSaveState({ extension_settings: { variables: { global: {} } } }, revA);
    const earlyBC = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revB, current: revC }, { b: 1 });
    assert.equal(earlyBC.applied, false);
    const lateAB = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revA, current: revB }, { a: 1 });
    assert.equal(lateAB.applied, true);
    assert.deepEqual(lateAB.previousCommittedGlobals, {});
    assert.deepEqual(lateAB.authoritativeGlobals, { b: 1 });
    const mergedR1102 = mergeGlobalVariablesThreeWay(lateAB.previousCommittedGlobals, {}, lateAB.authoritativeGlobals);
    assert.deepEqual(mergedR1102.value, { b: 1 });
    assert.equal(mergedR1102.hasLocalDivergence, false);

    // R11-03: Recursive 3-way merge preserves disjoint nested keys (`hero.hp` vs `hero.mp`).
    const mergedNested = mergeGlobalVariablesThreeWay(
        { hero: { hp: 1, mp: 1 } },
        { hero: { hp: 1, mp: 2 } },
        { hero: { hp: 2, mp: 1 } },
    );
    assert.deepEqual(mergedNested.value, { hero: { hp: 2, mp: 2 } });
    assert.equal(mergedNested.hasLocalDivergence, true);
});

test('R12-01/R12-03/R13-02: synchronous drained merge defeats microtask interleaving and both 409/native orderings recover cleanly', async () => {
    const revA = { hash_algorithm: 'sha256', settings_hash: 'r12-a' };
    const revB = { hash_algorithm: 'sha256', settings_hash: 'r12-b' };
    const revC = { hash_algorithm: 'sha256', settings_hash: 'r12-c' };
    const revD = { hash_algorithm: 'sha256', settings_hash: 'r12-d' };

    // R12-01: JS A->B settles draining buffered B->C ({x:1}) synchronously BEFORE a queued microtask
    // delivers native C->D ({x:2}) before `await saveP` resumes in the caller.
    let live = {};
    let interleavedResult = null;
    let microtaskCD;
    captureSettingsSaveState({ extension_settings: { variables: { global: {} } } }, revA);
    const gate = Promise.withResolvers();
    installSettingsCommitMock(() => gate.promise);

    const saveP = saveSettingsSnapshot(
        { extension_settings: { variables: { global: {} } }, power_user: {} },
        {},
        {
            onDrainedGlobalVariables: (base, next) => {
                live = mergeGlobalVariablesThreeWay(base, live, next).value;
                // Schedule C->D on the immediate microtask queue right after revision advances to C,
                // before `saveSettingsSnapshot`'s caller continuation runs.
                microtaskCD = new Promise(resolve => queueMicrotask(() => {
                    const outcomeCD = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revC, current: revD }, { x: 2 });
                    assert.equal(outcomeCD.applied, true);
                    interleavedResult = mergeGlobalVariablesThreeWay(outcomeCD.previousCommittedGlobals, live, outcomeCD.authoritativeGlobals);
                    live = interleavedResult.value;
                    resolve();
                }));
            },
        },
    );
    assert.equal(
        advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revB, current: revC }, { x: 1 }).applied,
        false,
    );
    gate.resolve({ tauritavern_settings_revision: revB });
    await saveP;
    await microtaskCD;
    assert.deepEqual(live, { x: 2 });
    assert.equal(interleavedResult?.hasLocalDivergence, false);
    assert.deepEqual(getCommittedSettingsGlobalVariables(), { x: 2 });

    // R12-03 (native callback before 409): superseded 409 marks error.supersededByNativeWrite = true.
    captureSettingsSaveState({ extension_settings: { variables: { global: {} } } }, revA);
    const conflictGate1 = Promise.withResolvers();
    installSettingsCommitMock(() => conflictGate1.promise);
    const supersededSave = saveSettingsSnapshot({ extension_settings: { variables: { global: { b: 1 } } }, power_user: {} }, {});
    advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revA, current: revB }, { x: 1 });
    conflictGate1.reject({ Conflict: 'Stale revision' });
    await assert.rejects(
        () => supersededSave,
        err => isSettingsConflictError(err) && err.supersededByNativeWrite === true,
    );

    // R13-02 (reverse order: 409 arrives BEFORE native callback A->B):
    // First 409 records unresolved expected revA; when late native A->B arrives, it flags resolvedPriorConflict = true
    // so callers re-schedule unpersisted (including non-global) edits cleanly.
    captureSettingsSaveState({ extension_settings: { variables: { global: {} } } }, revA);
    const conflictGate2 = Promise.withResolvers();
    installSettingsCommitMock(() => conflictGate2.promise);
    const reverseSave = saveSettingsSnapshot({ extension_settings: { variables: { global: {} } }, power_user: {} }, {});
    conflictGate2.reject({ Conflict: 'Stale revision' });
    await assert.rejects(
        () => reverseSave,
        err => isSettingsConflictError(err) && err.supersededByNativeWrite === false,
    );
    const lateNative = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revA, current: revB }, { x: 1 });
    assert.equal(lateNative.applied, true);
    assert.equal(lateNative.resolvedPriorConflict, true);
    // Subsequent transitions do not re-trigger resolvedPriorConflict.
    const nextNative = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: revB, current: revC }, { x: 2 });
    assert.equal(nextNative.applied, true);
    assert.equal(nextNative.resolvedPriorConflict, false);
});

test('P1-R3-08: advanceSettingsRevisionAfterNativeGlobalWrite(transition, null) advances revision cleanly after rebindGlobalWorldbooks without 409', async () => {
    const rev0 = { hash_algorithm: 'sha256', settings_hash: 'wb-rev-0' };
    const rev1 = { hash_algorithm: 'sha256', settings_hash: 'wb-rev-1' };
    const rev2 = { hash_algorithm: 'sha256', settings_hash: 'wb-rev-2' };
    const rev3 = { hash_algorithm: 'sha256', settings_hash: 'wb-rev-3' };

    const settings = {
        extension_settings: { variables: { global: { keepMe: 42 } } },
        world_info_settings: { world_info: { globalSelect: ['BookA'] } },
    };
    captureSettingsSaveState(settings, rev0);

    // Global hook is registered for non-circular host wiring in bootstrap.js.
    assert.equal(
        /** @type {any} */ (globalThis).__tauritavernSettingsPersistence?.advanceSettingsRevisionAfterNativeGlobalWrite,
        advanceSettingsRevisionAfterNativeGlobalWrite,
    );

    // 1. Native rebindGlobalWorldbooks([]) advances settings revision with reconciledGlobals = null.
    const rebindOutcome = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: rev0, current: rev1 }, null);
    assert.equal(rebindOutcome.applied, true);
    assert.equal(rebindOutcome.authoritativeGlobals, null);
    assert.deepEqual(getCommittedSettingsGlobalVariables(), { keepMe: 42 });

    // No-op transition with null globals also leaves committed globals intact and does not report spurious globals.
    const noopOutcome = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: rev1, current: rev1 }, null);
    assert.equal(noopOutcome.applied, true);
    assert.equal(noopOutcome.authoritativeGlobals, null);
    assert.deepEqual(getCommittedSettingsGlobalVariables(), { keepMe: 42 });

    // 2. Subsequent JS saveSettingsSnapshot carries rev1 (NOT stale rev0) and succeeds without 409!
    const seenRevisions = [];
    const firstSaveGate = Promise.withResolvers();
    installSettingsCommitMock(({ metadata }) => {
        seenRevisions.push(metadata.expectedRevision);
        return seenRevisions.length === 1
            ? firstSaveGate.promise
            : { tauritavern_settings_revision: rev3 };
    });

    settings.world_info_settings.world_info.globalSelect = [];
    const inFlightSave = saveSettingsSnapshot(settings, {});
    // 3. Out-of-order native rebind (rev2 -> rev3) with null globals buffers while JS save (rev1 -> rev2) is in flight.
    const bufferedRebind = advanceSettingsRevisionAfterNativeGlobalWrite({ previous: rev2, current: rev3 }, null);
    assert.equal(bufferedRebind.applied, false);

    firstSaveGate.resolve({ tauritavern_settings_revision: rev2 });
    const firstSaveResult = await inFlightSave;
    assert.equal(firstSaveResult.drainedGlobalVariables, null);
    assert.deepEqual(getCommittedSettingsGlobalVariables(), { keepMe: 42 });

    // Next JS save carries drained rev3 without 409!
    await saveSettingsSnapshot(settings, {});
    assert.deepEqual(seenRevisions, [rev1, rev3]);
});

function createSectionedHostMock(initialSectionHashes) {
    const serverHashes = { ...initialSectionHashes };
    const sectionRequests = [];
    const chunkedRequests = [];
    const handlers = createByteCommitHandlers('settings', ({ metadata, text }) => {
        chunkedRequests.push({ metadata, body: JSON.parse(text) });
        return {
            result: 'ok',
            tauritavern_settings_revision: {
                hash_algorithm: 'tt-user-settings-sections-sha256-v2',
                settings_hash: `chunked-${chunkedRequests.length}`,
                section_hashes: { ...serverHashes },
            },
        };
    });
    let seq = 0;

    return {
        serverHashes,
        sectionRequests,
        chunkedRequests,
        install({ rejectUnsupported = false } = {}) {
            globalThis.window = {
                __TAURI_INTERNALS__: {
                    invoke: async (command, args, options) => {
                        if (command === 'commit_settings_sections') {
                            if (rejectUnsupported) {
                                throw new Error('Unexpected IPC command: commit_settings_sections');
                            }
                            const req = args.request;
                            sectionRequests.push(structuredClone(req));
                            if (!req.expectedSectionHashes || typeof req.expectedSectionHashes !== 'object') {
                                throw { BadRequest: 'expectedSectionHashes is required' };
                            }
                            for (const sectionName of Object.keys(req.sections || {})) {
                                const expected = req.expectedSectionHashes[sectionName];
                                if (typeof expected !== 'string' || !expected.trim()) {
                                    throw {
                                        BadRequest: `Missing expectedSectionHashes for '${sectionName}'`,
                                    };
                                }
                                if (expected !== serverHashes[sectionName]) {
                                    throw {
                                        Conflict: `Settings section '${sectionName}' changed since it was loaded`,
                                    };
                                }
                            }
                            seq += 1;
                            for (const sectionName of Object.keys(req.sections || {})) {
                                serverHashes[sectionName] = `${sectionName}-hash-${seq}`;
                            }
                            return {
                                result: 'ok',
                                tauritavern_settings_revision: {
                                    hash_algorithm: 'tt-user-settings-sections-sha256-v2',
                                    settings_hash: `composite-${seq}`,
                                    section_hashes: { ...serverHashes },
                                },
                                persona_errors: {},
                            };
                        }
                        if (Object.prototype.hasOwnProperty.call(handlers, command)) {
                            return handlers[command](args, options);
                        }
                        throw new Error(`Unexpected IPC command: ${command}`);
                    },
                },
            };
        },
    };
}

test('C2: partitionSettingsIntoSections mirrors settings_fields.rs and strips personas & variables.global without mutating input', () => {
    const input = {
        background: 'forest.png',
        main_api: 'openai',
        username: 'Hero',
        firstRun: false,
        customRoot: 'keep-in-core',
        power_user: {
            theme: 'Midnight',
            instruct: { preset: 'ChatML' },
            default_persona: 'alice.png',
            movingUI: true,
            personas: { 'alice.png': 'Alice' },
            persona_descriptions: { 'alice.png': { description: 'Desc' } },
            unknownPowerUserKey: 42,
        },
        accountStorage: {
            Characters_PerPage: 25,
            customStorageKey: 'stay-core',
        },
        extension_settings: {
            connectionManager: {
                selectedProfile: 'prof-1',
                profiles: [{ id: 'prof-1' }],
            },
            variables: {
                global: { gold: 500 },
                customMeta: true,
            },
            otherExt: { enabled: true },
        },
    };
    const snapshotBefore = JSON.stringify(input);
    const sections = partitionSettingsIntoSections(input);

    assert.equal(JSON.stringify(input), snapshotBefore, 'input payload must never be mutated');
    assert.deepEqual(Object.keys(sections), [...SETTINGS_SECTION_KEYS]);
    assert.deepEqual(sections.appearance, {
        background: 'forest.png',
        power_user: { theme: 'Midnight' },
    });
    assert.deepEqual(sections.presets, {
        main_api: 'openai',
        power_user: { instruct: { preset: 'ChatML' } },
        extension_settings: { connectionManager: { selectedProfile: 'prof-1' } },
    });
    assert.deepEqual(sections.persona_state, {
        username: 'Hero',
        power_user: { default_persona: 'alice.png' },
    });
    assert.deepEqual(sections.layout, {
        firstRun: false,
        power_user: { movingUI: true },
        accountStorage: { Characters_PerPage: 25 },
    });
    assert.deepEqual(sections.core, {
        customRoot: 'keep-in-core',
        power_user: { unknownPowerUserKey: 42 },
        accountStorage: { customStorageKey: 'stay-core' },
        extension_settings: {
            connectionManager: { profiles: [{ id: 'prof-1' }] },
            variables: { customMeta: true },
            otherExt: { enabled: true },
        },
    });
    assert.equal(sections.core.extension_settings.variables.global, undefined);
    assert.equal(sections.core.power_user.personas, undefined);
    assert.equal(sections.core.power_user.persona_descriptions, undefined);

    const { dirtyKeys } = diffDirtySections(sections, digestSettingsSections(sections));
    assert.deepEqual(dirtyKeys, []);
});

test('C2: editing a single appearance field sends ONLY appearance, unchanged save is 0-IPC no-op, concurrent layout never conflicts, and stale appearance yields 409', async () => {
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    const settings = {
        firstRun: false,
        main_api: 'openai',
        power_user: { theme: 'Default', movingUI: false, personas: {}, persona_descriptions: {} },
        extension_settings: { variables: { global: { score: 1 } }, custom: 'v1' },
    };
    captureSettingsSaveState(settings, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'composite-0',
        section_hashes: initialHashes,
    });

    const host = createSectionedHostMock(initialHashes);
    host.install();

    // 1. Unchanged save short-circuits cleanly with 0 IPC calls!
    const noopResult = await saveSettingsSnapshot(settings, {});
    assert.deepEqual(noopResult.personaErrors, {});
    assert.equal(host.sectionRequests.length, 0);
    assert.equal(host.chunkedRequests.length, 0);

    // 2. Editing ONLY variables.global does NOT dirty core (global vars are decoupled!).
    settings.extension_settings.variables.global.score = 99;
    await saveSettingsSnapshot(settings, {});
    assert.equal(host.sectionRequests.length, 0);

    // 3. Simulate a concurrent `layout` write on the server from another window.
    host.serverHashes.layout = 'lay-concurrent-99';

    // 4. Editing a single `appearance` field sends ONLY `sections: { appearance }` and succeeds despite concurrent layout change!
    settings.power_user.theme = 'Aurora';
    await saveSettingsSnapshot(settings, {});
    assert.equal(host.sectionRequests.length, 1);
    assert.deepEqual(Object.keys(host.sectionRequests[0].sections), ['appearance']);
    assert.deepEqual(host.sectionRequests[0].sections.appearance, { power_user: { theme: 'Aurora' } });
    assert.deepEqual(host.sectionRequests[0].expectedSectionHashes, { appearance: 'app-0' });
    assert.equal(host.sectionRequests[0].personaUpdates, undefined);

    // 5. Immediate repeat save is again a 0-IPC no-op (baseline advanced cleanly!).
    await saveSettingsSnapshot(settings, {});
    assert.equal(host.sectionRequests.length, 1);

    // 6. Stale `appearance` hash on server returns 409 SettingsConflictError and NEVER falls back to chunked commit!
    host.serverHashes.appearance = 'app-external-conflict';
    settings.power_user.theme = 'StaleOverride';
    await assert.rejects(
        () => saveSettingsSnapshot(settings, {}),
        err => isSettingsConflictError(err) && /appearance/.test(err.message),
    );
    assert.equal(host.chunkedRequests.length, 0, '409 Conflict must never fall back to chunked commit');

    // 7. Legacy host stub without `commit_settings_sections` falls back cleanly to chunked commit!
    host.install({ rejectUnsupported: true });
    await saveSettingsSnapshot(settings, {});
    assert.equal(host.chunkedRequests.length, 1);
    assert.equal(host.chunkedRequests[0].body.power_user.theme, 'StaleOverride');

    // Compatibility export stays wired for bootstrap.js.
    assert.equal(typeof reconcileNativeSettingsWrite, 'function');
    assert.equal(
        /** @type {any} */ (globalThis).__tauritavernSettingsPersistence?.reconcileNativeSettingsWrite,
        reconcileNativeSettingsWrite,
    );
});

test('C2: liveVariables.global routes mutations through debounced chat_state_handle:patch_global_variables instead of full settings save', async () => {
    // Part A: Direct persister unit test (coalescing + in-flight trailing flush + non-Tauri fallback).
    const ipcCalls = [];
    let fallbackCount = 0;
    const liveStore = { hp: 10 };
    const serverStore = { hp: 10 };

    // Outside Tauri -> safely invokes fallbackSave.
    delete globalThis.window;
    const outsidePersister = createDebouncedGlobalVariablesPersister({
        getVariables: () => liveStore,
        fallbackSave: () => { fallbackCount += 1; },
        delayMs: 5,
    });
    outsidePersister.recordSet('hp', 11);
    assert.equal(fallbackCount, 1);

    // Inside Tauri -> coalesces rapid key-level edits into `chat_state_handle:patch_global_variables`.
    const inFlightGate = Promise.withResolvers();
    globalThis.window = {
        __TAURI_INTERNALS__: {
            invoke: async (command, args) => {
                ipcCalls.push({ command, args: structuredClone(args) });
                if (ipcCalls.length === 1) {
                    await inFlightGate.promise;
                }
                for (const key of args.request.delete ?? []) delete serverStore[key];
                Object.assign(serverStore, args.request.set ?? {});
                return {
                    previous: { hash_algorithm: 'sha256', settings_hash: 'h0' },
                    current: { hash_algorithm: 'sha256', settings_hash: 'h0' },
                    transition: {
                        previous: { hash_algorithm: 'sha256', settings_hash: 'h0' },
                        current: { hash_algorithm: 'sha256', settings_hash: 'h0' },
                    },
                    variables: structuredClone(serverStore),
                };
            },
        },
    };
    const tauriPersister = createDebouncedGlobalVariablesPersister({
        getVariables: () => liveStore,
        fallbackSave: () => { fallbackCount += 1; },
        delayMs: 10,
    });
    liveStore.hp = 20;
    tauriPersister.recordSet('hp', 20);
    liveStore.mp = 5;
    tauriPersister.recordSet('mp', 5);
    const firstFlush = tauriPersister.flush();
    // Mutate again while first flush is in flight -> triggers exactly one trailing delta flush!
    liveStore.mp = 9;
    tauriPersister.recordSet('mp', 9);
    const trailingFlush = tauriPersister.flush();
    inFlightGate.resolve();
    await Promise.all([firstFlush, trailingFlush]);

    assert.equal(fallbackCount, 1, 'Tauri runtime must not call fallback saveSettingsDebounced');
    assert.equal(ipcCalls.length, 2);
    assert.equal(ipcCalls[0].command, 'chat_state_handle');
    assert.deepEqual(ipcCalls[0].args.request, {
        action: 'patch_global_variables',
        set: { hp: 20, mp: 5 },
        delete: [],
    });
    assert.deepEqual(ipcCalls[1].args.request, {
        action: 'patch_global_variables',
        set: { mp: 9 },
        delete: [],
    });

    // Part B: Load real `src/scripts/variables/scopes.js` with stubbed ST browser dependencies
    // and assert `liveVariables.global.set()` / `.del()` dispatch `chat_state_handle:patch_global_variables`
    // without EVER calling `saveSettingsDebounced()`!
    const realScopeCalls = [];
    let settingsSaveCalls = 0;
    let notifyGlobalCalls = 0;
    const sharedExtensionSettings = { variables: { global: { seeded: 'yes' } } };
    const backendGlobals = { seeded: 'yes', concurrentNative: 'untouched' };
    globalThis.__c2ScopesTestState = {
        sharedExtensionSettings,
        onSaveSettings: () => { settingsSaveCalls += 1; },
        onNotifyGlobal: () => { notifyGlobalCalls += 1; },
    };
    globalThis.window = {
        __TAURI_INTERNALS__: {
            invoke: async (command, args) => {
                realScopeCalls.push({ command, args: structuredClone(args) });
                for (const key of args.request.delete ?? []) delete backendGlobals[key];
                Object.assign(backendGlobals, args.request.set ?? {});
                return { variables: structuredClone(backendGlobals) };
            },
        },
    };

    const hook = registerHooks({
        resolve(specifier, context, nextResolve) {
            if (context.parentURL?.includes('/src/scripts/variables/scopes.js')) {
                if (specifier === '../../script.js') return { url: 'tt-mock:script.js', shortCircuit: true };
                if (specifier === '../extensions.js') return { url: 'tt-mock:extensions.js', shortCircuit: true };
                if (specifier === '../utils.js') return { url: 'tt-mock:utils.js', shortCircuit: true };
            }
            return nextResolve(specifier, context);
        },
        load(url, context, nextLoad) {
            if (url === 'tt-mock:script.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        export const chat_metadata = { variables: {} };
                        export const notifyLocalVariablesMutated = () => {};
                        export const notifyGlobalVariablesMutated = () => globalThis.__c2ScopesTestState.onNotifyGlobal();
                        export const saveSettingsDebounced = () => globalThis.__c2ScopesTestState.onSaveSettings();
                    `,
                };
            }
            if (url === 'tt-mock:extensions.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        export const extension_settings = globalThis.__c2ScopesTestState.sharedExtensionSettings;
                        export const saveMetadataDebounced = () => {};
                    `,
                };
            }
            if (url === 'tt-mock:utils.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: 'export const convertValueType = (v) => v;',
                };
            }
            return nextLoad(url, context);
        },
    });
    try {
        const { liveVariables } = await import(`../src/scripts/variables/scopes.js?c2test=${Date.now()}`);
        liveVariables.global.set('quest.stage', 'cleared');
        liveVariables.global.inc('counter');
        liveVariables.global.del('seeded');
        assert.equal(notifyGlobalCalls, 3);
        assert.equal(settingsSaveCalls, 0, 'liveVariables.global must NOT call saveSettingsDebounced in Tauri');

        // Explicit flush drains immediately without waiting for debounce timer!
        await flushGlobalVariables('test');
        assert.equal(settingsSaveCalls, 0);
        assert.equal(realScopeCalls.length, 1);
        assert.equal(realScopeCalls[0].command, 'chat_state_handle');
        assert.deepEqual(realScopeCalls[0].args.request, {
            action: 'patch_global_variables',
            set: { 'quest.stage': 'cleared', counter: 1 },
            delete: ['seeded'],
        });
        assert.deepEqual(sharedExtensionSettings.variables.global, {
            'quest.stage': 'cleared',
            counter: 1,
            concurrentNative: 'untouched',
        });
    } finally {
        hook.deregister();
        delete globalThis.__c2ScopesTestState;
    }
});

test('C2-R1-01: partial section commit never advances uncommitted section hashes and preserves 409 conflict protection across windows', async () => {
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    const serverSections = {
        appearance: { power_user: { theme: 'Default' } },
        layout: { firstRun: false, power_user: { movingUI: false, sort_order: 'asc' } },
    };
    const host = createSectionedHostMock(initialHashes);
    host.install();

    // Window A loads layout=L0 (`movingUI: false, sort_order: 'asc'`), appearance=A0.
    const windowASettings = {
        firstRun: false,
        power_user: { theme: 'Default', movingUI: false, sort_order: 'asc', personas: {}, persona_descriptions: {} },
        extension_settings: {},
    };
    captureSettingsSaveState(windowASettings, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'composite-0',
        section_hashes: initialHashes,
    });

    // Window B modifies `layout` (`movingUI: true`) and commits on server -> L1!
    serverSections.layout.power_user.movingUI = true;
    host.serverHashes.layout = 'lay-window-b-1';

    // Window A modifies ONLY `appearance` and commits -> succeeds, server returns ALL 5 hashes including `lay-window-b-1`!
    windowASettings.power_user.theme = 'Night';
    await saveSettingsSnapshot(windowASettings, {});
    assert.equal(host.sectionRequests.length, 1);
    assert.deepEqual(Object.keys(host.sectionRequests[0].sections), ['appearance']);
    assert.deepEqual(host.sectionRequests[0].expectedSectionHashes, { appearance: 'app-0' });

    // Even if a native transition carries remote `section_hashes` with `lay-window-b-1`,
    // `applyRevisionFromTransition` must NEVER advance local uncommitted `sectionHashes.layout`!
    advanceSettingsRevisionAfterNativeGlobalWrite({
        previous: { hash_algorithm: 'tt-user-settings-sections-sha256-v2', settings_hash: 'composite-0' },
        current: {
            hash_algorithm: 'tt-user-settings-sections-sha256-v2',
            settings_hash: 'composite-native',
            section_hashes: { ...host.serverHashes },
        },
    }, null);

    // Window A now modifies another `layout` field on top of its stale L0 (`movingUI: false`) and commits:
    // MUST still send `expectedSectionHashes.layout === 'lay-0'` and hit 409 SettingsConflictError!
    windowASettings.power_user.sort_order = 'desc';
    await assert.rejects(
        () => saveSettingsSnapshot(windowASettings, {}),
        err => isSettingsConflictError(err) && /layout/.test(err.message),
    );
    assert.equal(host.sectionRequests.length, 2);
    assert.deepEqual(host.sectionRequests[1].expectedSectionHashes, { layout: 'lay-0' });
    assert.equal(serverSections.layout.power_user.movingUI, true, 'Window B layout edit must remain intact');

    // Window A can still commit another `appearance` edit because `appearance` WAS advanced to its new hash!
    windowASettings.power_user.sort_order = 'asc';
    windowASettings.power_user.theme = 'Sunrise';
    await saveSettingsSnapshot(windowASettings, {});
    assert.equal(host.sectionRequests.length, 3);
    assert.deepEqual(Object.keys(host.sectionRequests[2].sections), ['appearance']);
    assert.equal(host.sectionRequests[2].expectedSectionHashes.appearance, 'appearance-hash-1');
});

test('C2-R1-02 (Settings): incomplete local sectionHashes safely degrades to full CAS commit and mock-tauri-host rejects missing expectedSectionHashes', async () => {
    const partialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        // `layout` intentionally absent!
        persona_state: 'per-0',
        core: 'cor-0',
    };
    const settings = {
        firstRun: false,
        power_user: { theme: 'Default', movingUI: false, personas: {}, persona_descriptions: {} },
        extension_settings: {},
    };
    const loadedRev = {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'composite-0',
        section_hashes: partialHashes,
    };
    captureSettingsSaveState(settings, loadedRev);

    const host = createSectionedHostMock({ ...partialHashes, layout: 'lay-0' });
    host.install();

    // Dirty `layout` (whose hash is missing locally): MUST NOT send `commit_settings_sections`
    // with missing hash; MUST degrade cleanly to chunked `commitSettingsSnapshot` WITH `expectedRevision`!
    settings.power_user.movingUI = true;
    await saveSettingsSnapshot(settings, {});
    assert.equal(host.sectionRequests.length, 0, 'must never invoke commit_settings_sections without expected hash');
    assert.equal(host.chunkedRequests.length, 1, 'must fall back to full CAS commit');
    assert.deepEqual(host.chunkedRequests[0].metadata.expectedRevision, loadedRev);

    // Direct verification of strict `expectedSectionHashes` enforcement in `commit_settings_sections` mock protocol.
    const stored = {
        settings: JSON.stringify({ power_user: { theme: 'Default', movingUI: false }, firstRun: false }),
    };
    let saveCalls = 0;
    const mockHostBackend = {
        json: (url) => {
            assert.equal(url, '/api/settings/get');
            return { ...stored };
        },
        request: (url, body) => {
            assert.equal(url, '/api/settings/save');
            saveCalls += 1;
            stored.settings = body;
            return { status: 200, body: '{}' };
        },
    };
    // Verify protocol module behavior directly through a focused stub import hook for `/lib.js` and `/tauri/...`.
    const protoHook = registerHooks({
        resolve(specifier, context, nextResolve) {
            if (specifier === '/lib.js') return { url: 'tt-proto-mock:lib.js', shortCircuit: true };
            if (specifier.startsWith('/tauri/')) {
                return { url: new URL(`../src${specifier}`, import.meta.url).href, shortCircuit: true };
            }
            return nextResolve(specifier, context);
        },
        load(url, context, nextLoad) {
            if (url === 'tt-proto-mock:lib.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: 'export const sha256 = (s) => `sha:${String(s).length}:${String(s).slice(0, 24)}`;',
                };
            }
            return nextLoad(url, context);
        },
    });
    try {
        const { createSettingsCommits, handleChatStateGlobalVariables } = await import(
            `./helpers/mock-tauri-host/protocols/settings-commit.js?c2r102=${Date.now()}`
        );
        const commits = createSettingsCommits(mockHostBackend);
        assert.throws(
            () => commits.commit_settings_sections({
                request: { sections: { appearance: { power_user: { theme: 'Clobber' } } } },
            }),
            err => Boolean(err?.BadRequest),
        );
        assert.throws(
            () => commits.commit_settings_sections({
                request: {
                    sections: { appearance: { power_user: { theme: 'Clobber' } } },
                    expectedSectionHashes: {},
                },
            }),
            err => Boolean(err?.BadRequest),
        );
        assert.throws(
            () => commits.commit_settings_sections({
                request: {
                    sections: { appearance: { power_user: { theme: 'Clobber' } } },
                    expectedSectionHashes: { appearance: '   ' },
                },
            }),
            err => Boolean(err?.BadRequest),
        );
        assert.equal(saveCalls, 0, 'rejected commit_settings_sections must leave storage untouched');

        // Also verify mock `handleChatStateGlobalVariables` supports literal top-level `patch_global_variables`.
        const patched = handleChatStateGlobalVariables(mockHostBackend, {
            action: 'patch_global_variables',
            set: { 'dot.key': 1, keep: 'ok' },
            delete: [],
        });
        assert.deepEqual(patched.variables, { 'dot.key': 1, keep: 'ok' });
        const patched2 = handleChatStateGlobalVariables(mockHostBackend, {
            action: 'patch_global_variables',
            set: { b: 2 },
            delete: ['dot.key'],
        });
        assert.deepEqual(patched2.variables, { keep: 'ok', b: 2 });
    } finally {
        protoHook.deregister();
    }
});

test('C2-R1-08 (Frontend): debounced key-level patch preserves disjoint native keys in BOTH completion orders and handles dotted names literally', async () => {
    // Order 1: Native write (`b: 2`) commits before frontend debounced patch (`a: 1`, `foo.bar: "x"`).
    {
        const serverGlobals = { init: true };
        const liveGlobals = { init: true };
        globalThis.window = {
            __TAURI_INTERNALS__: {
                invoke: async (_cmd, args) => {
                    for (const k of args.request.delete ?? []) delete serverGlobals[k];
                    Object.assign(serverGlobals, args.request.set ?? {});
                    return { variables: structuredClone(serverGlobals) };
                },
            },
        };
        const persister = createDebouncedGlobalVariablesPersister({
            getVariables: () => liveGlobals,
            delayMs: 20,
        });
        liveGlobals.a = 1;
        liveGlobals['foo.bar'] = 'x';
        persister.recordSet('a', 1);
        persister.recordSet('foo.bar', 'x');
        // Concurrent native write lands on server BEFORE frontend flush executes.
        serverGlobals.b = 2;

        await persister.flush();
        assert.deepEqual(serverGlobals, { init: true, a: 1, 'foo.bar': 'x', b: 2 });
        assert.deepEqual(liveGlobals, { init: true, a: 1, 'foo.bar': 'x', b: 2 });
    }

    // Order 2: Frontend patch (`a: 1`) commits on server FIRST, then native write (`b: 2`) commits
    // on server SECOND AND reconciles into `liveGlobals` BEFORE frontend's delayed IPC response returns!
    {
        const serverGlobals = { init: true };
        const liveGlobals = { init: true };
        const responseGate = Promise.withResolvers();
        globalThis.window = {
            __TAURI_INTERNALS__: {
                invoke: async (_cmd, args) => {
                    for (const k of args.request.delete ?? []) delete serverGlobals[k];
                    Object.assign(serverGlobals, args.request.set ?? {});
                    const snapshotAtCommit = structuredClone(serverGlobals);
                    await responseGate.promise;
                    return { variables: snapshotAtCommit };
                },
            },
        };
        const persister = createDebouncedGlobalVariablesPersister({
            getVariables: () => liveGlobals,
            delayMs: 20,
        });
        liveGlobals.a = 1;
        persister.recordSet('a', 1);
        const flushPromise = persister.flush();

        // Wait a microtask so server committed `{ init: true, a: 1 }` and response is paused on the wire.
        await Promise.resolve();
        // Native write now commits `{ b: 2 }` on server AND updates `liveGlobals.b = 2` in JS first!
        serverGlobals.b = 2;
        liveGlobals.b = 2;

        // Delayed frontend response (`{ init: true, a: 1 }`) now settles: MUST NOT clobber `liveGlobals.b`!
        responseGate.resolve();
        await flushPromise;
        assert.deepEqual(serverGlobals, { init: true, a: 1, b: 2 });
        assert.deepEqual(liveGlobals, { init: true, a: 1, b: 2 });
    }
});

test('C2-R1-09 (Frontend): failed global variable saves retain dirty keys for retry and block exit/backup/export until flushed', async () => {
    const serverGlobals = { old: 'keep' };
    const liveGlobals = { old: 'keep' };
    let shouldFail = true;
    let patchAttempts = 0;
    const firstAttemptGate = Promise.withResolvers();

    globalThis.window = {
        __TAURI_INTERNALS__: {
            invoke: async (_cmd, args) => {
                patchAttempts += 1;
                if (patchAttempts === 1) {
                    await firstAttemptGate.promise;
                }
                if (shouldFail) {
                    throw new Error('SQLite busy');
                }
                for (const k of args.request.delete ?? []) delete serverGlobals[k];
                Object.assign(serverGlobals, args.request.set ?? {});
                return { variables: structuredClone(serverGlobals) };
            },
        },
    };

    const persister = createDebouncedGlobalVariablesPersister({
        getVariables: () => liveGlobals,
        delayMs: 5,
    });
    const unregister = registerGlobalVariablesFlusher(() => persister.flush());

    try {
        // 1. Trigger a set + delete; while attempt #1 is in flight, update `a` to a newer value (`2`)!
        liveGlobals.a = 1;
        delete liveGlobals.old;
        persister.recordSet('a', 1);
        persister.recordDelete('old');
        const failingFlush = persister.flush();
        liveGlobals.a = 2;
        persister.recordSet('a', 2);

        firstAttemptGate.resolve();
        await assert.rejects(() => failingFlush, /SQLite busy/);

        // Dirty keys MUST be retained AND newer `a = 2` must NOT be overwritten by failed older `a = 1`!
        assert.equal(persister.hasDirty(), true);
        assert.match(String(persister.getLastError()), /SQLite busy/);

        // 2. Lifecycle exit handler MUST block window destruction while global variables fail to flush!
        let exitHandler = null;
        let windowDestroyed = false;
        const fakeWindow = { addEventListener() {}, removeEventListener() {} };
        const fakeDoc = { addEventListener() {}, removeEventListener() {}, visibilityState: 'visible' };
        const lifecycle = createLifecycleFlushService({
            windowObject: /** @type {any} */ (fakeWindow),
            documentObject: /** @type {any} */ (fakeDoc),
            listen: async (event, handler) => {
                if (event === TAURI_GRACEFUL_EXIT_EVENT) exitHandler = handler;
                return () => {};
            },
            getCurrentWindow: () => ({
                destroy: async () => { windowDestroyed = true; },
            }),
            logger: { error() {} },
        });
        lifecycle.register('global-variables', reason => flushGlobalVariables(reason), { priority: -110 });
        lifecycle.install();
        await Promise.resolve();
        assert.equal(typeof exitHandler, 'function');

        await exitHandler();
        assert.equal(windowDestroyed, false, 'failing global-variable flush must keep app open on exit');

        // 3. `exportUserBackupArchive`, `startExportUserBackupArchive`, and `startExportDataArchive` MUST block while flush fails!
        const invokedArchiveCommands = [];
        const mockArchiveInvoke = async (command) => {
            invokedArchiveCommands.push(command);
            if (command === 'start_export_data_archive') return 'job-1';
            if (command === 'start_export_user_backup_archive') {
                return { job_id: 'user-backup-job-1', includes_secrets: true };
            }
            return { delivered: true, includes_secrets: false };
        };

        await assert.rejects(() => exportUserBackupArchive('default-user', mockArchiveInvoke), /SQLite busy/);
        await assert.rejects(() => startExportUserBackupArchive('default-user', mockArchiveInvoke), /SQLite busy/);
        await assert.rejects(() => startExportDataArchive(mockArchiveInvoke), /SQLite busy/);
        assert.deepEqual(invokedArchiveCommands, [], 'backup/export IPC must NOT run when flush fails');

        // 4. Once persistence recovers, backup/export/exit drain retained dirty keys (`a: 2`, delete `old`) cleanly!
        shouldFail = false;
        const backupOk = await exportUserBackupArchive('default-user', mockArchiveInvoke);
        assert.deepEqual(backupOk, { ok: true, delivered: true, includes_secrets: false });
        assert.deepEqual(serverGlobals, { a: 2 });
        assert.equal(persister.hasDirty(), false);
        assert.deepEqual(invokedArchiveCommands, ['export_user_backup_archive']);

        // Direct archive export also drains newly added dirty global variables before invoking `start_export_data_archive`!
        liveGlobals.exportedKey = 'ready';
        persister.recordSet('exportedKey', 'ready');
        const exportJobId = await startExportDataArchive(mockArchiveInvoke);
        assert.equal(exportJobId, 'job-1');
        assert.deepEqual(serverGlobals, { a: 2, exportedKey: 'ready' });
        assert.equal(persister.hasDirty(), false);
        assert.deepEqual(invokedArchiveCommands, ['export_user_backup_archive', 'start_export_data_archive']);

        // Job-based user backup export also drains newly added dirty global variables before invoking `start_export_user_backup_archive`!
        liveGlobals.userBackupJobKey = 'flushed';
        persister.recordSet('userBackupJobKey', 'flushed');
        const userBackupJob = await startExportUserBackupArchive('default-user', mockArchiveInvoke);
        assert.deepEqual(userBackupJob, { job_id: 'user-backup-job-1', includes_secrets: true });
        assert.deepEqual(serverGlobals, { a: 2, exportedKey: 'ready', userBackupJobKey: 'flushed' });
        assert.equal(persister.hasDirty(), false);
        assert.deepEqual(
            invokedArchiveCommands,
            ['export_user_backup_archive', 'start_export_data_archive', 'start_export_user_backup_archive'],
        );

        // Now exit succeeds cleanly and destroys window!
        await exitHandler();
        assert.equal(windowDestroyed, true);
        lifecycle.uninstall();
    } finally {
        unregister();
    }
});

test('C2-R2-01 (P1-01/P1-02): missing uncommitted section hash cannot advance composite revision to authorize stale full fallback', async () => {
    const baseSettings = {
        firstRun: false,
        main_api: 'openai',
        power_user: {
            theme: 'Dark',
            movingUI: false,
            sort_order: 'asc',
            personas: {},
            persona_descriptions: {},
            default_persona: '',
        },
        extension_settings: { variables: { global: {} } },
        oai_settings: { temp_openai: 0.7 },
    };

    const serverState = structuredClone(baseSettings);
    const computeSectionHashes = (doc) => {
        const parts = partitionSettingsIntoSections(doc);
        return Object.fromEntries(
            SETTINGS_SECTION_KEYS.map(key => [key, `sha:${JSON.stringify(parts[key])}`]),
        );
    };
    let serverComposite = 'rev-R0';
    let serverHashes = computeSectionHashes(serverState);

    // Step 1: Window A loads composite revision R0, but `layout` hash is missing from section_hashes.
    const partialHashesAtR0 = { ...serverHashes };
    delete partialHashesAtR0.layout;
    captureSettingsSaveState(structuredClone(baseSettings), {
        hash_algorithm: 'sha256',
        settings_hash: serverComposite,
        section_hashes: partialHashesAtR0,
    });

    // Step 2: Window B updates `layout` remotely -> server advances to R1.
    serverState.power_user.movingUI = true;
    serverHashes = computeSectionHashes(serverState);
    serverComposite = 'rev-R1';

    const recordedInvokes = [];
    const byteCommits = createByteCommitHandlers('settings', ({ metadata, text }) => {
        const expectedComposite = metadata?.expectedRevision?.settings_hash;
        if (expectedComposite !== serverComposite) {
            throw { Conflict: `settings revision conflict: expected ${expectedComposite}, current ${serverComposite}` };
        }
        const incoming = JSON.parse(text);
        Object.assign(serverState, incoming);
        serverHashes = computeSectionHashes(serverState);
        serverComposite = 'rev-OVERWRITTEN';
        return {
            tauritavern_settings_revision: {
                hash_algorithm: 'sha256',
                settings_hash: serverComposite,
                section_hashes: { ...serverHashes },
            },
            persona_errors: {},
        };
    });

    globalThis.window = {
        __TAURI_INTERNALS__: {
            invoke: async (command, args, options) => {
                recordedInvokes.push({ command, args: structuredClone(args) });
                if (Object.hasOwn(byteCommits, command)) {
                    return byteCommits[command](args, options);
                }
                if (command === 'commit_settings_sections') {
                    const { sections, expectedSectionHashes } = args.request;
                    for (const [secKey, secBody] of Object.entries(sections)) {
                        if (!expectedSectionHashes?.[secKey]) {
                            throw { BadRequest: `Missing expected hash for ${secKey}` };
                        }
                        if (expectedSectionHashes[secKey] !== serverHashes[secKey]) {
                            throw { Conflict: `Section conflict on ${secKey}` };
                        }
                        if (secKey === 'appearance') {
                            serverState.power_user.theme = secBody.power_user.theme;
                        }
                    }
                    serverHashes = computeSectionHashes(serverState);
                    serverComposite = 'rev-R2';
                    return {
                        tauritavern_settings_revision: {
                            hash_algorithm: 'sha256',
                            settings_hash: serverComposite,
                            section_hashes: { ...serverHashes },
                        },
                        persona_errors: {},
                    };
                }
                throw new Error(`Unexpected command: ${command}`);
            },
        },
    };

    // Step 3: Window A edits ONLY `appearance` -> succeeds incrementally and receives R2 from server.
    const windowADoc = structuredClone(baseSettings);
    windowADoc.power_user.theme = 'Light';
    await saveSettingsSnapshot(windowADoc);
    assert.equal(serverState.power_user.theme, 'Light');
    assert.equal(serverState.power_user.movingUI, true, 'Window B layout edit remains intact');

    // Step 4: Window A edits `layout` (which had no local hash) -> falls back to full commit.
    // Composite revision MUST still be R0 (NOT R2), so full commit MUST fail with 409!
    windowADoc.power_user.sort_order = 'desc';
    await assert.rejects(
        () => saveSettingsSnapshot(windowADoc),
        err => isSettingsConflictError(err),
        'full fallback after missing-hash section commit must hit 409 instead of silently overwriting Window B',
    );
    assert.equal(
        serverState.power_user.movingUI,
        true,
        'Window B layout edit MUST NOT be overwritten by stale Window A full fallback',
    );
    const fullBegin = recordedInvokes.find(
        item => item.command === 'begin_chunked_commit' && item.args?.request?.domain === 'settings',
    );
    assert.ok(fullBegin, 'missing-hash dirty section must fall back to full commit');
    assert.equal(
        fullBegin.args.request.expectedRevision.settings_hash,
        'rev-R0',
        'composite settingsRevision must NOT advance when any uncommitted section hash was unknown',
    );
});

test('C2-R2-03 (P1-06): Tauri invoke unavailable retains dirty keys, blocks flush/backup, and retries cleanly after recovery', async () => {
    const liveGlobals = { old: 'keep' };
    const serverGlobals = { old: 'keep' };
    let fallbackCalled = 0;

    // Simulate real browser/WebView runtime where window exists but __TAURI_INTERNALS__.invoke is unavailable.
    globalThis.window = {};

    const persister = createDebouncedGlobalVariablesPersister({
        getVariables: () => liveGlobals,
        fallbackSave: () => { fallbackCalled += 1; },
        delayMs: 5,
    });
    const unregister = registerGlobalVariablesFlusher(() => persister.flush());
    try {
        liveGlobals.a = 1;
        persister.recordSet('a', 1);
        delete liveGlobals.old;
        persister.recordDelete('old');

        // 1. Flush MUST reject with Tauri invoke unavailable, retain dirty keys, and never silently call fallbackSave.
        await assert.rejects(() => persister.flush(), /Tauri invoke is unavailable/i);
        assert.equal(fallbackCalled, 0, 'production window runtime must never swallow invoke unavailability into fallbackSave');
        assert.equal(persister.hasDirty(), true, 'dirty keys must stay retained when invoke is unavailable');
        assert.match(String(persister.getLastError()), /Tauri invoke is unavailable/i);

        // 2. Backup IPC barrier MUST be blocked while invoke is unavailable.
        const invokedArchiveCommands = [];
        const mockBackupInvoke = async (command) => {
            invokedArchiveCommands.push(command);
            return { delivered: true, includes_secrets: false };
        };
        await assert.rejects(
            () => exportUserBackupArchive('default-user', mockBackupInvoke),
            /Tauri invoke is unavailable/i,
        );
        await assert.rejects(
            () => startExportUserBackupArchive('default-user', mockBackupInvoke),
            /Tauri invoke is unavailable/i,
        );
        assert.deepEqual(invokedArchiveCommands, []);

        // 3. Once __TAURI_INTERNALS__.invoke recovers, retry flushes every retained dirty key!
        globalThis.window = {
            __TAURI_INTERNALS__: {
                invoke: async (command, args) => {
                    assert.equal(command, 'chat_state_handle');
                    assert.equal(args.request.action, 'patch_global_variables');
                    for (const key of args.request.delete ?? []) delete serverGlobals[key];
                    for (const [k, v] of Object.entries(args.request.set ?? {})) {
                        Object.defineProperty(serverGlobals, k, {
                            value: structuredClone(v),
                            writable: true,
                            enumerable: true,
                            configurable: true,
                        });
                    }
                    return { variables: JSON.parse(JSON.stringify(serverGlobals)) };
                },
            },
        };

        const recovered = await exportUserBackupArchive('default-user', mockBackupInvoke);
        assert.deepEqual(recovered, { ok: true, delivered: true, includes_secrets: false });
        assert.equal(persister.hasDirty(), false);
        assert.deepEqual(serverGlobals, { a: 1 });
        assert.deepEqual(invokedArchiveCommands, ['export_user_backup_archive']);
    } finally {
        unregister();
    }
});

test('C2-R2-05 (P1-06): special literal global-variable keys (__proto__, constructor, toString) survive set, retry, reconciliation, delete, and reload without prototype mutation', async () => {
    const liveGlobals = {};
    let persistedSettingsJson = JSON.stringify({ extension_settings: { variables: { global: {} } } });
    const applyLiteralServerPatch = (request) => {
        // Mirror Rust JSON deserialization + BTreeMap literal key patch + JSON re-serialization.
        const wireRequest = JSON.parse(JSON.stringify(request));
        const doc = JSON.parse(persistedSettingsJson);
        const live = doc.extension_settings.variables.global;
        for (const key of wireRequest.delete ?? []) delete live[key];
        for (const [k, v] of Object.entries(wireRequest.set ?? {})) {
            Object.defineProperty(live, k, {
                value: v,
                writable: true,
                enumerable: true,
                configurable: true,
            });
        }
        persistedSettingsJson = JSON.stringify(doc);
        return { variables: JSON.parse(JSON.stringify(live)) };
    };

    let shouldFailOnce = true;
    const rawPayloads = [];
    const transport = async (command, args) => {
        assert.equal(command, 'chat_state_handle');
        assert.equal(Object.getPrototypeOf(args.request.set), Object.prototype, 'patch set must not mutate prototype');
        rawPayloads.push(JSON.stringify(args.request));
        if (shouldFailOnce) {
            shouldFailOnce = false;
            throw new Error('transient disk error');
        }
        return applyLiteralServerPatch(args.request);
    };

    const persister = createDebouncedGlobalVariablesPersister({
        getVariables: () => liveGlobals,
        invokeTransport: transport,
        delayMs: 5,
    });

    // Set special literal keys on live map via defineProperty (matching scopes.js).
    for (const [k, v] of [['__proto__', 'proto-val'], ['constructor', 'ctor-val'], ['toString', 'str-val']]) {
        Object.defineProperty(liveGlobals, k, { value: v, writable: true, enumerable: true, configurable: true });
        persister.recordSet(k, v);
    }

    // 1. Failed flush must retain `__proto__` / `constructor` / `toString` cleanly.
    await assert.rejects(() => persister.flush(), /transient disk error/);
    assert.equal(persister.hasDirty(), true);

    // 2. Retry succeeds, wire JSON preserves own `__proto__`, prototype stays intact, and reconciliation preserves own data properties!
    await persister.flush();
    assert.equal(persister.hasDirty(), false);
    assert.match(rawPayloads[0], /"__proto__":"proto-val"/);
    assert.match(rawPayloads[1], /"__proto__":"proto-val"/);
    assert.equal(Object.getPrototypeOf(liveGlobals), Object.prototype);
    assert.equal(Object.hasOwn(liveGlobals, '__proto__'), true);
    assert.equal(liveGlobals['__proto__'], 'proto-val');
    assert.equal(liveGlobals.constructor, 'ctor-val');
    assert.equal(liveGlobals.toString, 'str-val');

    // Simulate reload from persisted JSON snapshot.
    const reloaded = JSON.parse(persistedSettingsJson).extension_settings.variables.global;
    assert.equal(Object.getPrototypeOf(reloaded), Object.prototype);
    assert.equal(Object.hasOwn(reloaded, '__proto__'), true);
    assert.equal(reloaded['__proto__'], 'proto-val');
    assert.equal(reloaded.constructor, 'ctor-val');
    assert.equal(reloaded.toString, 'str-val');

    // 3. Delete `__proto__` cleanly removes it from server & live map.
    delete liveGlobals['__proto__'];
    persister.recordDelete('__proto__');
    await persister.flush();
    const reloadedAfterDelete = JSON.parse(persistedSettingsJson).extension_settings.variables.global;
    assert.equal(Object.hasOwn(reloadedAfterDelete, '__proto__'), false);
    assert.equal(reloadedAfterDelete.constructor, 'ctor-val');
    assert.equal(Object.hasOwn(liveGlobals, '__proto__'), false);
    assert.equal(Object.getPrototypeOf(liveGlobals), Object.prototype);

    // 4. Verify real `scopes.js` `liveVariables.global` handles `__proto__` / `constructor` / `toString` end-to-end.
    const sharedExtensionSettings = { variables: { global: {} } };
    globalThis.__c2R205ScopesState = { sharedExtensionSettings };
    const scopeWirePayloads = [];
    globalThis.window = {
        __TAURI_INTERNALS__: {
            invoke: async (_command, args) => {
                scopeWirePayloads.push(JSON.stringify(args.request));
                return applyLiteralServerPatch(args.request);
            },
        },
    };
    const hook = registerHooks({
        resolve(specifier, context, nextResolve) {
            if (context.parentURL?.includes('/src/scripts/variables/scopes.js')) {
                if (specifier === '../../script.js') return { url: 'tt-mock-r205:script.js', shortCircuit: true };
                if (specifier === '../extensions.js') return { url: 'tt-mock-r205:extensions.js', shortCircuit: true };
                if (specifier === '../utils.js') return { url: 'tt-mock-r205:utils.js', shortCircuit: true };
            }
            return nextResolve(specifier, context);
        },
        load(url, context, nextLoad) {
            if (url === 'tt-mock-r205:script.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        export const chat_metadata = { variables: {} };
                        export const notifyLocalVariablesMutated = () => {};
                        export const notifyGlobalVariablesMutated = () => {};
                    `,
                };
            }
            if (url === 'tt-mock-r205:extensions.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: `
                        export const extension_settings = globalThis.__c2R205ScopesState.sharedExtensionSettings;
                        export const saveMetadataDebounced = () => {};
                    `,
                };
            }
            if (url === 'tt-mock-r205:utils.js') {
                return {
                    format: 'module',
                    shortCircuit: true,
                    source: 'export const convertValueType = (v) => v;',
                };
            }
            return nextLoad(url, context);
        },
    });
    try {
        const { liveVariables } = await import(`../src/scripts/variables/scopes.js?c2r205=${Date.now()}`);
        assert.equal(liveVariables.global.has('toString'), false, 'inherited prototype properties must not report has()=true');
        assert.equal(liveVariables.global.get('toString'), '', 'inherited prototype properties must not leak through get()');
        liveVariables.global.set('__proto__', 'from-scope');
        assert.equal(liveVariables.global.has('__proto__'), true);
        assert.equal(liveVariables.global.get('__proto__'), 'from-scope');
        assert.equal(Object.getPrototypeOf(sharedExtensionSettings.variables.global), Object.prototype);
        await flushGlobalVariables('c2-r2-05');
        assert.equal(scopeWirePayloads.length, 1);
        assert.match(scopeWirePayloads[0], /"__proto__":"from-scope"/);
        liveVariables.global.del('__proto__');
        assert.equal(liveVariables.global.has('__proto__'), false);
        await flushGlobalVariables('c2-r2-05-del');
        assert.equal(Object.hasOwn(JSON.parse(persistedSettingsJson).extension_settings.variables.global, '__proto__'), false);
    } finally {
        hook.deregister();
        delete globalThis.__c2R205ScopesState;
    }
});

function createLegacyTcBaseline(overrides = {}) {
    return {
        // Deliberately keep legacy keys in a different order than script.js's save payload
        // to prove section dirty-checking is order-insensitive after passthrough restoration.
        kai_settings: { temp: 0.72, rep_pen: 1.15 },
        nai_settings: { model: 'kayra-v1', temperature: 1.35 },
        textgenerationwebui_settings: { type: 'llamacpp', temp: 0.8 },
        horde_settings: { models: ['aphrodite/test'], auto_adjust_response_length: true },
        preset_settings: '',
        preset_settings_novel: 'Carefree',
        amount_gen: 0,
        max_context: 8192,
        api_server: 'http://127.0.0.1:5000/api',
        api_server_textgenerationwebui: 'http://127.0.0.1:5001',
        firstRun: false,
        main_api: 'openai',
        oai_settings: { temp_openai: 1.0, openai_max_context: 128000 },
        power_user: {
            instruct: { enabled: true, preset: 'ChatML' },
            context: { preset: 'Default', story_string: '{{description}}' },
            sysprompt: { enabled: true, name: 'Classic', content: 'Legacy sysprompt' },
            instruct_derived: true,
            context_derived: false,
            context_size_derived: true,
            model_templates_mappings: { llama: 'Llama 3' },
            chat_template_hash: 'sha256:legacy-template',
            single_line: false,
            pin_examples: true,
            strip_examples: false,
            always_force_name2: true,
            max_context_unlocked: true,
            enableZenSliders: true,
            enableLabMode: false,
            theme: 'Dark Lite',
            reasoning: { name: 'Default', auto_parse: false },
            personas: {},
            persona_descriptions: {},
        },
        extension_settings: {
            cfg: { guidance_scale: 1.5, negative_prompt: 'bad' },
            variables: { global: { gold: 10 } },
            customExt: { enabled: false },
        },
        ...overrides,
    };
}

function createChatCompletionOnlyPayload(overrides = {}) {
    return {
        firstRun: false,
        main_api: 'openai',
        power_user: {
            theme: 'Dark Lite',
            reasoning: { name: 'Default', auto_parse: false },
            personas: {},
            persona_descriptions: {},
        },
        extension_settings: {
            variables: { global: { gold: 10 } },
            customExt: { enabled: false },
        },
        oai_settings: { temp_openai: 1.0, openai_max_context: 128000 },
        ...overrides,
    };
}

test('P1-01: legacy TC settings editing only theme triggers ONLY appearance commit, leaves presets/core clean, and never mutates live payload', async () => {
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    const baseline = createLegacyTcBaseline();
    captureSettingsSaveState(baseline, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'composite-0',
        section_hashes: initialHashes,
    });
    // Mutating the originally passed baseline object afterwards must NOT affect captured passthrough state.
    baseline.kai_settings.temp = 999;
    baseline.power_user.instruct.preset = 'MUTATED';
    baseline.extension_settings.cfg.guidance_scale = 999;

    const host = createSectionedHostMock(initialHashes);
    host.install();

    const payload = createChatCompletionOnlyPayload();
    // 1. Unchanged save (even though all retired TC fields are omitted from payload) is a 0-IPC no-op.
    await saveSettingsSnapshot(payload, {});
    assert.equal(host.sectionRequests.length, 0);
    assert.equal(host.chunkedRequests.length, 0);

    // 2. Edit ONLY theme -> ONLY `appearance` section is dirty and committed; `presets` & `core` stay untouched.
    payload.power_user.theme = 'Aurora';
    const payloadBeforeSave = JSON.stringify(payload);
    await saveSettingsSnapshot(payload, {});

    assert.equal(JSON.stringify(payload), payloadBeforeSave, 'live payload and power_user/extension_settings must not be mutated');
    assert.equal(Object.hasOwn(payload, 'kai_settings'), false);
    assert.equal(Object.hasOwn(payload.power_user, 'instruct'), false);
    assert.equal(Object.hasOwn(payload.extension_settings, 'cfg'), false);

    assert.equal(host.sectionRequests.length, 1);
    assert.deepEqual(Object.keys(host.sectionRequests[0].sections), ['appearance']);
    assert.deepEqual(host.sectionRequests[0].sections.appearance, {
        power_user: {
            theme: 'Aurora',
            enableZenSliders: true,
            enableLabMode: false,
        },
    });
    assert.equal(host.sectionRequests[0].sections.presets, undefined);
    assert.equal(host.sectionRequests[0].sections.core, undefined);

    // 3. Subsequent unchanged save remains a 0-IPC no-op.
    await saveSettingsSnapshot(payload, {});
    assert.equal(host.sectionRequests.length, 1);
});

test('P1-01: incremental section commits preserve retired root, power_user, and extension_settings.cfg TC fields verbatim', async () => {
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    const baseline = createLegacyTcBaseline();
    captureSettingsSaveState(baseline, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'composite-0',
        section_hashes: initialHashes,
    });

    const host = createSectionedHostMock(initialHashes);
    host.install();

    const payload = createChatCompletionOnlyPayload();
    payload.oai_settings.temp_openai = 0.65;
    payload.extension_settings.customExt.enabled = true;

    await saveSettingsSnapshot(payload, {});
    assert.equal(host.sectionRequests.length, 1);
    assert.deepEqual(Object.keys(host.sectionRequests[0].sections).sort(), ['core', 'presets']);

    const submittedPresets = host.sectionRequests[0].sections.presets;
    assert.deepEqual(submittedPresets.oai_settings, { temp_openai: 0.65, openai_max_context: 128000 });
    assert.deepEqual(submittedPresets.kai_settings, baseline.kai_settings);
    assert.deepEqual(submittedPresets.nai_settings, baseline.nai_settings);
    assert.deepEqual(submittedPresets.textgenerationwebui_settings, baseline.textgenerationwebui_settings);
    assert.deepEqual(submittedPresets.horde_settings, baseline.horde_settings);
    assert.equal(submittedPresets.preset_settings, '');
    assert.equal(submittedPresets.preset_settings_novel, 'Carefree');
    assert.equal(submittedPresets.amount_gen, 0);
    assert.equal(submittedPresets.max_context, 8192);
    assert.deepEqual(submittedPresets.power_user.instruct, baseline.power_user.instruct);
    assert.deepEqual(submittedPresets.power_user.context, baseline.power_user.context);
    assert.deepEqual(submittedPresets.power_user.sysprompt, baseline.power_user.sysprompt);
    assert.deepEqual(submittedPresets.power_user.reasoning, baseline.power_user.reasoning);

    const submittedCore = host.sectionRequests[0].sections.core;
    assert.equal(submittedCore.api_server, baseline.api_server);
    assert.equal(submittedCore.api_server_textgenerationwebui, baseline.api_server_textgenerationwebui);
    assert.equal(submittedCore.power_user.instruct_derived, true);
    assert.equal(submittedCore.power_user.context_derived, false);
    assert.equal(submittedCore.power_user.context_size_derived, true);
    assert.deepEqual(submittedCore.power_user.model_templates_mappings, baseline.power_user.model_templates_mappings);
    assert.equal(submittedCore.power_user.chat_template_hash, baseline.power_user.chat_template_hash);
    assert.equal(submittedCore.power_user.single_line, false);
    assert.equal(submittedCore.power_user.pin_examples, true);
    assert.equal(submittedCore.power_user.strip_examples, false);
    assert.equal(submittedCore.power_user.always_force_name2, true);
    assert.equal(submittedCore.power_user.max_context_unlocked, true);
    assert.deepEqual(submittedCore.extension_settings.cfg, baseline.extension_settings.cfg);
    assert.deepEqual(submittedCore.extension_settings.customExt, { enabled: true });

    // Caller payload remains clean of retired TC fields.
    assert.equal(Object.hasOwn(payload, 'kai_settings'), false);
    assert.equal(Object.hasOwn(payload.power_user, 'instruct'), false);
    assert.equal(Object.hasOwn(payload.power_user, 'single_line'), false);
    assert.equal(Object.hasOwn(payload.extension_settings, 'cfg'), false);
});

test('P1-01: full commit and legacy fallback paths preserve all retired TC fields verbatim', async () => {
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    const baseline = createLegacyTcBaseline();
    captureSettingsSaveState(baseline, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'composite-0',
        section_hashes: initialHashes,
    });

    const host = createSectionedHostMock(initialHashes);
    // 1. Unsupported section commit falls back to full chunked commit.
    host.install({ rejectUnsupported: true });

    const payload = createChatCompletionOnlyPayload();
    payload.oai_settings.temp_openai = 0.55;
    await saveSettingsSnapshot(payload, {});

    assert.equal(host.chunkedRequests.length, 1);
    const fallbackBody = host.chunkedRequests[0].body;
    assert.equal(fallbackBody.oai_settings.temp_openai, 0.55);
    assert.deepEqual(fallbackBody.kai_settings, baseline.kai_settings);
    assert.deepEqual(fallbackBody.nai_settings, baseline.nai_settings);
    assert.deepEqual(fallbackBody.textgenerationwebui_settings, baseline.textgenerationwebui_settings);
    assert.deepEqual(fallbackBody.horde_settings, baseline.horde_settings);
    assert.equal(fallbackBody.preset_settings, '');
    assert.equal(fallbackBody.preset_settings_novel, 'Carefree');
    assert.equal(fallbackBody.amount_gen, 0);
    assert.equal(fallbackBody.max_context, 8192);
    assert.equal(fallbackBody.api_server, baseline.api_server);
    assert.equal(fallbackBody.api_server_textgenerationwebui, baseline.api_server_textgenerationwebui);
    assert.deepEqual(fallbackBody.power_user.instruct, baseline.power_user.instruct);
    assert.deepEqual(fallbackBody.power_user.context, baseline.power_user.context);
    assert.deepEqual(fallbackBody.power_user.sysprompt, baseline.power_user.sysprompt);
    assert.equal(fallbackBody.power_user.always_force_name2, true);
    assert.equal(fallbackBody.power_user.max_context_unlocked, true);
    assert.equal(fallbackBody.power_user.enableZenSliders, true);
    assert.equal(fallbackBody.power_user.enableLabMode, false);
    assert.deepEqual(fallbackBody.extension_settings.cfg, baseline.extension_settings.cfg);

    // 2. Explicit forceFullCommit also preserves retired fields.
    host.install({ rejectUnsupported: false });
    payload.power_user.theme = 'Midnight';
    await saveSettingsSnapshot(payload, {}, { forceFullCommit: true });
    assert.equal(host.sectionRequests.length, 0);
    assert.equal(host.chunkedRequests.length, 2);
    assert.equal(host.chunkedRequests[1].body.power_user.theme, 'Midnight');
    assert.deepEqual(host.chunkedRequests[1].body.kai_settings, baseline.kai_settings);
    assert.deepEqual(host.chunkedRequests[1].body.power_user.instruct, baseline.power_user.instruct);
    assert.deepEqual(host.chunkedRequests[1].body.extension_settings.cfg, baseline.extension_settings.cfg);

    // 3. After full commit updates baseline, subsequent unchanged incremental save is 0-IPC no-op.
    await saveSettingsSnapshot(payload, {});
    assert.equal(host.sectionRequests.length, 0);
});

test('P1-01: fresh user baseline without legacy TC keys never injects retired fields on incremental or full commits', async () => {
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    // First load a legacy baseline to prove reloading a fresh baseline clears prior passthrough state completely.
    captureSettingsSaveState(createLegacyTcBaseline(), {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'legacy-rev',
        section_hashes: initialHashes,
    });

    const freshSettings = createChatCompletionOnlyPayload();
    captureSettingsSaveState(freshSettings, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'fresh-rev-0',
        section_hashes: initialHashes,
    });

    const host = createSectionedHostMock(initialHashes);
    host.install();

    const payload = createChatCompletionOnlyPayload();
    payload.oai_settings.temp_openai = 0.9;
    payload.power_user.theme = 'FreshLight';
    payload.extension_settings.customExt.enabled = true;

    await saveSettingsSnapshot(payload, {});
    assert.equal(host.sectionRequests.length, 1);

    const retiredRootKeys = [
        'kai_settings', 'nai_settings', 'textgenerationwebui_settings', 'horde_settings',
        'preset_settings', 'preset_settings_novel', 'amount_gen', 'max_context',
        'api_server', 'api_server_textgenerationwebui',
    ];
    const retiredPowerUserKeys = [
        'instruct', 'context', 'sysprompt', 'instruct_derived', 'context_derived',
        'context_size_derived', 'model_templates_mappings', 'chat_template_hash',
        'single_line', 'pin_examples', 'strip_examples', 'always_force_name2',
        'max_context_unlocked', 'enableZenSliders', 'enableLabMode',
    ];
    for (const key of retiredRootKeys) {
        assert.equal(Object.hasOwn(host.sectionRequests[0].sections.presets, key), false, `must not inject root key ${key} into presets`);
        assert.equal(Object.hasOwn(host.sectionRequests[0].sections.core, key), false, `must not inject root key ${key} into core`);
    }
    for (const key of retiredPowerUserKeys) {
        assert.equal(Object.hasOwn(host.sectionRequests[0].sections.presets.power_user ?? {}, key), false, `must not inject power_user.${key} into presets`);
        assert.equal(Object.hasOwn(host.sectionRequests[0].sections.appearance.power_user ?? {}, key), false, `must not inject power_user.${key} into appearance`);
        assert.equal(Object.hasOwn(host.sectionRequests[0].sections.core.power_user ?? {}, key), false, `must not inject power_user.${key} into core`);
    }
    assert.equal(Object.hasOwn(host.sectionRequests[0].sections.core.extension_settings, 'cfg'), false);

    // Full commit must likewise never invent retired keys.
    await saveSettingsSnapshot(payload, {}, { forceFullCommit: true });
    assert.equal(host.chunkedRequests.length, 1);
    const fullBody = host.chunkedRequests[0].body;
    for (const key of retiredRootKeys) {
        assert.equal(Object.hasOwn(fullBody, key), false, `must not inject root key ${key} into full commit`);
    }
    for (const key of retiredPowerUserKeys) {
        assert.equal(Object.hasOwn(fullBody.power_user, key), false, `must not inject power_user.${key} into full commit`);
    }
    assert.equal(Object.hasOwn(fullBody.extension_settings, 'cfg'), false);
});

test('P1-01: main_api normalization to openai persists cleanly without being reverted by legacy baseline and tracks refreshed baselines', async () => {
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    const legacyBaseline = createLegacyTcBaseline({ main_api: 'textgenerationwebui' });
    captureSettingsSaveState(legacyBaseline, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'legacy-main-api-0',
        section_hashes: initialHashes,
    });

    const host = createSectionedHostMock(initialHashes);
    host.install();

    // 1. Silent main_api migration saves ONLY `presets` with `main_api: 'openai'` while keeping retired TC fields.
    const migratedPayload = createChatCompletionOnlyPayload({ main_api: 'openai' });
    await saveSettingsSnapshot(migratedPayload, {});
    assert.equal(host.sectionRequests.length, 1);
    assert.deepEqual(Object.keys(host.sectionRequests[0].sections), ['presets']);
    assert.equal(host.sectionRequests[0].sections.presets.main_api, 'openai');
    assert.deepEqual(host.sectionRequests[0].sections.presets.kai_settings, legacyBaseline.kai_settings);
    assert.deepEqual(host.sectionRequests[0].sections.presets.textgenerationwebui_settings, legacyBaseline.textgenerationwebui_settings);
    assert.deepEqual(host.sectionRequests[0].sections.presets.power_user.instruct, legacyBaseline.power_user.instruct);

    // 2. Full commit with omitted `main_api` must still NOT restore legacy `main_api: 'textgenerationwebui'`.
    captureSettingsSaveState(createLegacyTcBaseline({ main_api: 'kobold' }), {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'legacy-kobold-0',
        section_hashes: initialHashes,
    });
    const omittedMainApiPayload = createChatCompletionOnlyPayload();
    delete omittedMainApiPayload.main_api;
    await saveSettingsSnapshot(omittedMainApiPayload, {}, { forceFullCommit: true });
    assert.equal(host.chunkedRequests.length, 1);
    assert.equal(Object.hasOwn(host.chunkedRequests[0].body, 'main_api'), false, 'main_api must never be restored from legacy baseline');
    assert.deepEqual(host.chunkedRequests[0].body.kai_settings, legacyBaseline.kai_settings);

    // 3. Reloading a refreshed authoritative baseline (e.g. after sync) updates the passthrough source
    //    and drops keys that no longer exist in the latest baseline.
    const refreshedBaseline = createLegacyTcBaseline({
        main_api: 'openai',
        kai_settings: { temp: 0.95, synced: true },
        power_user: {
            ...legacyBaseline.power_user,
            instruct: { enabled: false, preset: 'SyncedPreset' },
        },
        extension_settings: {
            variables: { global: { gold: 10 } },
            customExt: { enabled: false },
            // `cfg` removed in refreshed authoritative baseline!
        },
    });
    const refreshedHashes = {
        appearance: 'app-sync-1',
        presets: 'pre-sync-1',
        layout: 'lay-sync-1',
        persona_state: 'per-sync-1',
        core: 'cor-sync-1',
    };
    const refreshedHost = createSectionedHostMock(refreshedHashes);
    refreshedHost.install();
    captureSettingsSaveState(refreshedBaseline, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'synced-rev-1',
        section_hashes: refreshedHashes,
    });

    const postSyncPayload = createChatCompletionOnlyPayload();
    postSyncPayload.oai_settings.temp_openai = 0.88;
    postSyncPayload.extension_settings.customExt.enabled = true;
    await saveSettingsSnapshot(postSyncPayload, {});

    assert.equal(refreshedHost.sectionRequests.length, 1);
    assert.deepEqual(refreshedHost.sectionRequests[0].sections.presets.kai_settings, { temp: 0.95, synced: true });
    assert.deepEqual(refreshedHost.sectionRequests[0].sections.presets.power_user.instruct, { enabled: false, preset: 'SyncedPreset' });
    assert.equal(Object.hasOwn(refreshedHost.sectionRequests[0].sections.core.extension_settings, 'cfg'), false);

    // 4. Explicitly supplying a tracked key (e.g. `enableZenSliders: false`) overrides baseline and updates it after commit.
    postSyncPayload.power_user.enableZenSliders = false;
    await saveSettingsSnapshot(postSyncPayload, {});
    assert.equal(refreshedHost.sectionRequests.length, 2);
    assert.deepEqual(Object.keys(refreshedHost.sectionRequests[1].sections), ['appearance']);
    assert.equal(refreshedHost.sectionRequests[1].sections.appearance.power_user.enableZenSliders, false);
    // Subsequent save omitting `enableZenSliders` retains the newly committed `false` instead of reverting to `true`.
    delete postSyncPayload.power_user.enableZenSliders;
    await saveSettingsSnapshot(postSyncPayload, {});
    assert.equal(refreshedHost.sectionRequests.length, 2, 'newly committed value must stay aligned without spurious diff');
});

test('streaming canonical JSON digest matches JSON.stringify semantics and sectionHint skips untouched sections', async () => {
    // 1. Key-order insensitivity, compact 32-char hex format, and JSON.stringify normalization.
    const d1 = digestCanonicalJsonValue({ b: { y: 2, x: 1 }, a: [1, true, 'hi', null] });
    const d2 = digestCanonicalJsonValue({ a: [1, true, 'hi', null], b: { x: 1, y: 2 } });
    assert.match(d1, /^[0-9a-f]{32}$/);
    assert.equal(d1, d2);

    assert.equal(digestCanonicalJsonValue(-0), digestCanonicalJsonValue(0));
    assert.equal(digestCanonicalJsonValue(NaN), digestCanonicalJsonValue(null));
    assert.equal(digestCanonicalJsonValue(Infinity), digestCanonicalJsonValue(null));
    assert.equal(digestCanonicalJsonValue(-Infinity), digestCanonicalJsonValue(null));
    assert.equal(
        digestCanonicalJsonValue({
            a: undefined,
            fn() {},
            sym: Symbol('s'),
            omittedToJson: { toJSON() { return undefined; } },
            keep: 1,
        }),
        digestCanonicalJsonValue({ keep: 1 }),
    );
    assert.equal(
        digestCanonicalJsonValue([undefined, () => {}, Symbol('s'), { toJSON() { return undefined; } }]),
        digestCanonicalJsonValue([null, null, null, null]),
    );
    assert.equal(
        digestCanonicalJsonValue({
            n: new Number(42),
            s: new String('ok'),
            b: new Boolean(false),
            d: new Date(0),
            custom: { toJSON(k) { return `k:${k}`; } },
        }),
        digestCanonicalJsonValue({
            n: 42,
            s: 'ok',
            b: false,
            d: '1970-01-01T00:00:00.000Z',
            custom: 'k:custom',
        }),
    );

    // 2. Structural non-collision across distinct JSON shapes.
    assert.notEqual(digestCanonicalJsonValue(['a', 'b']), digestCanonicalJsonValue(['a,b']));
    assert.notEqual(digestCanonicalJsonValue(1), digestCanonicalJsonValue('1'));
    assert.notEqual(digestCanonicalJsonValue({ a: 'b:c' }), digestCanonicalJsonValue({ 'a:b': 'c' }));
    assert.notEqual(digestCanonicalJsonValue([]), digestCanonicalJsonValue({}));

    // 3. Shared DAG references succeed; BigInt and circular references throw TypeError.
    const shared = { v: 7 };
    assert.equal(
        digestCanonicalJsonValue({ p: shared, q: shared }),
        digestCanonicalJsonValue({ p: { v: 7 }, q: { v: 7 } }),
    );
    assert.throws(() => digestCanonicalJsonValue(1n), TypeError);
    assert.throws(() => digestCanonicalJsonValue({ n: 1n }), TypeError);
    const circularObj = /** @type {any} */ ({});
    circularObj.self = circularObj;
    assert.throws(() => digestCanonicalJsonValue(circularObj), TypeError);
    const circularArr = /** @type {any[]} */ ([]);
    circularArr.push(circularArr);
    assert.throws(() => digestCanonicalJsonValue(circularArr), TypeError);

    // 4. diffDirtySections with sectionHint skips non-hinted sections and carries forward baseline digests.
    const initialSections = {
        appearance: { power_user: { theme: 'Default' } },
        presets: {},
        layout: {},
        persona_state: {},
        core: { heavy: 'payload' },
    };
    const baselineDigests = digestSettingsSections(initialSections);
    let coreReadCount = 0;
    const trappedSections = {
        appearance: { power_user: { theme: 'Aurora' } },
        presets: {},
        layout: {},
        persona_state: {},
        core: Object.defineProperty({}, 'heavy', {
            enumerable: true,
            get() {
                coreReadCount += 1;
                throw new Error('core must not be read when sectionHint targets appearance');
            },
        }),
    };
    const diff = diffDirtySections(trappedSections, baselineDigests, 'appearance');
    assert.deepEqual(diff.dirtyKeys, ['appearance']);
    assert.equal(diff.nextDigests.core, baselineDigests.core);
    assert.equal(coreReadCount, 0);

    // 5. End-to-end saveSettingsSnapshot with sectionHint never traverses nested core objects.
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    let trapArmed = false;
    const heavyCore = Object.defineProperty({}, 'blob', {
        enumerable: true,
        get() {
            if (trapArmed) throw new Error('core must not be traversed during hinted appearance save');
            return '9mb-core-blob';
        },
    });
    const settings = {
        power_user: { theme: 'Default', personas: {}, persona_descriptions: {} },
        extension_settings: { heavyCore },
    };
    captureSettingsSaveState(settings, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'composite-0',
        section_hashes: initialHashes,
    });
    const host = createSectionedHostMock(initialHashes);
    host.install();

    trapArmed = true;
    settings.power_user.theme = 'Midnight';
    await saveSettingsSnapshot(settings, {}, { sectionHint: 'appearance' });
    assert.equal(host.sectionRequests.length, 1);
    assert.deepEqual(Object.keys(host.sectionRequests[0].sections), ['appearance']);
    // Subsequent clean hinted save is 0-IPC and still never touches core.
    await saveSettingsSnapshot(settings, {}, { sectionHint: 'appearance' });
    assert.equal(host.sectionRequests.length, 1);

    // 6. ECMA-262 brand checks (cross-realm boxed primitives, Object.create(Number.prototype), Proxy,
    //    sparse arrays, null-prototype objects, NUL chars & surrogate pairs) and fail-safe sectionHint.
    const vm = await import('node:vm');
    assert.equal(
        digestCanonicalJsonValue(vm.runInNewContext('new Number(42)')),
        digestCanonicalJsonValue(42),
    );
    assert.equal(
        digestCanonicalJsonValue(vm.runInNewContext('new Boolean(true)')),
        digestCanonicalJsonValue(true),
    );
    assert.equal(
        digestCanonicalJsonValue(vm.runInNewContext('new String("hi")')),
        digestCanonicalJsonValue('hi'),
    );
    assert.equal(
        digestCanonicalJsonValue(Object.create(Number.prototype)),
        digestCanonicalJsonValue({}),
    );
    assert.equal(
        digestCanonicalJsonValue(new Proxy(new Number(42), {})),
        digestCanonicalJsonValue({}),
    );
    const sparse = [];
    sparse[2] = 'x';
    assert.equal(digestCanonicalJsonValue(sparse), digestCanonicalJsonValue([null, null, 'x']));
    assert.equal(
        digestCanonicalJsonValue(Object.assign(Object.create(null), { b: 2, a: 1 })),
        digestCanonicalJsonValue({ a: 1, b: 2 }),
    );
    assert.notEqual(
        digestCanonicalJsonValue('a\u0000b'),
        digestCanonicalJsonValue('ab'),
    );
    assert.equal(
        digestCanonicalJsonValue('😀'),
        digestCanonicalJsonValue('\uD83D\uDE00'),
    );
    // Multi-element sectionHint containing an invalid key falls back to full scan instead of dropping it.
    const invalidHintDiff = diffDirtySections(
        { ...initialSections, presets: { main_api: 'claude' } },
        baselineDigests,
        ['appearance', 'presest'],
    );
    assert.deepEqual(invalidHintDiff.dirtyKeys, ['presets']);
});

test('P1-1 & P1-2: partial in-flight commit never resurrects invalidated baselines and section_hashes-less external writes clear stale sectionHashes', async () => {
    const initialHashes = {
        appearance: 'app-0',
        presets: 'pre-0',
        layout: 'lay-0',
        persona_state: 'per-0',
        core: 'cor-0',
    };
    const settings = {
        power_user: { theme: 'Default', personas: {}, persona_descriptions: {} },
        extension_settings: { flag: 'v1' },
    };
    captureSettingsSaveState(settings, {
        hash_algorithm: 'tt-user-settings-sections-sha256-v2',
        settings_hash: 'rev-0',
        section_hashes: initialHashes,
    });

    // 1. P1-1: While a partial `appearance` save is in-flight, an external write without
    //    `persistedSettings` invalidates `sectionBaselineDigests`. Completing the partial
    //    commit must NOT resurrect stale pre-external digests for uncommitted `core`.
    const inflight = Promise.withResolvers();
    let sectionCalls = 0;
    const seenDirtyKeySets = [];
    globalThis.window = /** @type {any} */ ({
        __TAURI_INTERNALS__: {
            invoke: async (cmd, args) => {
                if (cmd === 'commit_settings_sections') {
                    sectionCalls += 1;
                    seenDirtyKeySets.push(Object.keys(args.request.sections).sort());
                    if (sectionCalls === 1) {
                        await inflight.promise;
                        return {
                            tauritavern_settings_revision: {
                                hash_algorithm: 'tt-user-settings-sections-sha256-v2',
                                settings_hash: 'rev-1',
                                section_hashes: { ...initialHashes, appearance: 'app-1', core: 'cor-ext' },
                            },
                            persona_errors: {},
                        };
                    }
                    return {
                        tauritavern_settings_revision: {
                            hash_algorithm: 'tt-user-settings-sections-sha256-v2',
                            settings_hash: 'rev-2',
                            section_hashes: { ...initialHashes, appearance: 'app-1', core: 'cor-2' },
                        },
                        persona_errors: {},
                    };
                }
                throw new Error(`Unexpected IPC command: ${cmd}`);
            },
        },
    });

    settings.power_user.theme = 'Midnight';
    const partialSave = saveSettingsSnapshot(settings, {});
    // External write lands while partial save is in-flight without `persistedSettings`.
    reconcileExternalSettingsWrite(
        {
            hash_algorithm: 'tt-user-settings-sections-sha256-v2',
            settings_hash: 'rev-ext',
            section_hashes: { ...initialHashes, core: 'cor-ext' },
        },
        null,
        null,
    );
    inflight.resolve(undefined);
    await partialSave;

    // Subsequent save with unchanged in-memory `core` MUST still send IPC (baseline stayed null).
    await saveSettingsSnapshot(settings, {});
    assert.equal(sectionCalls, 2);
    assert.ok(seenDirtyKeySets[1].includes('core'));

    // 2. P1-2: External write carrying only composite revision (no `section_hashes`) clears
    //    stale `sectionHashes`, so the next save falls back cleanly to composite-revision CAS
    //    instead of sending stale `expectedSectionHashes`.
    let chunkedCommits = 0;
    let sectionCommitsAfterClear = 0;
    const chunkHandlers = createByteCommitHandlers('settings', ({ metadata }) => {
        chunkedCommits += 1;
        assert.equal(metadata.expectedRevision.settings_hash, 'rev-composite-only');
        return {
            tauritavern_settings_revision: {
                hash_algorithm: 'tt-user-settings-sections-sha256-v2',
                settings_hash: 'rev-after-fallback',
                section_hashes: { ...initialHashes, appearance: 'app-3' },
            },
            persona_errors: {},
        };
    });
    globalThis.window = /** @type {any} */ ({
        __TAURI_INTERNALS__: {
            invoke: async (cmd, args, opts) => {
                if (cmd === 'commit_settings_sections') {
                    sectionCommitsAfterClear += 1;
                    throw new Error('Must not send stale section hashes');
                }
                if (Object.prototype.hasOwnProperty.call(chunkHandlers, cmd)) {
                    return chunkHandlers[cmd](args, opts);
                }
                throw new Error(`Unexpected IPC command: ${cmd}`);
            },
        },
    });

    reconcileExternalSettingsWrite(
        { hash_algorithm: 'tt-user-settings-sections-sha256-v2', settings_hash: 'rev-composite-only' },
        null,
        null,
    );
    settings.power_user.theme = 'Dawn';
    await saveSettingsSnapshot(settings, {});
    assert.equal(sectionCommitsAfterClear, 0);
    assert.equal(chunkedCommits, 1);
});
