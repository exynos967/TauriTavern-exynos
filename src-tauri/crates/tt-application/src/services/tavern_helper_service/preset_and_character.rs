use serde_json::Value;
use tt_contracts::tavern_helper::TavernChatContextDto;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::preset::PresetType;

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::{
    character_scope_lock_key, preset_scope_lock_key, resolve_canonical_openai_preset_name,
};

use super::{TavernHelperService, require_character_name};

impl TavernHelperService {
    pub async fn get_preset(
        &self,
        ctx: &TavernChatContextDto,
        preset_name: Option<&str>,
    ) -> Result<Value, ApplicationError> {
        let target = preset_name
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("in_use"))
            .or_else(|| {
                ctx.preset_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                ApplicationError::ValidationError("presetName is required for getPreset".into())
            })?;
        let doc = match self
            .preset_repository
            .get_preset(target, &PresetType::OpenAI)
            .await?
        {
            Some(doc) => doc,
            None => self
                .preset_repository
                .get_default_preset(target, &PresetType::OpenAI)
                .await?
                .ok_or_else(|| {
                    ApplicationError::NotFound(format!("Preset `{target}` not found"))
                })?,
        };
        serde_json::from_slice(&doc.to_vec()).map_err(|err| {
            ApplicationError::InternalError(format!("Invalid preset `{target}` JSON: {err}"))
        })
    }

    pub async fn replace_preset(
        &self,
        ctx: &TavernChatContextDto,
        preset_name: Option<&str>,
        preset: Value,
    ) -> Result<Value, ApplicationError> {
        let explicit = preset_name
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("in_use"))
            .or_else(|| {
                ctx.preset_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let target = resolve_canonical_openai_preset_name(
            Some(self.settings_repository.as_ref()),
            explicit,
            None,
            false,
        )
        .await?
        .ok_or_else(|| {
            ApplicationError::ValidationError("presetName is required for replacePreset".into())
        })?;
        let _guard = self
            .host_scope_coordinator
            .lock_scope(&preset_scope_lock_key(&target))
            .await;
        if !preset.is_object() {
            return Err(ApplicationError::ValidationError(
                "Preset replacement payload must be a JSON object".into(),
            ));
        }
        let encoded = serde_json::to_vec(&preset).map_err(|err| {
            ApplicationError::InternalError(format!("Failed to serialize preset `{target}`: {err}"))
        })?;
        let doc = JsonDocument::parse(&encoded).map_err(|err| {
            ApplicationError::ValidationError(format!("Invalid preset JSON for `{target}`: {err}"))
        })?;
        self.preset_repository
            .save_preset(&target, &PresetType::OpenAI, doc)
            .await?;
        let _ = self.advance_scope_revision(&format!("preset:{target}"));
        Ok(preset)
    }

    pub async fn get_character(
        &self,
        ctx: &TavernChatContextDto,
        character_name: Option<&str>,
    ) -> Result<Value, ApplicationError> {
        let resolved_raw = match character_name
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("current"))
        {
            Some(explicit) => explicit.to_string(),
            None => require_character_name(ctx)?,
        };
        let resolved = self.resolve_trusted_character_stem(&resolved_raw).await?;
        let raw = self
            .character_repository
            .read_character_card_json(&resolved)
            .await?;
        serde_json::from_str(&raw).map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to parse character `{resolved}` JSON: {err}"
            ))
        })
    }

    pub async fn replace_character(
        &self,
        ctx: &TavernChatContextDto,
        character_name: Option<&str>,
        card: Value,
    ) -> Result<Value, ApplicationError> {
        let resolved_raw = match character_name
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("current"))
        {
            Some(explicit) => explicit.to_string(),
            None => require_character_name(ctx)?,
        };
        let resolved = self.resolve_trusted_character_stem(&resolved_raw).await?;
        let _guard = self
            .host_scope_coordinator
            .lock_scope(&character_scope_lock_key(&resolved))
            .await;
        if !card.is_object() {
            return Err(ApplicationError::ValidationError(
                "Character replacement payload must be a JSON object".into(),
            ));
        }
        let raw = serde_json::to_string(&card).map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to serialize character `{resolved}`: {err}"
            ))
        })?;
        self.character_repository
            .write_character_card_json(&resolved, &raw, None, None)
            .await?;
        let _ = self.advance_scope_revision(&format!("character:{resolved}"));
        Ok(card)
    }
}
