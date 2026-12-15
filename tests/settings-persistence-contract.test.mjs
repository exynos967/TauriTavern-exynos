import { installHostIdentity } from './helpers/host-identity.mjs';
import { createByteCommitHandlers } from './helpers/ipc-commit-stub.mjs';
import test from 'node:test';
import assert from 'node:assert/strict';
import {
    applyPersonaSnapshot,
    captureSettingsSaveState,
    isSettingsConflictError,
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
