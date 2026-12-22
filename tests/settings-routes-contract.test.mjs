import { installHostIdentity } from './helpers/host-identity.mjs';
import test from 'node:test';
import assert from 'node:assert/strict';

import { commitSettingsSnapshot } from '../src/tauri/main/services/settings/settings-commit.js';
import {
    deletePreset,
    deleteQuickReplySet,
    deleteSecret,
    findSecret,
    getSecretsSettings,
    getSettingsSnapshots,
    getSillyTavernSettingsSnapshot,
    loadSettingsSnapshot,
    makeSettingsSnapshot,
    readSecretsState,
    renameSecret,
    restorePreset,
    restoreSettingsSnapshot,
    rotateSecret,
    savePreset,
    saveQuickReplySet,
    viewSecrets,
    writeSecret,
} from '../src/scripts/tauri/ipc/settings-ipc.js';

test.beforeEach(t => t.after(installHostIdentity()));

const revision = { token: 'loaded' };

test('settings saves preserve UTF-8 text and pass only an explicit revision to the host', async () => {
    for (const expected of [null, revision]) {
        const text = '{ "extension_settings": { "history": "🍀世界书" } }';
        const chunks = [];
        let size = 0;
        const saved = await commitSettingsSnapshot(async (command, args, options) => {
            switch (command) {
                case 'begin_chunked_commit':
                    assert.equal(args?.request?.domain, 'settings');
                    assert.deepEqual(args.request.expectedRevision, expected);
                    return { sessionId: 'session', maxFrameBytes: 1024 };
                case 'append_chunked_commit_chunk':
                    assert.equal(options?.headers?.['commit-domain'], 'settings');
                    chunks.push(args);
                    size += args.byteLength;
                    return size;
                case 'finish_chunked_commit':
                    assert.equal(args?.request?.domain, 'settings');
                    assert.equal(args.request.sessionId, 'session');
                    return { result: 'ok', tauritavern_settings_revision: revision };
                default:
                    throw new Error(command);
            }
        }, text, expected);
        assert.equal(Buffer.concat(chunks).toString(), text);
        assert.deepEqual(saved, { result: 'ok', tauritavern_settings_revision: revision });
    }
});

test('getSillyTavernSettingsSnapshot decodes UTF-8 bytes and savePreset enforces expectedRevision, force, and 409 conflict metadata', async () => {
    const encoder = new TextEncoder();
    const seenDtos = [];
    let invalidations = 0;

    const deps = {
        invalidateAll: (command) => {
            if (command === 'get_sillytavern_settings') invalidations += 1;
        },
        invoke: async (command, args) => {
            if (command === 'get_sillytavern_settings') {
                return encoder.encode(JSON.stringify({
                    settings: '{}',
                    preset_revisions: { openai: { Creative: 3 } },
                }));
            }
            if (command === 'save_preset') {
                seenDtos.push(args.dto);
                if (args.dto.expected_revision === 1) {
                    throw { Conflict: 'Preset `OpenAI Settings/Creative` revision conflict: expected revision 1, current revision 3' };
                }
                return { name: args.dto.name, revision: (args.dto.expected_revision ?? 3) + 1 };
            }
            throw new Error(`Unexpected command: ${command}`);
        },
    };

    // getSillyTavernSettingsSnapshot preserves preset_revisions metadata verbatim from Uint8Array and ArrayBuffer.
    const snapshot = await getSillyTavernSettingsSnapshot(deps);
    assert.deepEqual(snapshot.preset_revisions, { openai: { Creative: 3 } });

    const arrayBufferSnapshot = await getSillyTavernSettingsSnapshot({
        invoke: async () => encoder.encode(JSON.stringify({ settings: '{"ok":true}' })).buffer,
    });
    assert.deepEqual(arrayBufferSnapshot, { settings: '{"ok":true}' });

    // CamelCase expectedRevision is forwarded as dto.expected_revision and response includes new revision.
    const okCamel = await savePreset(
        { apiId: 'openai', name: 'Creative', preset: { temperature: 0.9 }, expectedRevision: 3 },
        deps,
    );
    assert.deepEqual(okCamel, { name: 'Creative', revision: 4 });
    assert.equal(seenDtos.at(-1).expected_revision, 3);
    assert.equal(invalidations, 1);

    // snake_case expected_revision is also accepted.
    const okSnake = await savePreset(
        { apiId: 'openai', name: 'Creative', preset: { temperature: 1.0 }, expected_revision: 4 },
        deps,
    );
    assert.deepEqual(okSnake, { name: 'Creative', revision: 5 });
    assert.equal(seenDtos.at(-1).expected_revision, 4);

    // Explicit force: true omits expected_revision even if a stale expectedRevision was also present.
    const forced = await savePreset(
        { apiId: 'openai', name: 'Creative', preset: { temperature: 1.1 }, expectedRevision: 1, force: true },
        deps,
    );
    assert.deepEqual(forced, { name: 'Creative', revision: 4 });
    assert.equal('expected_revision' in seenDtos.at(-1), false);

    // Invalid expectedRevision fails fast with status 400 without invoking host command.
    const invalidCountBefore = seenDtos.length;
    for (const bad of [-1, 1.5, '2', true, Number.NaN]) {
        await assert.rejects(
            () => savePreset({ apiId: 'openai', name: 'Creative', preset: {}, expectedRevision: bad }, deps),
            (err) => err?.status === 400 && /expectedRevision/i.test(err?.message),
        );
    }
    assert.equal(seenDtos.length, invalidCountBefore);

    // Conflict from host maps to status 409, conflict=true, currentRevision=3, and invalidates settings cache.
    const invalidationsBeforeConflict = invalidations;
    await assert.rejects(
        () => savePreset(
            { apiId: 'openai', name: 'Creative', preset: { temperature: 0.2 }, expectedRevision: 1 },
            deps,
        ),
        (err) => {
            assert.equal(err?.status, 409);
            assert.equal(err?.conflict, true);
            assert.equal(err?.currentRevision, 3);
            assert.match(err?.message, /Conflict:/);
            return true;
        },
    );
    assert.equal(invalidations, invalidationsBeforeConflict + 1);
});

