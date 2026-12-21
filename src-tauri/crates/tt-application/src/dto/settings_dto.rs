use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tt_domain::models::settings::{
    AgentRunRetentionSettings, AgentSettings, AppUpdateSettings, ChatBackupSettings,
    ClaudeModelSettings, DevLoggingSettings, DynamicThemeSettings, ModelSettings, PromptCacheTtl,
    RequestProxySettings, SettingsSnapshot, TauriTavernSettings,
};
use tt_domain::models::update::UpdateChannel;

pub type ChatBackupSettingsDto = ChatBackupSettings;
pub type AgentSettingsDto = AgentSettings;
pub type AgentRunRetentionSettingsDto = AgentRunRetentionSettings;
pub type DynamicThemeSettingsDto = DynamicThemeSettings;
pub type RequestProxySettingsDto = RequestProxySettings;
pub type ClaudeModelSettingsDto = ClaudeModelSettings;
pub type ModelSettingsDto = ModelSettings;
pub type SettingsSnapshotDto = SettingsSnapshot;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TauriTavernSettingsDto {
    pub updates: AppUpdateSettingsDto,
    pub perf_profile: String,
    pub chat_virtualization_enabled: bool,
    pub cold_swipes_enabled: bool,
    pub codemirror_editor_enabled: bool,
    pub chat_backups: ChatBackupSettingsDto,
    pub close_to_tray_on_close: bool,
    pub generation_notifications_enabled: bool,
    pub request_proxy: RequestProxySettingsDto,
    pub allow_keys_exposure: bool,
    pub avatar_persona_original_images_enabled: bool,
    pub dev: DevLoggingSettingsDto,
    pub dynamic_theme: DynamicThemeSettingsDto,
    pub models: ModelSettingsDto,
    pub agent: AgentSettingsDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppUpdateSettingsDto {
    #[serde(default)]
    pub channel: Option<UpdateChannel>,
    pub popup_enabled: bool,
    pub dismissed_release_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateAppUpdateSettingsDto {
    pub channel: Option<UpdateChannel>,
    pub popup_enabled: Option<bool>,
    pub dismissed_release_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateTauriTavernSettingsDto {
    pub updates: Option<UpdateAppUpdateSettingsDto>,
    pub perf_profile: Option<String>,
    pub chat_virtualization_enabled: Option<bool>,
    pub cold_swipes_enabled: Option<bool>,
    pub codemirror_editor_enabled: Option<bool>,
    pub chat_backups: Option<UpdateChatBackupSettingsDto>,
    pub close_to_tray_on_close: Option<bool>,
    pub generation_notifications_enabled: Option<bool>,
    pub avatar_persona_original_images_enabled: Option<bool>,
    pub dev: Option<UpdateDevLoggingSettingsDto>,
    pub dynamic_theme: Option<UpdateDynamicThemeSettingsDto>,
    pub models: Option<UpdateModelSettingsDto>,
    pub agent: Option<UpdateAgentSettingsDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateChatBackupSettingsDto {
    pub automatic_enabled: Option<bool>,
    pub zstd_compression_enabled: Option<bool>,
    pub max_files_per_prefix: Option<i64>,
    pub max_total_files: Option<i64>,
    pub max_total_bytes: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateAgentSettingsDto {
    pub retention: Option<UpdateAgentRunRetentionSettingsDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateAgentRunRetentionSettingsDto {
    pub auto_prune_enabled: Option<bool>,
    pub keep_recent_terminal_runs: Option<u32>,
    pub keep_full_recent_runs: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevLoggingSettingsDto {
    pub frontend_console_capture: bool,
    pub llm_api_keep: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateDevLoggingSettingsDto {
    pub frontend_console_capture: Option<bool>,
    pub llm_api_keep: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateDynamicThemeSettingsDto {
    pub enabled: Option<bool>,
    pub day_theme: Option<String>,
    pub night_theme: Option<String>,
    pub wallpaper_enabled: Option<bool>,
    pub day_wallpaper: Option<String>,
    pub night_wallpaper: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateClaudeModelSettingsDto {
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateModelSettingsDto {
    pub claude: Option<UpdateClaudeModelSettingsDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSettingsRevisionDto {
    pub hash_algorithm: String,
    pub settings_hash: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub section_hashes: BTreeMap<String, String>,
}

impl UserSettingsRevisionDto {
    pub fn from_parts(
        revision: tt_domain::models::settings::revision::UserSettingsRevision,
        section_hashes: BTreeMap<String, String>,
    ) -> Self {
        Self {
            hash_algorithm: revision.hash_algorithm,
            settings_hash: revision.settings_hash,
            section_hashes,
        }
    }

    pub fn into_domain(self) -> tt_domain::models::settings::revision::UserSettingsRevision {
        tt_domain::models::settings::revision::UserSettingsRevision {
            hash_algorithm: self.hash_algorithm,
            settings_hash: self.settings_hash,
        }
    }
}

impl From<tt_domain::models::settings::revision::UserSettingsRevision> for UserSettingsRevisionDto {
    fn from(revision: tt_domain::models::settings::revision::UserSettingsRevision) -> Self {
        Self {
            hash_algorithm: revision.hash_algorithm,
            settings_hash: revision.settings_hash,
            section_hashes: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitSettingsSectionsRequestDto {
    #[serde(default)]
    pub sections: BTreeMap<String, serde_json::Value>,
    pub expected_section_hashes: BTreeMap<String, String>,
    #[serde(default)]
    pub persona_updates: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserSettingsSaveResultDto {
    pub result: String,
    pub tauritavern_settings_revision: UserSettingsRevisionDto,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub persona_errors: std::collections::BTreeMap<String, String>,
}

pub type CommitSettingsSectionsResultDto = UserSettingsSaveResultDto;

/// Already encoded legacy /api/settings/get response. The cache shares these bytes.
#[derive(Clone)]
pub struct SettingsJsonDto {
    pub bytes: std::sync::Arc<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SillyTavernSettingsResponseDto {
    pub settings: String,
    pub tauritavern_settings_revision: UserSettingsRevisionDto,
    pub koboldai_settings: Vec<String>,
    pub koboldai_setting_names: Vec<String>,
    pub world_names: Vec<String>,
    pub novelai_settings: Vec<String>,
    pub novelai_setting_names: Vec<String>,
    pub openai_settings: Vec<String>,
    pub openai_setting_names: Vec<String>,
    pub textgenerationwebui_presets: Vec<String>,
    pub textgenerationwebui_preset_names: Vec<String>,
    pub themes: Vec<Box<RawValue>>,
    #[serde(rename = "movingUIPresets")]
    pub moving_ui_presets: Vec<Box<RawValue>>,
    #[serde(rename = "quickReplyPresets")]
    pub quick_reply_presets: Vec<Box<RawValue>>,
    pub instruct: Vec<Box<RawValue>>,
    pub context: Vec<Box<RawValue>>,
    pub sysprompt: Vec<Box<RawValue>>,
    pub reasoning: Vec<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub preset_revisions: BTreeMap<String, BTreeMap<String, i64>>,
    pub enable_extensions: bool,
    pub enable_extensions_auto_update: bool,
    pub enable_accounts: bool,
}

impl From<TauriTavernSettings> for TauriTavernSettingsDto {
    fn from(settings: TauriTavernSettings) -> Self {
        Self {
            updates: AppUpdateSettingsDto::from(settings.updates),
            perf_profile: settings.perf_profile,
            chat_virtualization_enabled: settings.chat_virtualization_enabled,
            cold_swipes_enabled: settings.cold_swipes_enabled,
            codemirror_editor_enabled: settings.codemirror_editor_enabled,
            chat_backups: settings.chat_backups,
            close_to_tray_on_close: settings.close_to_tray_on_close,
            generation_notifications_enabled: settings.generation_notifications_enabled,
            request_proxy: settings.request_proxy,
            allow_keys_exposure: settings.allow_keys_exposure,
            avatar_persona_original_images_enabled: settings.avatar_persona_original_images_enabled,
            dev: DevLoggingSettingsDto::from(settings.dev),
            dynamic_theme: settings.dynamic_theme,
            models: settings.models,
            agent: settings.agent,
        }
    }
}

impl From<DevLoggingSettings> for DevLoggingSettingsDto {
    fn from(settings: DevLoggingSettings) -> Self {
        Self {
            frontend_console_capture: settings.frontend_console_capture,
            llm_api_keep: settings.effective_llm_api_keep(),
        }
    }
}

impl From<AppUpdateSettings> for AppUpdateSettingsDto {
    fn from(settings: AppUpdateSettings) -> Self {
        Self {
            channel: settings.channel,
            popup_enabled: settings.popup_enabled,
            dismissed_release_token: settings.startup_popup.dismissed_release_token,
        }
    }
}
