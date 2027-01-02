pub mod repair;
pub mod revision;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::errors::DomainError;
use crate::models::request_proxy::{BypassRule, RequestProxy};
use crate::models::update::UpdateChannel;

fn default_perf_profile() -> String {
    "auto".to_string()
}

fn default_chat_virtualization_enabled() -> bool {
    true
}

fn default_llm_api_keep() -> u32 {
    5
}

fn default_avatar_persona_original_images_enabled() -> bool {
    false
}

fn default_codemirror_editor_enabled() -> bool {
    true
}

fn default_model_settings() -> ModelSettings {
    ModelSettings::default()
}

pub const MIN_LLM_API_KEEP: u32 = 1;
pub const DEFAULT_AGENT_RETENTION_KEEP_RECENT_TERMINAL_RUNS: u32 = 100;
pub const DEFAULT_AGENT_RETENTION_KEEP_FULL_RECENT_RUNS: u32 = 20;
pub const MAX_AGENT_RETENTION_KEEP_RUNS: u32 = 10_000;
pub const DEFAULT_CHAT_BACKUP_MAX_FILES_PER_PREFIX: i64 = 10;
pub const DEFAULT_CHAT_BACKUP_MAX_TOTAL_FILES: i64 = 200;
pub const DEFAULT_CHAT_BACKUP_MAX_TOTAL_BYTES: i64 = 256 * 1024 * 1024;
pub const DEFAULT_WORLD_COMPILER_LOCAL_EMBEDDING_MODEL: &str = "Qwen/Qwen3-Embedding-0.6B";
pub const DEFAULT_WORLD_COMPILER_OFFLINE_LLM_COMPILE_ENABLED: bool = true;
pub const DEFAULT_WORLD_COMPILER_AGENT_MAX_STEPS: u8 = 3;
pub const MIN_WORLD_COMPILER_AGENT_MAX_STEPS: u8 = 1;
pub const MAX_WORLD_COMPILER_AGENT_MAX_STEPS: u8 = 4;
pub const DEFAULT_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS: u32 = 32_000;
pub const MIN_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS: u32 = 2_000;
pub const DEFAULT_WORLD_COMPILER_AGENT_TIMEOUT_MS: u32 = 12_000;
pub const MIN_WORLD_COMPILER_AGENT_TIMEOUT_MS: u32 = 2_000;
pub const MAX_WORLD_COMPILER_AGENT_TIMEOUT_MS: u32 = 60_000;
pub const DEFAULT_WORLD_COMPILER_VECTOR_TOP_K: u16 = 32;
pub const MIN_WORLD_COMPILER_VECTOR_TOP_K: u16 = 8;
pub const MAX_WORLD_COMPILER_VECTOR_TOP_K: u16 = 128;
pub const DEFAULT_WORLD_COMPILER_VECTOR_MIN_SCORE: f32 = 0.35;
pub const MIN_WORLD_COMPILER_VECTOR_MIN_SCORE: f32 = 0.10;
pub const MAX_WORLD_COMPILER_VECTOR_MIN_SCORE: f32 = 0.90;

fn default_agent_retention_keep_recent_terminal_runs() -> u32 {
    DEFAULT_AGENT_RETENTION_KEEP_RECENT_TERMINAL_RUNS
}

