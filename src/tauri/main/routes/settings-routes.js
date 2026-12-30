import * as ipc from '../../../scripts/tauri/ipc/settings-ipc.js';
import { deleteStoredPreset } from '../../../scripts/util/preset-revision-store.js';
import {
    hasCapturedSettingsRevision,
    reconcileExternalSettingsWrite,
} from '../../../scripts/tauri/setting/settings-persistence.js';
import { commitSettingsSnapshot } from '../services/settings/settings-commit.js';
import { ipcDeps, postJson } from './route-helpers.js';

function parseSettingsObject(raw) {
    if (raw && typeof raw === 'object' && !Array.isArray(raw)) return raw;
    if (typeof raw !== 'string' || !raw.trim()) return null;
    try {
        const parsed = JSON.parse(raw);
        return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
    } catch {
        return null;
    }
}

function extractGlobalVariablesFromSettings(parsed) {
    const globals = parsed?.extension_settings?.variables?.global;
    return globals && typeof globals === 'object' && !Array.isArray(globals) ? globals : null;
}

export function registerSettingsRoutes(router, context, { jsonResponse }) {
    const deps = ipcDeps(context);
    const snapshots = {
        create: () => ipc.makeSettingsSnapshot(deps),
        list: () => ipc.getSettingsSnapshots(deps),
        load: async body => new Response(await ipc.loadSettingsSnapshot(body.name, deps), {
            headers: { 'Content-Type': 'application/json' },
        }),
        restore: async body => {
            const restored = await ipc.restoreSettingsSnapshot(body.name, deps);
            if (hasCapturedSettingsRevision()) {
                const directRevision = restored?.settingsRevisionTransition ?? restored?.tauritavern_settings_revision;
                let parsedSettings = parseSettingsObject(restored?.settings);
                let latestRevision = null;
                if (!parsedSettings || !directRevision) {
                    try {
                        const latest = await ipc.getSillyTavernSettingsSnapshot(deps);
                        latestRevision = latest?.settingsRevisionTransition ?? latest?.tauritavern_settings_revision ?? null;
                        if (!parsedSettings) {
                            parsedSettings = parseSettingsObject(latest?.settings);
                        }
                    } catch {
                        // Best-effort revision and baseline refresh when settings snapshot query is unavailable.
                    }
                }
                const reconciledRevision = latestRevision ?? directRevision;
                if (reconciledRevision) {
                    reconcileExternalSettingsWrite(
                        reconciledRevision,
                        extractGlobalVariablesFromSettings(parsedSettings),
                        parsedSettings,
                    );
                }
            }
            return restored;
        },
    };
    postJson(router, '/api/settings/snapshots/', snapshots);
    postJson(router, '/api/', {
        'settings/get': () => ipc.getSillyTavernSettingsSnapshot(deps),
        'settings/make-snapshot': snapshots.create,
        'settings/get-snapshots': snapshots.list,
        'settings/load-snapshot': snapshots.load,
        'settings/restore-snapshot': snapshots.restore,
        'secrets/settings': () => ipc.getSecretsSettings(deps),
        'secrets/read': () => ipc.readSecretsState(deps),
        'secrets/view': () => ipc.viewSecrets(deps),
        'secrets/find': body => ipc.findSecret(body, deps),
        'secrets/write': body => ipc.writeSecret(body, deps),
        'secrets/delete': body => ipc.deleteSecret(body, deps),
        'secrets/rotate': body => ipc.rotateSecret(body, deps),
        'secrets/rename': body => ipc.renameSecret(body, deps),
        'presets/save': body => ipc.savePreset(body, deps),
        'presets/restore': body => ipc.restorePreset(body, deps),
        'presets/delete': body => deleteStoredPreset(body, deps),
        'quick-replies/save': body => ipc.saveQuickReplySet(body, deps),
        'quick-replies/delete': body => ipc.deleteQuickReplySet(body, deps),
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
            const parsedSettings = parseSettingsObject(text);
            const saved = await commitSettingsSnapshot(context.invokeTransport, text, expectedRevision);
            const nextRevision = saved?.settingsRevisionTransition ?? saved?.tauritavern_settings_revision;
            if (nextRevision) {
                reconcileExternalSettingsWrite(
                    nextRevision,
                    extractGlobalVariablesFromSettings(parsedSettings),
                    parsedSettings,
                );
            }
            return jsonResponse(saved);
        } finally {
            context.invalidateInvokeAll('get_sillytavern_settings');
        }
    }, { body: 'text' });
}
