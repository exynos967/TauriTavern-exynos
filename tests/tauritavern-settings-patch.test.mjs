import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

import { createTauriTavernSettingsState } from '../src/scripts/tauri/setting/setting-panel/settings-state.js';
import { buildTauriTavernSettingsUpdate } from '../src/scripts/tauri/setting/setting-panel/settings-patch.js';
import {
    commitRequestProxyUpdate,
    PAGE_PROXY_MESSAGES,
} from '../src/scripts/tauri/setting/setting-panel/settings-effects.js';

const MEBIBYTE_BYTES = 1024 * 1024;
const GIBIBYTE_BYTES = 1024 * MEBIBYTE_BYTES;

function createSettings(overrides = {}) {
    return {
        chat_virtualization_enabled: true,
        cold_swipes_enabled: false,
        codemirror_editor_enabled: false,
        chat_backups: {
            automatic_enabled: true,
            max_files_per_prefix: 10,
            max_total_files: 200,
            max_total_bytes: 256 * MEBIBYTE_BYTES,
        },
        close_to_tray_on_close: false,
        generation_notifications_enabled: true,
        request_proxy: {
            enabled: false,
            url: '',
            bypass: [],
        },
        allow_keys_exposure: false,
        avatar_persona_original_images_enabled: false,
        dynamic_theme: {
            enabled: false,
            day_theme: 'Default',
            night_theme: 'Dark',
            wallpaper_enabled: false,
            day_wallpaper: ' Day.png',
            night_wallpaper: 'Night .png',
        },
        models: {
            claude: {
                prompt_cache_ttl: 'off',
            },
        },
        ...overrides,
    };
}

function createDraft(initial, overrides = {}) {
    const maxTotalBytes = initial.chatBackups.maxTotalBytes;
    const maxTotalUnit = maxTotalBytes >= GIBIBYTE_BYTES ? 'GiB' : 'MiB';

    return {
        ...initial,
        ...overrides,
        chatBackups: {
            automaticEnabled: initial.chatBackups.automaticEnabled,
            maxFilesPerPrefix: initial.chatBackups.maxFilesPerPrefix,
            maxTotalFiles: initial.chatBackups.maxTotalFiles,
            maxTotalValue: maxTotalBytes > 0
                ? maxTotalBytes / (maxTotalUnit === 'GiB' ? GIBIBYTE_BYTES : MEBIBYTE_BYTES)
                : maxTotalBytes,
            maxTotalUnit,
            ...overrides.chatBackups,
        },
    };
}

test('buildTauriTavernSettingsUpdate returns an empty patch for unchanged settings', () => {
    const initial = createTauriTavernSettingsState(createSettings());

    assert.equal(initial.dynamicTheme.dayWallpaper, ' Day.png');
    assert.equal(initial.dynamicTheme.nightWallpaper, 'Night .png');

    const update = buildTauriTavernSettingsUpdate(initial, createDraft(initial, {
        dynamicTheme: { ...initial.dynamicTheme },
        requestProxy: {
            enabled: false,
            url: '',
            bypass: '',
        },
    }));

    assert.equal(update.hasChanges, false);
    assert.deepEqual(update.patch, {});
    assert.equal(update.requestProxy, null);
});



test('buildTauriTavernSettingsUpdate preserves minimal nested patch semantics', () => {
    const initial = createTauriTavernSettingsState(createSettings());

    const update = buildTauriTavernSettingsUpdate(initial, createDraft(initial, {
        promptCacheTtl: '5m',
        requestProxy: {
            enabled: true,
            url: ' http://127.0.0.1:7890 ',
            bypass: 'localhost, 127.0.0.1\n10.0.0.0/8',
        },
    }));

    assert.equal(update.hasChanges, true);
    assert.deepEqual(update.patch, {
        models: {
            claude: {
                prompt_cache_ttl: '5m',
            },
        },
    });
    assert.deepEqual(update.requestProxy, {
        enabled: true,
        url: 'http://127.0.0.1:7890',
        bypass: ['localhost', '127.0.0.1', '10.0.0.0/8'],
    });
});

test('unchanged storage display does not rewrite a non-MiB-aligned byte limit', () => {
    const initial = createTauriTavernSettingsState(createSettings({
        chat_backups: {
            automatic_enabled: true,
            max_files_per_prefix: 10,
            max_total_files: 200,
            max_total_bytes: 1024 * 1024 + 1,
        },
    }));

    const update = buildTauriTavernSettingsUpdate(initial, createDraft(initial));

    assert.equal(update.hasChanges, false);
    assert.deepEqual(update.patch, {});
    assert.equal(update.next.chatBackups.maxTotalBytes, 1024 * 1024 + 1);
});

test('chat backup settings accept omitted or legacy zstd_compression_enabled without emitting it in patches', () => {
    for (const legacyField of [undefined, false, true]) {
        const chatBackups = {
            automatic_enabled: true,
            max_files_per_prefix: 10,
            max_total_files: 200,
            max_total_bytes: 256 * MEBIBYTE_BYTES,
            ...(legacyField === undefined ? {} : { zstd_compression_enabled: legacyField }),
        };
        const initial = createTauriTavernSettingsState(createSettings({ chat_backups: chatBackups }));

        assert.equal(Object.hasOwn(initial.chatBackups, 'zstdCompressionEnabled'), false);
        assert.deepEqual(initial.chatBackups, {
            automaticEnabled: true,
            maxFilesPerPrefix: 10,
            maxTotalFiles: 200,
            maxTotalBytes: 256 * MEBIBYTE_BYTES,
        });

        const unchanged = buildTauriTavernSettingsUpdate(initial, createDraft(initial));
        assert.equal(unchanged.hasChanges, false);
        assert.deepEqual(unchanged.patch, {});

        const updated = buildTauriTavernSettingsUpdate(initial, createDraft(initial, {
            chatBackups: {
                automaticEnabled: false,
            },
        }));
        assert.equal(updated.hasChanges, true);
        assert.deepEqual(updated.patch, {
            chat_backups: {
                automatic_enabled: false,
            },
        });
        assert.equal(Object.hasOwn(updated.next.chatBackups, 'zstdCompressionEnabled'), false);
    }
});