fn default_agent_retention_keep_full_recent_runs() -> u32 {
    DEFAULT_AGENT_RETENTION_KEEP_FULL_RECENT_RUNS
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum PromptCacheTtl {
    #[serde(rename = "off")]
    #[default]
    Off,
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeModelSettings {
    #[serde(default)]
    pub prompt_cache_ttl: PromptCacheTtl,
}

impl Default for ClaudeModelSettings {
    fn default() -> Self {
        Self {
            prompt_cache_ttl: PromptCacheTtl::Off,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelSettings {
    #[serde(default)]
    pub claude: ClaudeModelSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DynamicThemeSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub day_theme: String,
    #[serde(default)]
    pub night_theme: String,
    #[serde(default)]
    pub wallpaper_enabled: bool,
    #[serde(default)]
    pub day_wallpaper: String,
    #[serde(default)]
    pub night_wallpaper: String,
}

fn default_close_to_tray_on_close() -> bool {
    true
}

fn default_generation_notifications_enabled() -> bool {
    true
}

fn default_update_popup_enabled() -> bool {
    true
}

fn default_request_proxy_bypass() -> Vec<String> {
    vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
        "10.0.0.0/8".to_string(),
        "172.16.0.0/12".to_string(),
        "192.168.0.0/16".to_string(),
        "169.254.0.0/16".to_string(),
        ".local".to_string(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestProxySettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_request_proxy_bypass")]
    pub bypass: Vec<String>,
}

impl Default for RequestProxySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            bypass: default_request_proxy_bypass(),
        }
    }
}

impl RequestProxySettings {
    pub fn proxy(&self) -> Result<Option<RequestProxy>, DomainError> {
        if !self.enabled {
            return Ok(None);
        }
        Ok(Some(RequestProxy {
            server: self.server()?,
            bypass: self
                .bypass_entries()
                .map(str::parse)
                .collect::<Result<_, _>>()?,
        }))
    }

    pub fn take_invalid_bypass(&mut self) -> Vec<String> {
        let (valid, invalid) = self
            .bypass_entries()
            .map(str::to_owned)
            .partition(|entry| entry.parse::<BypassRule>().is_ok());
        self.bypass = valid;
        invalid
    }

    fn bypass_entries(&self) -> impl Iterator<Item = &str> {
        self.bypass
            .iter()
            .flat_map(|line| line.split(','))
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
    }

    /// A URL without a scheme, including `host:port`, names an HTTP proxy.
    fn server(&self) -> Result<Url, DomainError> {
        let url = self.url.trim();
        if url.is_empty() {
            return Err(DomainError::InvalidData(
                "Request proxy URL is required".to_string(),
            ));
        }

        let proxy_url = Url::parse(url)
            .ok()
            .filter(Url::has_host)
            .map_or_else(|| Url::parse(&format!("http://{url}")), Ok)
            .map_err(|error| {
                DomainError::InvalidData(format!("Invalid request proxy URL: {error}"))
            })?;
        if !matches!(
            proxy_url.scheme(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        ) {
            return Err(DomainError::InvalidData(
                "Request proxy URL must use http, https, socks4, socks4a, socks5, or socks5h"
                    .to_string(),
            ));
        }
        if !matches!(proxy_url.path(), "" | "/")
            || proxy_url.query().is_some()
            || proxy_url.fragment().is_some()
        {
            return Err(DomainError::InvalidData(
                "Request proxy URL must not include a path, query, or fragment".to_string(),
            ));
        }
        Ok(proxy_url)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevLoggingSettings {
    #[serde(default)]
    pub frontend_console_capture: bool,
    #[serde(default = "default_llm_api_keep")]
    pub llm_api_keep: u32,
}

impl Default for DevLoggingSettings {
    fn default() -> Self {
        Self {
            frontend_console_capture: false,
            llm_api_keep: default_llm_api_keep(),
        }
    }
}

impl DevLoggingSettings {
    pub fn effective_llm_api_keep(&self) -> u32 {
        self.llm_api_keep.max(MIN_LLM_API_KEEP)
    }

    pub fn is_valid_llm_api_keep(value: u32) -> bool {
        value >= MIN_LLM_API_KEEP
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentSettings {
    #[serde(default)]
    pub retention: AgentRunRetentionSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunRetentionSettings {
    #[serde(default)]
    pub auto_prune_enabled: bool,
    #[serde(default = "default_agent_retention_keep_recent_terminal_runs")]
    pub keep_recent_terminal_runs: u32,
    #[serde(default = "default_agent_retention_keep_full_recent_runs")]
    pub keep_full_recent_runs: u32,
}

impl Default for AgentRunRetentionSettings {
    fn default() -> Self {
        Self {
            auto_prune_enabled: false,
            keep_recent_terminal_runs: DEFAULT_AGENT_RETENTION_KEEP_RECENT_TERMINAL_RUNS,
            keep_full_recent_runs: DEFAULT_AGENT_RETENTION_KEEP_FULL_RECENT_RUNS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRunRetentionSettingsValidationError {
    KeepRecentTerminalRunsOutOfRange,
    KeepFullRecentRunsOutOfRange,
}

impl AgentRunRetentionSettingsValidationError {
    pub fn message(self) -> String {
        match self {
            Self::KeepRecentTerminalRunsOutOfRange => format!(
                "agent.retention_keep_recent_terminal_runs_invalid: keep_recent_terminal_runs must be between 0 and {MAX_AGENT_RETENTION_KEEP_RUNS}"
            ),
            Self::KeepFullRecentRunsOutOfRange => {
                "agent.retention_keep_full_recent_runs_invalid: keep_full_recent_runs must be between 0 and keep_recent_terminal_runs"
                    .to_string()
            }
        }
    }
}

impl AgentRunRetentionSettings {
    pub fn validate(&self) -> Result<(), AgentRunRetentionSettingsValidationError> {
        if !Self::is_valid_keep_runs(self.keep_recent_terminal_runs) {
            return Err(AgentRunRetentionSettingsValidationError::KeepRecentTerminalRunsOutOfRange);
        }

        if !Self::is_valid_full_retention(
            self.keep_full_recent_runs,
            self.keep_recent_terminal_runs,
        ) {
            return Err(AgentRunRetentionSettingsValidationError::KeepFullRecentRunsOutOfRange);
        }

        Ok(())
    }

    pub fn is_valid_keep_runs(value: u32) -> bool {
        value <= MAX_AGENT_RETENTION_KEEP_RUNS
    }

    pub fn is_valid_full_retention(
        keep_full_recent_runs: u32,
        keep_recent_terminal_runs: u32,
    ) -> bool {
        keep_full_recent_runs <= keep_recent_terminal_runs
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatBackupSettings {
    #[serde(default = "default_chat_backup_automatic_enabled")]
    pub automatic_enabled: bool,
    #[serde(default = "default_chat_backup_zstd_compression_enabled")]
    pub zstd_compression_enabled: bool,
    #[serde(default = "default_chat_backup_max_files_per_prefix")]
    pub max_files_per_prefix: i64,
    #[serde(default = "default_chat_backup_max_total_files")]
    pub max_total_files: i64,
    #[serde(default = "default_chat_backup_max_total_bytes")]
    pub max_total_bytes: i64,
}

impl Default for ChatBackupSettings {
    fn default() -> Self {
        Self {
            automatic_enabled: default_chat_backup_automatic_enabled(),
            zstd_compression_enabled: default_chat_backup_zstd_compression_enabled(),
            max_files_per_prefix: default_chat_backup_max_files_per_prefix(),
            max_total_files: default_chat_backup_max_total_files(),
            max_total_bytes: default_chat_backup_max_total_bytes(),
        }
    }
}

impl ChatBackupSettings {
    pub fn validate(&self) -> Result<(), ChatBackupSettingsValidationError> {
        for (field, value) in [
            ("max_files_per_prefix", self.max_files_per_prefix),
            ("max_total_files", self.max_total_files),
            ("max_total_bytes", self.max_total_bytes),
        ] {
            if value < -1 {
                return Err(ChatBackupSettingsValidationError { field });
            }
        }

        Ok(())
    }

    pub fn history_disabled(&self) -> bool {
        self.max_files_per_prefix == 0 || self.max_total_files == 0 || self.max_total_bytes == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatBackupSettingsValidationError {
    field: &'static str,
}

impl ChatBackupSettingsValidationError {
    pub fn message(self) -> String {
        format!(
            "chat_backups.{}_invalid: {} must be -1, 0, or a positive integer",
            self.field, self.field
        )
    }
}

fn default_chat_backup_automatic_enabled() -> bool {
    true
}

fn default_chat_backup_zstd_compression_enabled() -> bool {
    true
}

fn default_chat_backup_max_files_per_prefix() -> i64 {
    DEFAULT_CHAT_BACKUP_MAX_FILES_PER_PREFIX
}

fn default_chat_backup_max_total_files() -> i64 {
    DEFAULT_CHAT_BACKUP_MAX_TOTAL_FILES
}

fn default_chat_backup_max_total_bytes() -> i64 {
    DEFAULT_CHAT_BACKUP_MAX_TOTAL_BYTES
}

fn default_world_compiler_auto_vector_index_enabled() -> bool {
    true
}

fn default_world_compiler_local_embedding_model() -> String {
    DEFAULT_WORLD_COMPILER_LOCAL_EMBEDDING_MODEL.to_string()
}

fn default_world_compiler_adaptive_agent_enabled() -> bool {
    true
}

fn default_world_compiler_offline_llm_compile_enabled() -> bool {
    DEFAULT_WORLD_COMPILER_OFFLINE_LLM_COMPILE_ENABLED
}

fn default_world_compiler_agent_max_steps() -> u8 {
    DEFAULT_WORLD_COMPILER_AGENT_MAX_STEPS
}

fn default_world_compiler_agent_max_total_tokens() -> u32 {
    DEFAULT_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS
}

fn default_world_compiler_agent_timeout_ms() -> u32 {
    DEFAULT_WORLD_COMPILER_AGENT_TIMEOUT_MS
}

fn default_world_compiler_vector_top_k() -> u16 {
    DEFAULT_WORLD_COMPILER_VECTOR_TOP_K
}

fn default_world_compiler_vector_min_score() -> f32 {
    DEFAULT_WORLD_COMPILER_VECTOR_MIN_SCORE
}

/// Non-secret routing information. The credential lives in an endpoint-specific vault slot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorldCompilerApi {
    pub base_url: String,
    pub model: String,
    pub secret_id: String,
    pub embedding_model: Option<String>,
}

impl WorldCompilerApi {
    pub fn normalize(&mut self) -> Result<Url, DomainError> {
        let mut url = crate::models::endpoint_url::parse_user_http_endpoint(&self.base_url)?;
        if url.path() == "/" {
            url.set_path("/v1");
        }
        if url.path().ends_with("/chat/completions") || url.path().ends_with("/embeddings") {
            return Err(DomainError::InvalidData(
                "Expected an API base URL, not an operation URL".into(),
            ));
        }
        self.base_url = url.to_string();
        self.model = self.model.trim().to_owned();
        self.secret_id = self.secret_id.trim().to_owned();
        if let Some(model) = &mut self.embedding_model {
            *model = model.trim().to_owned();
        }
        if std::iter::once(&self.model)
            .chain(self.embedding_model.iter())
            .any(|model| model.is_empty() || model.contains(char::is_control))
        {
            return Err(DomainError::InvalidData(
                "World compiler model ID is missing or invalid".into(),
            ));
        }
        Ok(url)
    }

    pub fn secret_slot(&self) -> String {
        format!(
            "api_key_world_compiler_{}",
            crate::models::world_info::distill::sha256_hex(&self.base_url)
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldCompilerEmbeddingSource {
    #[default]
    Remote,
    Local,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorldCompilerSettings {
    #[serde(default)]
    pub embedding_source: WorldCompilerEmbeddingSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<WorldCompilerApi>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default = "default_world_compiler_auto_vector_index_enabled")]
    pub auto_vector_index_enabled: bool,
    #[serde(default = "default_world_compiler_local_embedding_model")]
    pub local_embedding_model: String,
    #[serde(default = "default_world_compiler_adaptive_agent_enabled")]
    pub adaptive_retrieval_agent_enabled: bool,
    #[serde(default = "default_world_compiler_offline_llm_compile_enabled")]
    pub offline_llm_compile_enabled: bool,
    #[serde(default = "default_world_compiler_agent_max_steps")]
    pub agent_max_steps: u8,
    #[serde(default = "default_world_compiler_agent_max_total_tokens")]
    pub agent_max_total_tokens: u32,
    #[serde(default = "default_world_compiler_agent_timeout_ms")]
    pub agent_timeout_ms: u32,
    #[serde(default = "default_world_compiler_vector_top_k")]
    pub vector_top_k: u16,
    #[serde(default = "default_world_compiler_vector_min_score")]
    pub vector_min_score: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model_override: Option<String>,
}

impl Default for WorldCompilerSettings {
    fn default() -> Self {
        Self {
            embedding_source: WorldCompilerEmbeddingSource::Remote,
            api: None,
            mode: None,
            auto_vector_index_enabled: default_world_compiler_auto_vector_index_enabled(),
            local_embedding_model: default_world_compiler_local_embedding_model(),
            adaptive_retrieval_agent_enabled: default_world_compiler_adaptive_agent_enabled(),
            offline_llm_compile_enabled: default_world_compiler_offline_llm_compile_enabled(),
            agent_max_steps: default_world_compiler_agent_max_steps(),
            agent_max_total_tokens: default_world_compiler_agent_max_total_tokens(),
            agent_timeout_ms: default_world_compiler_agent_timeout_ms(),
            vector_top_k: default_world_compiler_vector_top_k(),
            vector_min_score: default_world_compiler_vector_min_score(),
            agent_model_override: None,
        }
    }
}

impl WorldCompilerSettings {
    pub fn normalize_mode(raw: &str) -> Option<&'static str> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("legacy") {
            Some("legacy")
        } else if trimmed.eq_ignore_ascii_case("compiler_local") {
            Some("compiler_local")
        } else if trimmed.eq_ignore_ascii_case("compiler_llm") {
            Some("compiler_llm")
        } else {
            None
        }
    }

    pub fn is_valid_agent_max_steps(v: u8) -> bool {
        (MIN_WORLD_COMPILER_AGENT_MAX_STEPS..=MAX_WORLD_COMPILER_AGENT_MAX_STEPS).contains(&v)
    }

    pub fn is_valid_agent_max_total_tokens(v: u32) -> bool {
        v >= MIN_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS
    }

    pub fn is_valid_agent_timeout_ms(v: u32) -> bool {
        (MIN_WORLD_COMPILER_AGENT_TIMEOUT_MS..=MAX_WORLD_COMPILER_AGENT_TIMEOUT_MS).contains(&v)
    }

    pub fn is_valid_vector_top_k(v: u16) -> bool {
        (MIN_WORLD_COMPILER_VECTOR_TOP_K..=MAX_WORLD_COMPILER_VECTOR_TOP_K).contains(&v)
    }

    pub fn is_valid_vector_min_score(v: f32) -> bool {
        v.is_finite()
            && (MIN_WORLD_COMPILER_VECTOR_MIN_SCORE..=MAX_WORLD_COMPILER_VECTOR_MIN_SCORE)
                .contains(&v)
    }

    pub fn normalize_optional_model_override(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TauriTavernSettings {
    #[serde(default)]
    pub updates: AppUpdateSettings,
    #[serde(default = "default_perf_profile")]
    pub perf_profile: String,
    #[serde(default = "default_chat_virtualization_enabled")]
    pub chat_virtualization_enabled: bool,
    #[serde(default)]
    pub cold_swipes_enabled: bool,
    #[serde(default = "default_codemirror_editor_enabled")]
    pub codemirror_editor_enabled: bool,
    #[serde(default)]
    pub chat_backups: ChatBackupSettings,
    #[serde(default = "default_close_to_tray_on_close")]
    pub close_to_tray_on_close: bool,
    #[serde(default = "default_generation_notifications_enabled")]
    pub generation_notifications_enabled: bool,
    #[serde(default)]
    pub request_proxy: RequestProxySettings,
    #[serde(default)]
    pub allow_keys_exposure: bool,
    /// When enabled, `/thumbnail?type=avatar|persona` serves original images instead of
    /// cached/generated thumbnails. Background thumbnails are intentionally unaffected.
    #[serde(default = "default_avatar_persona_original_images_enabled")]
    pub avatar_persona_original_images_enabled: bool,
    #[serde(default)]
    pub dev: DevLoggingSettings,
    #[serde(default)]
    pub dynamic_theme: DynamicThemeSettings,
    #[serde(default = "default_model_settings")]
    pub models: ModelSettings,
    #[serde(default)]
    pub agent: AgentSettings,
    #[serde(default)]
    pub world_compiler: WorldCompilerSettings,
    /// iOS-only distribution policy (profile + capability overrides).
    ///
    /// NOTE: This field is intentionally stored as raw JSON to ensure:
    /// - desktop builds can load settings exported from iOS even if the policy schema changes
    /// - iOS builds can validate the schema strictly at runtime (fail-fast) without forcing
    ///   non-iOS platforms to parse/apply it.
    #[serde(default)]
    pub ios_policy: Option<Value>,
}

impl Default for TauriTavernSettings {
    fn default() -> Self {
        Self {
            updates: AppUpdateSettings::default(),
            perf_profile: default_perf_profile(),
            chat_virtualization_enabled: default_chat_virtualization_enabled(),
            cold_swipes_enabled: false,
            codemirror_editor_enabled: default_codemirror_editor_enabled(),
            chat_backups: ChatBackupSettings::default(),
            close_to_tray_on_close: default_close_to_tray_on_close(),
            generation_notifications_enabled: default_generation_notifications_enabled(),
            request_proxy: RequestProxySettings::default(),
            allow_keys_exposure: false,
            avatar_persona_original_images_enabled: default_avatar_persona_original_images_enabled(
            ),
            dev: DevLoggingSettings::default(),
            dynamic_theme: DynamicThemeSettings::default(),
            models: default_model_settings(),
            agent: AgentSettings::default(),
            world_compiler: WorldCompilerSettings::default(),
            ios_policy: None,
        }
    }
}

impl TauriTavernSettings {
    /// Deserializes settings while keeping backward compatibility with older
    /// `tauritavern-settings.json` schemas.
    pub fn from_json_value_with_compat(mut value: Value) -> Result<Self, serde_json::Error> {
        if let Value::Object(map) = &mut value {
            // Migration: `avatar_persona_thumbnails_enabled` (legacy, default true) ->
            // `avatar_persona_original_images_enabled` (current, default false).
            //
            // The meaning is inverted: originals_enabled = !thumbnails_enabled.
            if !map.contains_key("avatar_persona_original_images_enabled") {
                let legacy_value = map.get("avatar_persona_thumbnails_enabled").cloned();
                if let Some(legacy_value) = legacy_value {
                    let thumbnails_enabled: bool = serde_json::from_value(legacy_value)?;
                    map.insert(
                        "avatar_persona_original_images_enabled".to_string(),
                        Value::Bool(!thumbnails_enabled),
                    );
                }
            }
        }

        serde_json::from_value(value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppUpdateSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<UpdateChannel>,
    #[serde(default = "default_update_popup_enabled")]
    pub popup_enabled: bool,
    /// Always written: older builds cannot load settings without it.
    #[serde(default)]
    pub startup_popup: StartupUpdatePopupSettings,
}

impl Default for AppUpdateSettings {
    fn default() -> Self {
        Self {
            channel: None,
            popup_enabled: default_update_popup_enabled(),
            startup_popup: StartupUpdatePopupSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StartupUpdatePopupSettings {
    pub dismissed_release_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsSnapshot {
    pub date: i64,
    pub name: String,
    pub size: u64,
}

#[cfg(test)]
mod tests {
    use super::{
        AgentRunRetentionSettings, DEFAULT_AGENT_RETENTION_KEEP_FULL_RECENT_RUNS,
        DEFAULT_AGENT_RETENTION_KEEP_RECENT_TERMINAL_RUNS,
        DEFAULT_CHAT_BACKUP_MAX_FILES_PER_PREFIX, DEFAULT_CHAT_BACKUP_MAX_TOTAL_BYTES,
        DEFAULT_CHAT_BACKUP_MAX_TOTAL_FILES, DEFAULT_WORLD_COMPILER_AGENT_MAX_STEPS,
        DEFAULT_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS, DEFAULT_WORLD_COMPILER_AGENT_TIMEOUT_MS,
        DEFAULT_WORLD_COMPILER_LOCAL_EMBEDDING_MODEL,
        DEFAULT_WORLD_COMPILER_OFFLINE_LLM_COMPILE_ENABLED,
        DEFAULT_WORLD_COMPILER_VECTOR_MIN_SCORE, DEFAULT_WORLD_COMPILER_VECTOR_TOP_K,
        MAX_AGENT_RETENTION_KEEP_RUNS, MAX_WORLD_COMPILER_AGENT_MAX_STEPS,
        MAX_WORLD_COMPILER_AGENT_TIMEOUT_MS, MAX_WORLD_COMPILER_VECTOR_MIN_SCORE,
        MAX_WORLD_COMPILER_VECTOR_TOP_K, MIN_WORLD_COMPILER_AGENT_MAX_STEPS,
        MIN_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS, MIN_WORLD_COMPILER_AGENT_TIMEOUT_MS,
        MIN_WORLD_COMPILER_VECTOR_MIN_SCORE, MIN_WORLD_COMPILER_VECTOR_TOP_K, TauriTavernSettings,
        WorldCompilerSettings,
    };

    #[test]
    fn avatar_persona_original_images_enabled_migrates_legacy_thumbnail_setting() {
        let settings = TauriTavernSettings::from_json_value_with_compat(
            serde_json::json!({"avatar_persona_thumbnails_enabled":false}),
        )
        .expect("parse settings");

        assert!(settings.avatar_persona_original_images_enabled);
    }

    #[test]
    fn new_settings_default_when_loading_older_settings() {
        let settings = TauriTavernSettings::from_json_value_with_compat(serde_json::json!({
            "embedded_runtime_profile": "auto",
            "updates":{"startup_popup":{"dismissed_release_token":null}}
        }))
        .expect("parse settings");

        assert!(settings.updates.popup_enabled);
        assert!(settings.chat_virtualization_enabled);
        assert!(settings.codemirror_editor_enabled);
        assert!(!settings.agent.retention.auto_prune_enabled);
        assert_eq!(
            settings.agent.retention.keep_recent_terminal_runs,
            DEFAULT_AGENT_RETENTION_KEEP_RECENT_TERMINAL_RUNS
        );
        assert_eq!(
            settings.agent.retention.keep_full_recent_runs,
            DEFAULT_AGENT_RETENTION_KEEP_FULL_RECENT_RUNS
        );
    }

    #[test]
    fn chat_backup_settings_default_missing_nested_fields() {
        let defaults = TauriTavernSettings::default().chat_backups;
        assert!(defaults.automatic_enabled);
        assert!(defaults.zstd_compression_enabled);
        assert_eq!(defaults.max_files_per_prefix, 10);
        assert_eq!(defaults.max_total_files, 200);
        assert_eq!(defaults.max_total_bytes, 256 * 1024 * 1024);
        assert_eq!(
            defaults.max_files_per_prefix,
            DEFAULT_CHAT_BACKUP_MAX_FILES_PER_PREFIX
        );
        assert_eq!(
            defaults.max_total_files,
            DEFAULT_CHAT_BACKUP_MAX_TOTAL_FILES
        );
        assert_eq!(
            defaults.max_total_bytes,
            DEFAULT_CHAT_BACKUP_MAX_TOTAL_BYTES
        );

        let settings = TauriTavernSettings::from_json_value_with_compat(serde_json::json!({
            "chat_backups":{"max_total_files":12}
        }))
        .expect("parse settings");

        assert!(settings.chat_backups.automatic_enabled);
        assert!(settings.chat_backups.zstd_compression_enabled);
        assert_eq!(
            settings.chat_backups.max_files_per_prefix,
            DEFAULT_CHAT_BACKUP_MAX_FILES_PER_PREFIX
        );
        assert_eq!(settings.chat_backups.max_total_files, 12);
        assert_eq!(
            settings.chat_backups.max_total_bytes,
            DEFAULT_CHAT_BACKUP_MAX_TOTAL_BYTES
        );

        let legacy_disabled_zstd =
            TauriTavernSettings::from_json_value_with_compat(serde_json::json!({
                "chat_backups":{"zstd_compression_enabled":false}
            }))
            .expect("parse legacy settings with zstd_compression_enabled=false");
        assert!(!legacy_disabled_zstd.chat_backups.zstd_compression_enabled);
        assert_eq!(
            legacy_disabled_zstd.chat_backups.max_files_per_prefix,
            DEFAULT_CHAT_BACKUP_MAX_FILES_PER_PREFIX
        );
        assert_eq!(
            legacy_disabled_zstd.chat_backups.max_total_files,
            DEFAULT_CHAT_BACKUP_MAX_TOTAL_FILES
        );
        assert_eq!(
            legacy_disabled_zstd.chat_backups.max_total_bytes,
            DEFAULT_CHAT_BACKUP_MAX_TOTAL_BYTES
        );
    }

    #[test]
    fn chat_backup_settings_accept_documented_sentinels_and_reject_lower_values() {
        let mut settings = TauriTavernSettings::default().chat_backups;

        settings.max_files_per_prefix = -1;
        settings.max_total_files = 0;
        settings.max_total_bytes = 1;
        settings
            .validate()
            .expect("accept -1, 0, and positive limits");
        assert!(settings.history_disabled());

        settings.max_total_files = -2;
        let error = settings.validate().expect_err("reject values below -1");
        assert!(error.message().contains("max_total_files"));
    }

    #[test]
    fn agent_retention_validation_caps_run_counts_and_requires_full_subset() {
        assert!(AgentRunRetentionSettings::is_valid_keep_runs(0));
        assert!(AgentRunRetentionSettings::is_valid_keep_runs(
            MAX_AGENT_RETENTION_KEEP_RUNS
        ));
        assert!(!AgentRunRetentionSettings::is_valid_keep_runs(
            MAX_AGENT_RETENTION_KEEP_RUNS + 1
        ));

        assert!(AgentRunRetentionSettings::is_valid_full_retention(20, 100));
        assert!(AgentRunRetentionSettings::is_valid_full_retention(0, 0));
        assert!(!AgentRunRetentionSettings::is_valid_full_retention(21, 20));
    }

    #[test]
    fn world_compiler_settings_default_when_missing_or_partial() {
        let legacy = TauriTavernSettings::from_json_value_with_compat(serde_json::json!({
            "perf_profile": "auto"
        }))
        .expect("parse legacy settings without world_compiler");

        assert_eq!(legacy.world_compiler, WorldCompilerSettings::default());
        assert_eq!(
            legacy.world_compiler.embedding_source,
            super::WorldCompilerEmbeddingSource::Remote
        );
        assert_eq!(legacy.world_compiler.mode, None);
        assert!(legacy.world_compiler.auto_vector_index_enabled);
        assert_eq!(
            legacy.world_compiler.local_embedding_model,
            DEFAULT_WORLD_COMPILER_LOCAL_EMBEDDING_MODEL
        );
        assert!(legacy.world_compiler.adaptive_retrieval_agent_enabled);
        assert_eq!(
            legacy.world_compiler.offline_llm_compile_enabled,
            DEFAULT_WORLD_COMPILER_OFFLINE_LLM_COMPILE_ENABLED
        );
        assert!(legacy.world_compiler.offline_llm_compile_enabled);
        assert_eq!(legacy.world_compiler.agent_max_steps, 3);
        assert_eq!(
            legacy.world_compiler.agent_max_steps,
            DEFAULT_WORLD_COMPILER_AGENT_MAX_STEPS
        );
        assert_eq!(legacy.world_compiler.agent_max_total_tokens, 32_000);
        assert_eq!(
            legacy.world_compiler.agent_max_total_tokens,
            DEFAULT_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS
        );
        assert_eq!(legacy.world_compiler.agent_timeout_ms, 12_000);
        assert_eq!(
            legacy.world_compiler.agent_timeout_ms,
            DEFAULT_WORLD_COMPILER_AGENT_TIMEOUT_MS
        );
        assert_eq!(
            legacy.world_compiler.vector_top_k,
            DEFAULT_WORLD_COMPILER_VECTOR_TOP_K
        );
        assert_eq!(
            legacy.world_compiler.vector_min_score,
            DEFAULT_WORLD_COMPILER_VECTOR_MIN_SCORE
        );
        assert_eq!(legacy.world_compiler.agent_model_override, None);

        let serialized = serde_json::to_value(&legacy.world_compiler).expect("serialize defaults");
        assert!(serialized.get("mode").is_none());
        assert!(serialized.get("agent_model_override").is_none());

        let partial = TauriTavernSettings::from_json_value_with_compat(serde_json::json!({
            "world_compiler": {
                "mode": "compiler_local",
                "vector_top_k": 48
            }
        }))
        .expect("parse partial world_compiler settings");

        assert_eq!(
            partial.world_compiler.mode.as_deref(),
            Some("compiler_local")
        );
        assert_eq!(partial.world_compiler.vector_top_k, 48);
        assert!(partial.world_compiler.auto_vector_index_enabled);
        assert_eq!(
            partial.world_compiler.local_embedding_model,
            DEFAULT_WORLD_COMPILER_LOCAL_EMBEDDING_MODEL
        );
        assert!(partial.world_compiler.adaptive_retrieval_agent_enabled);
        assert!(partial.world_compiler.offline_llm_compile_enabled);
        assert_eq!(
            partial.world_compiler.agent_max_steps,
            DEFAULT_WORLD_COMPILER_AGENT_MAX_STEPS
        );
        assert_eq!(
            partial.world_compiler.agent_max_total_tokens,
            DEFAULT_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS
        );
        assert_eq!(
            partial.world_compiler.agent_timeout_ms,
            DEFAULT_WORLD_COMPILER_AGENT_TIMEOUT_MS
        );
        assert_eq!(
            partial.world_compiler.vector_min_score,
            DEFAULT_WORLD_COMPILER_VECTOR_MIN_SCORE
        );
        assert_eq!(partial.world_compiler.agent_model_override, None);

        let legacy_pre_offline_toggle =
            TauriTavernSettings::from_json_value_with_compat(serde_json::json!({
                "world_compiler": {
                    "mode": "compiler_llm",
                    "auto_vector_index_enabled": true,
                    "local_embedding_model": DEFAULT_WORLD_COMPILER_LOCAL_EMBEDDING_MODEL,
                    "adaptive_retrieval_agent_enabled": true,
                    "agent_max_steps": 3,
                    "agent_max_total_tokens": 12_000,
                    "agent_timeout_ms": 12_000,
                    "vector_top_k": 32,
                    "vector_min_score": 0.35
                }
            }))
            .expect("parse legacy world_compiler JSON missing offline_llm_compile_enabled");
        assert_eq!(
            legacy_pre_offline_toggle.world_compiler.embedding_source,
            super::WorldCompilerEmbeddingSource::Remote
        );
        assert_eq!(
            legacy_pre_offline_toggle
                .world_compiler
                .agent_max_total_tokens,
            12_000
        );
        assert!(
            legacy_pre_offline_toggle
                .world_compiler
                .offline_llm_compile_enabled
        );

        let explicit_disabled =
            TauriTavernSettings::from_json_value_with_compat(serde_json::json!({
                "world_compiler": {
                    "offline_llm_compile_enabled": false
                }
            }))
            .expect("parse world_compiler with offline_llm_compile_enabled=false");
        assert!(!explicit_disabled.world_compiler.offline_llm_compile_enabled);
    }

    #[test]
    fn world_compiler_validation_and_normalization_helpers_enforce_bounds() {
        assert_eq!(
            WorldCompilerSettings::normalize_mode(" legacy "),
            Some("legacy")
        );
        assert_eq!(
            WorldCompilerSettings::normalize_mode("COMPILER_LOCAL"),
            Some("compiler_local")
        );
        assert_eq!(
            WorldCompilerSettings::normalize_mode("Compiler_LLM"),
            Some("compiler_llm")
        );
        assert_eq!(WorldCompilerSettings::normalize_mode(""), None);
        assert_eq!(WorldCompilerSettings::normalize_mode("   "), None);
        assert_eq!(WorldCompilerSettings::normalize_mode("invalid"), None);

        assert!(!WorldCompilerSettings::is_valid_agent_max_steps(0));
        assert!(WorldCompilerSettings::is_valid_agent_max_steps(
            MIN_WORLD_COMPILER_AGENT_MAX_STEPS
        ));
        assert!(WorldCompilerSettings::is_valid_agent_max_steps(3));
        assert!(WorldCompilerSettings::is_valid_agent_max_steps(
            MAX_WORLD_COMPILER_AGENT_MAX_STEPS
        ));
        assert!(!WorldCompilerSettings::is_valid_agent_max_steps(
            MAX_WORLD_COMPILER_AGENT_MAX_STEPS + 1
        ));

        assert!(!WorldCompilerSettings::is_valid_agent_max_total_tokens(
            MIN_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS - 1
        ));
        assert!(WorldCompilerSettings::is_valid_agent_max_total_tokens(
            MIN_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS
        ));
        assert!(WorldCompilerSettings::is_valid_agent_max_total_tokens(
            DEFAULT_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS
        ));
        assert!(WorldCompilerSettings::is_valid_agent_max_total_tokens(
            256_000
        ));

        assert!(!WorldCompilerSettings::is_valid_agent_timeout_ms(
            MIN_WORLD_COMPILER_AGENT_TIMEOUT_MS - 1
        ));
        assert!(WorldCompilerSettings::is_valid_agent_timeout_ms(
            MIN_WORLD_COMPILER_AGENT_TIMEOUT_MS
        ));
        assert!(WorldCompilerSettings::is_valid_agent_timeout_ms(
            DEFAULT_WORLD_COMPILER_AGENT_TIMEOUT_MS
        ));
        assert!(WorldCompilerSettings::is_valid_agent_timeout_ms(
            MAX_WORLD_COMPILER_AGENT_TIMEOUT_MS
        ));
        assert!(!WorldCompilerSettings::is_valid_agent_timeout_ms(
            MAX_WORLD_COMPILER_AGENT_TIMEOUT_MS + 1
        ));

        assert!(!WorldCompilerSettings::is_valid_vector_top_k(
            MIN_WORLD_COMPILER_VECTOR_TOP_K - 1
        ));
        assert!(WorldCompilerSettings::is_valid_vector_top_k(
            MIN_WORLD_COMPILER_VECTOR_TOP_K
        ));
        assert!(WorldCompilerSettings::is_valid_vector_top_k(
            MAX_WORLD_COMPILER_VECTOR_TOP_K
        ));
        assert!(!WorldCompilerSettings::is_valid_vector_top_k(
            MAX_WORLD_COMPILER_VECTOR_TOP_K + 1
        ));

        assert!(!WorldCompilerSettings::is_valid_vector_min_score(0.09));
        assert!(WorldCompilerSettings::is_valid_vector_min_score(
            MIN_WORLD_COMPILER_VECTOR_MIN_SCORE
        ));
        assert!(WorldCompilerSettings::is_valid_vector_min_score(
            MAX_WORLD_COMPILER_VECTOR_MIN_SCORE
        ));
        assert!(!WorldCompilerSettings::is_valid_vector_min_score(0.91));
        assert!(!WorldCompilerSettings::is_valid_vector_min_score(f32::NAN));
        assert!(!WorldCompilerSettings::is_valid_vector_min_score(
            f32::INFINITY
        ));
        assert!(!WorldCompilerSettings::is_valid_vector_min_score(
            f32::NEG_INFINITY
        ));

        assert_eq!(
            WorldCompilerSettings::normalize_optional_model_override(""),
            None
        );
        assert_eq!(
            WorldCompilerSettings::normalize_optional_model_override("  \t\n "),
            None
        );
        assert_eq!(
            WorldCompilerSettings::normalize_optional_model_override("  gpt-4o-mini  "),
            Some("gpt-4o-mini".to_string())
        );
    }
}
