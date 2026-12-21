import { commandErrorResponse } from '../../../scripts/util/command-error-utils.js';
import { commitSettingsSnapshot } from '../services/settings/settings-commit.js';
import { asPlainObjectOrNull, hasOwn, registerPostShims } from './route-helpers.js';

const PROVIDER_METADATA_SECRET_KEYS = new Set(['api_key_openrouter', 'api_key_nanogpt']);
const SECRET_BACKED_PROVIDER_METADATA_COMMANDS = ['get_openrouter_credits', 'get_nanogpt_credits'];

function invalidateSecretBackedProviderMetadata(context, key) {
    if (!PROVIDER_METADATA_SECRET_KEYS.has(String(key || ''))) return;
    for (const command of SECRET_BACKED_PROVIDER_METADATA_COMMANDS) {
        context.invalidateInvokeAll(command);
    }
}

function jsonBytesResponse(bytes) {
    if (bytes && typeof bytes === 'object' && !(bytes instanceof ArrayBuffer) && !ArrayBuffer.isView(bytes)) {
        return new Response(JSON.stringify(bytes), { headers: { 'Content-Type': 'application/json' } });
    }
    return new Response(bytes, { headers: { 'Content-Type': 'application/json' } });
}

function parseExpectedPresetRevision(body) {
    const payload = asPlainObjectOrNull(body);
    if (!payload) {
        return { ok: true, value: undefined };
    }
    if (payload.force === true || payload.forceOverwrite === true) {
        return { ok: true, value: undefined };
    }
    const raw = hasOwn(payload, 'expectedRevision')
        ? payload.expectedRevision
        : (hasOwn(payload, 'expected_revision') ? payload.expected_revision : undefined);
    if (raw === undefined || raw === null) {
        return { ok: true, value: undefined };
    }
    if (typeof raw !== 'number' || !Number.isSafeInteger(raw) || raw < 0) {
        return { ok: false, error: 'Bad request: expectedRevision must be a non-negative integer' };
    }
    return { ok: true, value: raw };
}

function quickReplyName(body) {
    const payload = asPlainObjectOrNull(body);
    return typeof payload?.name === 'string' && payload.name.trim() ? payload.name : '';
}