test('settings snapshots, secrets, presets delete/restore, and quick replies enforce command payloads, errors, and cache invalidations', async () => {
    const encoder = new TextEncoder();
    const calls = [];
    const invalidations = [];
    const invalidatedAll = [];

    const deps = {
        invoke: async (command, args) => {
            calls.push({ command, args });
            switch (command) {
                case 'create_settings_snapshot':
                    return null;
                case 'get_settings_snapshots':
                    return [{ name: 'snap-1.json', date: 123, size: 45 }];
                case 'load_settings_snapshot':
                    return encoder.encode('{"theme":"Dark","note":"🍀"}');
                case 'restore_settings_snapshot':
                    return null;
                case 'secret_handle': {
                    const action = args?.request?.action;
                    if (action === 'read_settings') return { allowKeysExposure: true };
                    if (action === 'find') return { value: 'sk-test' };
                    if (action === 'write') return 'sec-id-1';
                    if (action === 'delete' || action === 'rotate' || action === 'rename') return null;
                    if (action === 'read_state') return { api_key_openai: [{ id: 'sec-id-1', active: true }] };
                    if (action === 'view') return { api_key_openai: 'sk-test' };
                    throw new Error(`Unknown secret action: ${action}`);
                }
                case 'delete_preset':
                    return null;
                case 'restore_preset':
                    return null;
                case 'save_quick_reply_set':
                case 'delete_quick_reply_set':
                    return null;
                default:
                    throw new Error(`Unexpected command: ${command}`);
            }
        },
        invalidate: (command, args) => invalidations.push({ command, args }),
        invalidateAll: (command) => invalidatedAll.push(command),
    };

    // Snapshots
    assert.deepEqual(await makeSettingsSnapshot(deps), { result: 'ok' });
    assert.deepEqual(await getSettingsSnapshots(deps), [{ name: 'snap-1.json', date: 123, size: 45 }]);
    assert.equal(await loadSettingsSnapshot('snap-1.json', deps), '{"theme":"Dark","note":"🍀"}');
    assert.deepEqual(await restoreSettingsSnapshot('snap-1.json', deps), { result: 'ok' });
    assert.deepEqual(invalidatedAll.splice(0), ['get_sillytavern_settings']);

    // Secrets happy paths + invalidations
    assert.deepEqual(await getSecretsSettings(deps), { allowKeysExposure: true });
    assert.deepEqual(await findSecret({ key: 'api_key_openai', id: 'sec-id-1' }, deps), { value: 'sk-test' });
    assert.deepEqual(await writeSecret({ key: 'api_key_openai', value: 'sk-1', label: 'Main' }, deps), { id: 'sec-id-1' });
    assert.deepEqual(await deleteSecret({ key: 'api_key_openai', id: 'sec-id-1' }, deps), { ok: true });
    assert.deepEqual(await rotateSecret({ key: 'api_key_openai', id: 'sec-id-1' }, deps), { ok: true });
    assert.deepEqual(await renameSecret({ key: 'api_key_openai', id: 'sec-id-1', label: 'Renamed' }, deps), { ok: true });
    assert.deepEqual(await readSecretsState(deps), { api_key_openai: [{ id: 'sec-id-1', active: true }] });
    assert.deepEqual(await viewSecrets(deps), { api_key_openai: 'sk-test' });
    assert.equal(invalidations.length, 4);
    assert.deepEqual(invalidations[0], { command: 'secret_handle', args: { request: { action: 'read_state' } } });
    assert.deepEqual(invalidatedAll, []);

    // Secrets error status contracts (503 for read_state, 403 for view)
    await assert.rejects(
        () => readSecretsState({ invoke: async () => { throw new Error('disk offline'); } }),
        (err) => err?.status === 503 && err?.message === 'secret_state_unavailable',
    );
    await assert.rejects(
        () => viewSecrets({ invoke: async () => { throw { Forbidden: 'Keys exposure not allowed' }; } }),
        (err) => err?.status === 403 && err?.message === 'Forbidden',
    );

    // Preset delete & restore fallback + settings cache invalidation
    assert.deepEqual(await deletePreset({ name: 'Creative', apiId: 'openai' }, deps), { ok: true });
    assert.deepEqual(await restorePreset({ name: 'Creative', apiId: 'openai' }, deps), { isDefault: false, preset: {} });
    assert.deepEqual(invalidatedAll.splice(0), ['get_sillytavern_settings', 'get_sillytavern_settings']);

    // Quick Reply validation & invalidation
    await assert.rejects(
        () => saveQuickReplySet({ name: '   ' }, deps),
        (err) => err?.status === 400 && /name is required/i.test(err?.message),
    );
    await assert.rejects(
        () => deleteQuickReplySet('', deps),
        (err) => err?.status === 400 && /name is required/i.test(err?.message),
    );
    assert.deepEqual(await saveQuickReplySet({ name: 'Combat', qrList: [] }, deps), { ok: true });
    assert.deepEqual(await deleteQuickReplySet({ name: 'Combat' }, deps), { ok: true });
    assert.deepEqual(invalidatedAll.splice(0), ['get_sillytavern_settings', 'get_sillytavern_settings']);
});
