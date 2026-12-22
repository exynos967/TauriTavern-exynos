use std::sync::Arc;

use serde_json::{Map, Value};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::Character;
use tt_domain::models::preset::PresetType;
use tt_domain::models::tavern_helper::extract_preset_tavern_variables;
use tt_domain::models::world_info::WorldEntry;
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

use crate::errors::ApplicationError;
use crate::services::chat_payload_loader::load_chat_header_and_messages;

use super::PromptTemplateService;
use super::scope_coordinator::{
    resolve_canonical_openai_preset_name, resolve_registered_character_stem,
};

/// Shared authoritative reader for global worldbooks from `UserSettings`.
/// Reads the real nested frontend path `world_info_settings.world_info.globalSelect` first,
/// falling back to the legacy flat `world_info.globalSelect` only when the nested path is absent.
pub(crate) fn read_global_worldbooks_from_settings(doc: &JsonDocument) -> Vec<String> {
    if let Ok(Some(nested)) =
        doc.get::<Vec<String>>(&["world_info_settings", "world_info", "globalSelect"])
    {
        return nested;
    }
    doc.get::<Vec<String>>(&["world_info", "globalSelect"])
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub(super) async fn load_world_book_entries(
    world_info_repository: &dyn WorldInfoRepository,
    book: &str,
) -> Result<Vec<WorldEntry>, DomainError> {
    world_info_repository
        .list_entries(book)
        .await
        .map_err(|err| map_domain_error_with_locator("world info book", book, err))
}

pub(super) fn map_domain_error_with_locator(
    kind: &str,
    name: &str,
    err: DomainError,
) -> DomainError {
    let prefix = format!("Failed to load {kind} `{name}`");
    match err {
        DomainError::NotFound(msg) => DomainError::NotFound(format!("{prefix}: {msg}")),
        DomainError::InvalidData(msg) => DomainError::InvalidData(format!("{prefix}: {msg}")),
        DomainError::Unsupported(msg) => DomainError::Unsupported(format!("{prefix}: {msg}")),
        DomainError::Conflict(msg) => DomainError::Conflict(format!("{prefix}: {msg}")),
        DomainError::AuthenticationError(msg) => {
            DomainError::AuthenticationError(format!("{prefix}: {msg}"))
        }
        DomainError::Cancelled(msg) => DomainError::Cancelled(format!("{prefix}: {msg}")),
        DomainError::InternalError(msg) => DomainError::InternalError(format!("{prefix}: {msg}")),
        DomainError::Transient(msg) => DomainError::Transient(format!("{prefix}: {msg}")),
        DomainError::RateLimited { message } => DomainError::RateLimited {
            message: format!("{prefix}: {message}"),
        },
        other => DomainError::InternalError(format!("{prefix}: {other}")),
    }
}

pub(crate) async fn load_optional_character(
    character_repository: &dyn CharacterRepository,
    name: &str,
) -> Result<Option<Arc<Character>>, ApplicationError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.chars().any(char::is_control)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid character identifier: `{trimmed}`"
        )));
    }
    let candidate_stem = trimmed
        .strip_suffix(".png")
        .or_else(|| trimmed.strip_suffix(".PNG"))
        .unwrap_or(trimmed);
    if candidate_stem.is_empty()
        || candidate_stem == "."
        || candidate_stem == ".."
        || !tt_contracts::client_asset_paths::validate_path_segment(candidate_stem)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid character storage segment: `{trimmed}`"
        )));
    }
    match character_repository
        .find_shared_by_name(candidate_stem)
        .await
    {
        Ok(ch) => return Ok(Some(ch)),
        Err(DomainError::NotFound(_)) => {}
        Err(err) => {
            return Err(ApplicationError::from(map_domain_error_with_locator(
                "character",
                candidate_stem,
                err,
            )));
        }
    }
    let Some(stem) = resolve_registered_character_stem(character_repository, trimmed).await? else {
        return Ok(None);
    };
    match character_repository.find_shared_by_name(&stem).await {
        Ok(ch) => Ok(Some(ch)),
        Err(DomainError::NotFound(_)) => Ok(None),
        Err(err) => Err(ApplicationError::from(map_domain_error_with_locator(
            "character",
            &stem,
            err,
        ))),
    }
}

/// Loads authoritative QuickReply sets from SQLite (`quick_replies` table) indexed by set name
/// so `getqr(setName, label)` resolves real `qrList` entries rather than `quickReplyV2` settings.
pub(crate) async fn load_quick_replies_index(
    settings_repository: &dyn SettingsRepository,
) -> Value {
    let Ok(raw_sets) = settings_repository.get_quick_reply_presets().await else {
        return Value::Null;
    };
    let mut map = Map::new();
    for raw in raw_sets {
        let Ok(val) = serde_json::from_str::<Value>(raw.get()) else {
            continue;
        };
        if let Some(name) = val
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            map.insert(name.to_string(), val);
        }
    }
    Value::Object(map)
}

pub(crate) async fn load_preset_json_and_variables(
    preset_repository: &dyn PresetRepository,
    preset_name: &str,
) -> Result<(Value, Map<String, Value>), ApplicationError> {
    let doc = match preset_repository
        .get_preset(preset_name, &PresetType::OpenAI)
        .await?
    {
        Some(doc) => Some(doc),
        None => {
            preset_repository
                .get_default_preset(preset_name, &PresetType::OpenAI)
                .await?
        }
    };
    let Some(doc) = doc else {
        return Ok((Value::Null, Map::new()));
    };
    let raw: Value = serde_json::from_slice(&doc.to_vec()).map_err(|err| {
        ApplicationError::InternalError(format!("Invalid preset `{preset_name}` JSON: {err}"))
    })?;
    let vars = raw
        .as_object()
        .map(extract_preset_tavern_variables)
        .unwrap_or_default();
    Ok((raw, vars))
}

impl PromptTemplateService {
    pub(super) async fn load_shared_preset_and_qr(
        &self,
        preset_name: Option<&str>,
    ) -> Result<(Option<String>, Value, Map<String, Value>, Value), ApplicationError> {
        let resolved_preset_name = resolve_canonical_openai_preset_name(
            self.settings_repository.as_deref(),
            preset_name,
            None,
            false,
        )
        .await?;

        let (preset_json, preset_variables) = match (&self.preset_repository, &resolved_preset_name)
        {
            (Some(repo), Some(name)) => load_preset_json_and_variables(repo.as_ref(), name).await?,
            _ => (Value::Null, Map::new()),
        };

        let quick_replies_json = match &self.settings_repository {
            Some(repo) => load_quick_replies_index(repo.as_ref()).await,
            None => Value::Null,
        };

        Ok((
            resolved_preset_name,
            preset_json,
            preset_variables,
            quick_replies_json,
        ))
    }

    pub(super) async fn load_chat_history(
        &self,
        chat_ref: &AgentChatRef,
    ) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
        let (header, messages) = load_chat_header_and_messages(
            chat_ref,
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await?;
        let header_meta = header.and_then(|h| h.get("chat_metadata").cloned());
        Ok((header_meta, messages))
    }
}