export function registerSettingsRoutes(router, context, responses) {
    const { jsonResponse } = responses;
    const invalidateSettings = () => context.invalidateInvokeAll?.('get_sillytavern_settings');
    const invalidateSecretState = () => context.invalidateInvoke?.('secret_handle', { request: { action: 'read_state' } });
    const onSecretChange = ({ body }) => {
        invalidateSecretState();
        invalidateSecretBackedProviderMetadata(context, body?.key);
    };

    registerPostShims(router, context, responses, [
        { path: '/api/settings/get', command: 'get_sillytavern_settings', response: jsonBytesResponse },
        { path: '/api/settings/make-snapshot', command: 'create_settings_snapshot', map: () => ({ result: 'ok' }) },
        { path: '/api/settings/get-snapshots', command: 'get_settings_snapshots' },
        { path: '/api/settings/load-snapshot', command: 'load_settings_snapshot', args: ({ body }) => ({ name: body?.name || '' }), response: jsonBytesResponse },
        { path: '/api/settings/restore-snapshot', command: 'restore_settings_snapshot', args: ({ body }) => ({ name: body?.name || '' }), after: invalidateSettings, map: () => ({ result: 'ok' }) },
        { path: '/api/secrets/settings', command: 'secret_handle', args: () => ({ request: { action: 'read_settings' } }) },
        { path: '/api/secrets/find', command: 'secret_handle', args: ({ body }) => ({ request: { action: 'find', dto: { key: body?.key || '', id: body?.id || null } } }), map: result => result || { value: '' } },
        { path: '/api/secrets/write', command: 'secret_handle', args: ({ body }) => ({ request: { action: 'write', dto: { key: body?.key || '', value: body?.value || '', label: body?.label ?? null } } }), after: onSecretChange, map: id => ({ id }) },
        { path: '/api/secrets/delete', command: 'secret_handle', args: ({ body }) => ({ request: { action: 'delete', dto: { key: body?.key || '', id: body?.id || null } } }), after: onSecretChange, ok: true },
        { path: '/api/secrets/rotate', command: 'secret_handle', args: ({ body }) => ({ request: { action: 'rotate', dto: { key: body?.key || '', id: body?.id || '' } } }), after: onSecretChange, ok: true },
        { path: '/api/secrets/rename', command: 'secret_handle', args: ({ body }) => ({ request: { action: 'rename', dto: { key: body?.key || '', id: body?.id || '', label: body?.label || '' } } }), after: invalidateSecretState, ok: true },
        { path: '/api/presets/delete', command: 'delete_preset', args: ({ body }) => ({ dto: { name: body?.name || '', apiId: body?.apiId || '' } }), after: invalidateSettings, ok: true },
        { path: '/api/presets/restore', command: 'restore_preset', args: ({ body }) => ({ dto: { name: body?.name || '', apiId: body?.apiId || '' } }), after: invalidateSettings, map: result => result || { isDefault: false, preset: {} } },
    ]);

    router.post('/api/presets/save', async ({ body }) => {
        const expectedRevision = parseExpectedPresetRevision(body);
        if (!expectedRevision.ok) {
            return jsonResponse({ error: expectedRevision.error }, 400);
        }

        const dto = {
            name: body?.name || '',
            apiId: body?.apiId || '',
            preset_json: JSON.stringify(body?.preset ?? null),
            ...(expectedRevision.value !== undefined ? { expected_revision: expectedRevision.value } : {}),
        };

        try {
            const result = await context.safeInvoke('save_preset', { dto });
            invalidateSettings();
            const fallbackName = body?.name || '';
            const payload = result && typeof result === 'object' && !Array.isArray(result)
                ? { ...result, name: typeof result.name === 'string' && result.name ? result.name : fallbackName }
                : { name: fallbackName };
            return jsonResponse(payload);
        } catch (error) {
            const resolved = commandErrorResponse(error);
            if (resolved.status === 409) {
                invalidateSettings();
                return jsonResponse({ error: resolved.body, conflict: true }, 409);
            }
            return jsonResponse({ error: resolved.body }, resolved.status);
        }
    });

    router.post('/api/settings/save', async ({ body, input, init }) => {
        const revision = new Headers(init?.headers ?? input?.headers).get('X-TauriTavern-Settings-Revision');
        let expectedRevision = null;
        if (revision !== null) {
            try {
                expectedRevision = JSON.parse(revision);
                if (expectedRevision === null) throw new Error('Empty revision');
            } catch {
                return jsonResponse({ error: 'Invalid settings revision header' }, 400);
            }
        }
        const text = typeof body === 'string' ? body : JSON.stringify(body);
        if (typeof text !== 'string') {
            return jsonResponse({ error: 'Settings replacement requires JSON' }, 400);
        }
        try {
            const saved = await commitSettingsSnapshot(context.invokeTransport, text, expectedRevision);
            return jsonResponse(saved);
        } finally {
            invalidateSettings();
        }
    }, { body: 'text' });

    router.post('/api/secrets/read', async () => {
        try {
            return jsonResponse((await context.safeInvoke('secret_handle', { request: { action: 'read_state' } })) || {});
        } catch (error) {
            console.warn('Failed to read secret state:', error);
            return jsonResponse({ error: 'secret_state_unavailable' }, 503);
        }
    });

    router.post('/api/secrets/view', async () => {
        try {
            return jsonResponse((await context.safeInvoke('secret_handle', { request: { action: 'view' } })) || {});
        } catch {
            return jsonResponse({ error: 'Forbidden' }, 403);
        }
    });

    const saveQuickReply = async ({ body }) => {
        if (!quickReplyName(body)) return jsonResponse({ error: 'Quick Reply set name is required' }, 400);
        await context.safeInvoke('save_quick_reply_set', { json: JSON.stringify(body) });
        invalidateSettings();
        return jsonResponse({ ok: true });
    };
    const deleteQuickReply = async ({ body }) => {
        const name = quickReplyName(body);
        if (!name) return jsonResponse({ error: 'Quick Reply set name is required' }, 400);
        await context.safeInvoke('delete_quick_reply_set', { name });
        invalidateSettings();
        return jsonResponse({ ok: true });
    };
    router.post('/api/quick-replies/save', saveQuickReply);
    router.post('/api/quick-replies/delete', deleteQuickReply);
    // Legacy paths kept for compatibility with historical frontend calls.
    router.post('/savequickreply', saveQuickReply);
    router.post('/deletequickreply', deleteQuickReply);
}
