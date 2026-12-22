import {
    eventSource,
    event_types,
    reloadCurrentChat,
    saveSettingsDebounced,
} from '../../../script.js';
import {
    extension_settings,
    isCodeRenderDelegatedToThirdPartyRenderer,
    persistCodeRenderMigration,
    renderExtensionTemplateAsync,
} from '../../extensions.js';
const MODULE_NAME = 'code-render';
const defaultSettings = {
    schema_version: 2,
    enabled: true,
    replace_last_message_by_default: false,
};

function syncHtmlCodeRenderState() {
    const delegated = isCodeRenderDelegatedToThirdPartyRenderer();

    $('#code_render_enabled').prop('checked', extension_settings.code_render.enabled);
    $('#code_render_replace_last_message_by_default').prop('checked', extension_settings.code_render.replace_last_message_by_default);
    $('#code_render_delegated_notice').toggle(delegated);
}

function loadSettings() {
    if (!extension_settings.code_render || typeof extension_settings.code_render !== 'object') {
        extension_settings.code_render = { ...defaultSettings };
    }

    if (typeof extension_settings.code_render.enabled !== 'boolean') {
        extension_settings.code_render.enabled = defaultSettings.enabled;
    }

    if (typeof extension_settings.code_render.replace_last_message_by_default !== 'boolean') {
        extension_settings.code_render.replace_last_message_by_default = defaultSettings.replace_last_message_by_default;
    }

    syncHtmlCodeRenderState();
}

async function onSettingsInput() {
    extension_settings.code_render.schema_version = 2;
    extension_settings.code_render.enabled = !!$('#code_render_enabled').prop('checked');
    extension_settings.code_render.replace_last_message_by_default = !!$('#code_render_replace_last_message_by_default').prop('checked');
    syncHtmlCodeRenderState();
    saveSettingsDebounced();
    await reloadCurrentChat();
}

jQuery(async () => {
    const html = await renderExtensionTemplateAsync(MODULE_NAME, 'settings');
    $('#code_render_container').append(html);
    loadSettings();
    await persistCodeRenderMigration();
    eventSource.on(event_types.EXTENSION_SETTINGS_LOADED, () => {
        syncHtmlCodeRenderState();
        void persistCodeRenderMigration();
    });
    eventSource.on(event_types.SETTINGS_UPDATED, () => {
        syncHtmlCodeRenderState();
        void persistCodeRenderMigration();
    });
    $('#code_render_enabled').on('input', onSettingsInput);
    $('#code_render_replace_last_message_by_default').on('input', onSettingsInput);
});
