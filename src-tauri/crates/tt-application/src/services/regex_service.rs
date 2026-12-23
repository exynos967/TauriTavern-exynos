use std::sync::Arc;

use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::preset::PresetType;
use tt_domain::models::regex_script::{
    RegexExecutionOptions, RegexScript, RegexScriptScope, apply_regex_scripts,
};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;

use crate::errors::ApplicationError;

/// Key in `native_settings` storing native Global regex scripts.
pub const TAVERN_REGEX_GLOBAL_NATIVE_KEY: &str = "tavern_regex_global";

#[derive(Debug, Clone, Default)]
pub struct RegexQuery {
    pub scope: Option<RegexScriptScope>,
    pub enable_state: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScopedRegex {
    pub scope: RegexScriptScope,
    pub script: RegexScript,
}

/// Native 3-layer Regex service (Global -> Preset -> Character Scoped) backed by Rust repositories.
pub struct RegexService {
    settings_repository: Arc<dyn SettingsRepository>,
    character_repository: Arc<dyn CharacterRepository>,
    preset_repository: Arc<dyn PresetRepository>,
}

impl RegexService {
    pub fn new(
        settings_repository: Arc<dyn SettingsRepository>,
        character_repository: Arc<dyn CharacterRepository>,
        preset_repository: Arc<dyn PresetRepository>,
    ) -> Self {
        Self {
            settings_repository,
            character_repository,
            preset_repository,
        }
    }

    /// Checks SillyTavern's authoritative `extension_settings.character_allowed_regex` allowlist
    /// for a canonical character storage stem (matching both `<stem>.png` and `<stem>`).
    pub async fn is_character_regexes_enabled(
        &self,
        character_stem: &str,
    ) -> Result<bool, ApplicationError> {
        let stem = character_stem
            .trim()
            .strip_suffix(".png")
            .or_else(|| character_stem.trim().strip_suffix(".PNG"))
            .unwrap_or(character_stem.trim());
        if stem.is_empty() {
            return Ok(false);
        }
        let stored = match self.settings_repository.load_user_settings().await {
            Ok(stored) => stored,
            Err(tt_domain::errors::DomainError::NotFound(_)) => return Ok(false),
            Err(err) => return Err(ApplicationError::from(err)),
        };
        let allowed = stored
            .settings
            .get::<Vec<String>>(&["extension_settings", "character_allowed_regex"])
            .ok()
            .flatten()
            .unwrap_or_default();
        let expected_png = format!("{stem}.png");
        Ok(allowed
            .iter()
            .any(|entry| entry == &expected_png || entry == stem))
    }

    pub async fn get_global_regexes(&self) -> Result<Vec<RegexScript>, ApplicationError> {
        if let Some(raw) = self
            .settings_repository
            .load_native_json(TAVERN_REGEX_GLOBAL_NATIVE_KEY)
            .await?
        {
            return serde_json::from_str::<Vec<RegexScript>>(&raw).map_err(|err| {
                ApplicationError::InternalError(format!(
                    "Invalid stored global regex scripts: {err}"
                ))
            });
        }
        // Fallback read from existing ST user settings (`extension_settings.regex`) before first native save.
        let stored = match self.settings_repository.load_user_settings().await {
            Ok(stored) => stored,
            Err(tt_domain::errors::DomainError::NotFound(_)) => return Ok(Vec::new()),
            Err(err) => return Err(ApplicationError::from(err)),
        };
        let scripts = stored
            .settings
            .get::<Vec<RegexScript>>(&["extension_settings", "regex"])
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "Invalid legacy user settings `extension_settings.regex`: {err}"
                ))
            })?
            .unwrap_or_default();
        Ok(scripts)
    }

    pub async fn get_preset_regexes(
        &self,
        preset_name: &str,
    ) -> Result<Vec<RegexScript>, ApplicationError> {
        let name = preset_name.trim();
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let doc = match self
            .preset_repository
            .get_preset(name, &PresetType::OpenAI)
            .await?
        {
            Some(doc) => doc,
            None => match self
                .preset_repository
                .get_default_preset(name, &PresetType::OpenAI)
                .await?
            {
                Some(doc) => doc,
                None => return Ok(Vec::new()),
            },
        };
        let scripts = doc
            .get::<Vec<RegexScript>>(&["extensions", "regex_scripts"])
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "Invalid preset regex_scripts in `{name}`: {err}"
                ))
            })?
            .unwrap_or_default();
        Ok(scripts)
    }

    pub async fn get_character_regexes(
        &self,
        character_name: &str,
    ) -> Result<Vec<RegexScript>, ApplicationError> {
        let name = character_name.trim();
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let Some(character) = crate::services::prompt_template_service::load_optional_character(
            self.character_repository.as_ref(),
            name,
        )
        .await?
        else {
            return Ok(Vec::new());
        };
        let Some(raw_scripts) = character.data.extensions.get("regex_scripts") else {
            return Ok(Vec::new());
        };
        if raw_scripts.is_null() {
            return Ok(Vec::new());
        }
        serde_json::from_value::<Vec<RegexScript>>(raw_scripts.clone()).map_err(|err| {
            ApplicationError::ValidationError(format!(
                "Invalid character regex_scripts on `{name}`: {err}"
            ))
        })
    }

    /// Loads effective regex scripts across Global -> Preset -> Character Scoped in exact ST order.
    pub async fn list_effective_regexes(
        &self,
        character_name: Option<&str>,
        preset_name: Option<&str>,
        query: &RegexQuery,
    ) -> Result<Vec<ScopedRegex>, ApplicationError> {
        let mut out = Vec::new();
        let wants = |scope: RegexScriptScope| query.scope.is_none() || query.scope == Some(scope);

        if wants(RegexScriptScope::Global) {
            for script in self.get_global_regexes().await? {
                out.push(ScopedRegex {
                    scope: RegexScriptScope::Global,
                    script,
                });
            }
        }
        if wants(RegexScriptScope::Preset)
            && let Some(preset) = preset_name.filter(|s| !s.trim().is_empty())
        {
            for script in self.get_preset_regexes(preset).await? {
                out.push(ScopedRegex {
                    scope: RegexScriptScope::Preset,
                    script,
                });
            }
        }
        if wants(RegexScriptScope::Scoped)
            && let Some(ch) = character_name.filter(|s| !s.trim().is_empty())
        {
            for script in self.get_character_regexes(ch).await? {
                out.push(ScopedRegex {
                    scope: RegexScriptScope::Scoped,
                    script,
                });
            }
        }

        if let Some(enable_state) = query.enable_state.as_deref() {
            match enable_state.to_ascii_lowercase().as_str() {
                "enabled" => out.retain(|item| !item.script.disabled),
                "disabled" => out.retain(|item| item.script.disabled),
                _ => {}
            }
        }

        Ok(out)
    }

    /// Fast synchronous entry for `ContextCompilerService` using scripts loaded once per compile.
    pub fn apply_preloaded_scripts(
        scripts: &[RegexScript],
        text: &str,
        options: RegexExecutionOptions,
        macros: Option<&MacroEngine>,
    ) -> Result<String, ApplicationError> {
        if scripts.is_empty() || text.is_empty() {
            return Ok(text.to_string());
        }
        apply_regex_scripts(scripts, text, options, macros).map_err(ApplicationError::from)
    }
}