test('buildTauriTavernSettingsUpdate flags the destructive zero limit transition', () => {
    const initial = createTauriTavernSettingsState(createSettings());

    const update = buildTauriTavernSettingsUpdate(initial, createDraft(initial, {
        chatBackups: {
            maxTotalFiles: 0,
        },
    }));

    assert.equal(update.requiresChatBackupPurgeConfirmation, true);
    assert.deepEqual(update.patch, {
        chat_backups: {
            max_total_files: 0,
        },
    });
});


test('buildTauriTavernSettingsUpdate rejects invalid chat backup limits', () => {
    const initial = createTauriTavernSettingsState(createSettings());

    assert.throws(
        () => buildTauriTavernSettingsUpdate(initial, createDraft(initial, {
            chatBackups: {
                maxFilesPerPrefix: -2,
            },
        })),
        /must be -1, 0, or a positive integer/,
    );
    assert.throws(
        () => buildTauriTavernSettingsUpdate(initial, createDraft(initial, {
            chatBackups: {
                maxTotalValue: '',
                maxTotalUnit: 'GiB',
            },
        })),
        /must be -1, 0, or a positive number/,
    );
});

test('MiB and GiB chat backup inputs save the same byte limit', () => {
    const initial = createTauriTavernSettingsState(createSettings());

    const fromMiB = buildTauriTavernSettingsUpdate(initial, createDraft(initial, {
        chatBackups: {
            maxTotalValue: 1536,
            maxTotalUnit: 'MiB',
        },
    }));
    const fromGiB = buildTauriTavernSettingsUpdate(initial, createDraft(initial, {
        chatBackups: {
            maxTotalValue: 1.5,
            maxTotalUnit: 'GiB',
        },
    }));

    assert.equal(fromMiB.patch.chat_backups.max_total_bytes, 1536 * 1024 * 1024);
    assert.deepEqual(fromGiB.patch, fromMiB.patch);
});

test('commitRequestProxyUpdate updates stored state and warns on apply_failed and after_restart_unsupported_proxy', async () => {
    for (const [status, expectedMessage] of [
        ['apply_failed', PAGE_PROXY_MESSAGES.apply_failed],
        ['after_restart_unsupported_proxy', PAGE_PROXY_MESSAGES.after_restart_unsupported_proxy],
    ]) {
        const initial = createTauriTavernSettingsState(createSettings());
        const draft = createDraft(initial, {
            requestProxy: {
                enabled: true,
                url: 'http://user:pass@127.0.0.1:7890',
                bypass: 'localhost',
            },
        });
        const update = buildTauriTavernSettingsUpdate(initial, draft);
        assert.ok(update.requestProxy);

        const infos = [];
        const warnings = [];
        const result = await commitRequestProxyUpdate(initial, update.requestProxy, {
            invokeSetRequestProxy: async () => status,
            notifier: {
                info: (message) => infos.push(message),
                warning: (message) => warnings.push(message),
            },
            tr: (text) => text,
            isCancelled: () => false,
        });

        assert.equal(result.saved, true);
        assert.deepEqual(result.stored.requestProxy, update.requestProxy);
        assert.deepEqual(infos, []);
        assert.deepEqual(warnings, [expectedMessage]);

        // Retrying the same draft after stored.requestProxy updated must not re-submit the proxy.
        const retryUpdate = buildTauriTavernSettingsUpdate(result.stored, draft);
        assert.equal(retryUpdate.requestProxy, null);
    }
});

test('commitRequestProxyUpdate leaves stored state unchanged on cancellation or save failure', async () => {
    const initial = createTauriTavernSettingsState(createSettings());
    const nextProxy = {
        enabled: true,
        url: 'http://127.0.0.1:7890',
        bypass: ['localhost'],
    };

    const cancelled = await commitRequestProxyUpdate(initial, nextProxy, {
        invokeSetRequestProxy: async () => {
            throw new Error('cancelled');
        },
        notifier: { info: () => {}, warning: () => {} },
        tr: (text) => text,
        isCancelled: () => true,
    });
    assert.equal(cancelled.saved, false);
    assert.deepEqual(cancelled.stored.requestProxy, initial.requestProxy);

    await assert.rejects(
        () => commitRequestProxyUpdate(initial, nextProxy, {
            invokeSetRequestProxy: async () => {
                throw new Error('save failed');
            },
            notifier: { info: () => {}, warning: () => {} },
            tr: (text) => text,
            isCancelled: () => false,
        }),
        /save failed/,
    );
});

test('zh-cn and zh-tw locales translate all page proxy status messages', () => {
    const zhCn = JSON.parse(readFileSync(new URL('../src/locales/zh-cn.json', import.meta.url), 'utf8'));
    const zhTw = JSON.parse(readFileSync(new URL('../src/locales/zh-tw.json', import.meta.url), 'utf8'));

    for (const message of Object.values(PAGE_PROXY_MESSAGES)) {
        assert.equal(typeof zhCn[message], 'string', `Missing zh-cn translation for: ${message}`);
        assert.ok(zhCn[message].trim().length > 0);
        assert.equal(typeof zhTw[message], 'string', `Missing zh-tw translation for: ${message}`);
        assert.ok(zhTw[message].trim().length > 0);
    }
});
