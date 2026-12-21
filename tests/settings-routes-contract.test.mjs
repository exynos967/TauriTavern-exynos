import { installHostIdentity } from './helpers/host-identity.mjs';
import test from 'node:test';
import assert from 'node:assert/strict';
import { jsonResponse } from '../src/tauri/main/http-utils.js';
import { createRouteRegistry } from '../src/tauri/main/router.js';
import { registerSettingsRoutes } from '../src/tauri/main/routes/settings-routes.js';

test.beforeEach(t => t.after(installHostIdentity()));

const revision = { token: 'loaded' };

test('settings saves preserve the text and pass only an explicit revision to the host', async () => {
    for (const expected of [null, revision]) {
        const router = createRouteRegistry();
        const text = '{ "extension_settings": { "history": "🍀世界书" } }';
        const chunks = [];
        let size = 0;
        registerSettingsRoutes(router, {
            invokeTransport: async (command, args) => {
                switch (command) {
                    case 'begin_settings_commit':
                        assert.deepEqual(args.expectedRevision, expected);
                        return { sessionId: 'session', maxFrameBytes: 1024 };
                    case 'append_settings_commit_chunk':
                        chunks.push(args);
                        size += args.byteLength;
                        return size;
                    case 'finish_settings_commit':
                        return { result: 'ok', tauritavern_settings_revision: revision };
                    default: throw new Error(command);
                }
            },
        }, { jsonResponse });
        await router.handle({
            method: 'POST', path: '/api/settings/save', body: text,
            init: { headers: expected ? { 'X-TauriTavern-Settings-Revision': JSON.stringify(expected) } : {} },
        });
        assert.equal(Buffer.concat(chunks).toString(), text);
        const invalid = await router.handle({
            method: 'POST', path: '/api/settings/save', body: text,
            init: { headers: { 'X-TauriTavern-Settings-Revision': 'null' } },
        });
        assert.equal(invalid.status, 400);
    }
});

test('/api/presets/save forwards expectedRevision/expected_revision, honors force overwrite, returns revision, and maps Conflict to HTTP 409', async () => {
    const encoder = new TextEncoder();
    const seenDtos = [];
    let invalidations = 0;

    const router = createRouteRegistry();
    registerSettingsRoutes(router, {
        invalidateInvokeAll: (command) => {
            if (command === 'get_sillytavern_settings') invalidations += 1;
        },
        safeInvoke: async (command, args) => {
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
    }, { jsonResponse });

    // /api/settings/get preserves preset_revisions metadata verbatim.
    const settingsRes = await router.handle({ method: 'POST', path: '/api/settings/get', body: {} });
    assert.equal(settingsRes.status, 200);
    assert.deepEqual((await settingsRes.json()).preset_revisions, { openai: { Creative: 3 } });

    // CamelCase expectedRevision is forwarded as dto.expected_revision and response includes new revision.
    const okCamel = await router.handle({
        method: 'POST',
        path: '/api/presets/save',
        body: { apiId: 'openai', name: 'Creative', preset: { temperature: 0.9 }, expectedRevision: 3 },
    });
    assert.equal(okCamel.status, 200);
    assert.deepEqual(await okCamel.json(), { name: 'Creative', revision: 4 });
    assert.equal(seenDtos.at(-1).expected_revision, 3);
    assert.equal(invalidations, 1);

    // snake_case expected_revision is also accepted.
    const okSnake = await router.handle({
        method: 'POST',
        path: '/api/presets/save',
        body: { apiId: 'openai', name: 'Creative', preset: { temperature: 1.0 }, expected_revision: 4 },
    });
    assert.equal(okSnake.status, 200);
    assert.deepEqual(await okSnake.json(), { name: 'Creative', revision: 5 });
    assert.equal(seenDtos.at(-1).expected_revision, 4);

    // Explicit force: true omits expected_revision even if a stale expectedRevision was also present.
    const forced = await router.handle({
        method: 'POST',
        path: '/api/presets/save',
        body: { apiId: 'openai', name: 'Creative', preset: { temperature: 1.1 }, expectedRevision: 1, force: true },
    });
    assert.equal(forced.status, 200);
    assert.equal('expected_revision' in seenDtos.at(-1), false);

    // Invalid expectedRevision fails fast with 400 without invoking host command.
    const invalidCountBefore = seenDtos.length;
    for (const bad of [-1, 1.5, '2', true, Number.NaN]) {
        const res = await router.handle({
            method: 'POST',
            path: '/api/presets/save',
            body: { apiId: 'openai', name: 'Creative', preset: {}, expectedRevision: bad },
        });
        assert.equal(res.status, 400);
    }
    assert.equal(seenDtos.length, invalidCountBefore);

    // Conflict from host maps to HTTP 409 and invalidates settings cache.
    const invalidationsBeforeConflict = invalidations;
    const conflict = await router.handle({
        method: 'POST',
        path: '/api/presets/save',
        body: { apiId: 'openai', name: 'Creative', preset: { temperature: 0.2 }, expectedRevision: 1 },
    });
    assert.equal(conflict.status, 409);
    const conflictBody = await conflict.json();
    assert.equal(conflictBody.conflict, true);
    assert.match(conflictBody.error, /Conflict:/);
    assert.equal(invalidations, invalidationsBeforeConflict + 1);
});
