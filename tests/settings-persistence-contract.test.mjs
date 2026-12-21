import { installHostIdentity } from './helpers/host-identity.mjs';
import { createByteCommitHandlers } from './helpers/ipc-commit-stub.mjs';
import test from 'node:test';
import assert from 'node:assert/strict';
import {
    advanceSettingsRevisionAfterNativeGlobalWrite,
    applyPersonaSnapshot,
    captureSettingsSaveState,
    getCommittedSettingsGlobalVariables,
    isSettingsConflictError,
    mergeGlobalVariablesThreeWay,
    saveSettingsSnapshot,
} from '../src/scripts/tauri/setting/settings-persistence.js';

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
        __TAURI__: {
            core: {
                invoke: async (command, args, options) => {
                    if (Object.prototype.hasOwnProperty.call(handlers, command)) {
                        return handlers[command](args, options);
                    }
                    throw new Error(`Unexpected IPC command: ${command}`);
                },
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
