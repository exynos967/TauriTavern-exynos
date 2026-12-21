use serde_json::{Map, Value};
use tt_contracts::tavern_helper::{TavernChatContextDto, TavernVariableOptionDto};
use tt_domain::models::chat_state::validate_message_swipe_index;
use tt_domain::models::preset::PresetType;
use tt_domain::models::script::{ScriptKey, ScriptScopeKind};
use tt_domain::models::tavern_helper::{
    extract_character_tavern_variables, extract_preset_tavern_variables,
};

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::{
    persist_character_tavern_variables, persist_preset_tavern_variables,
    resolve_registered_character_stem,
};

use super::{TavernHelperService, resolve_message_target, resolve_target_swipe_id};

impl TavernHelperService {
    pub(super) async fn load_preset_variables(
        &self,
        preset_name: &str,
    ) -> Result<Map<String, Value>, ApplicationError> {
        let doc = match self
            .preset_repository
            .get_preset(preset_name, &PresetType::OpenAI)
            .await?
        {
            Some(doc) => doc,
            None => match self
                .preset_repository
                .get_default_preset(preset_name, &PresetType::OpenAI)
                .await?
            {
                Some(doc) => doc,
                None => return Ok(Map::new()),
            },
        };
        let raw_value: Value = serde_json::from_slice(&doc.to_vec()).map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to parse preset `{preset_name}` JSON: {err}"
            ))
        })?;
        Ok(raw_value
            .as_object()
            .map(extract_preset_tavern_variables)
            .unwrap_or_default())
    }

    pub(super) async fn save_preset_variables(
        &self,
        preset_name: &str,
        variables: &Map<String, Value>,
    ) -> Result<(), ApplicationError> {
        persist_preset_tavern_variables(self.preset_repository.as_ref(), preset_name, variables)
            .await
    }

    pub(super) async fn load_character_variables(
        &self,
        character_stem: &str,
    ) -> Result<Map<String, Value>, ApplicationError> {
        let Some(character) = crate::services::prompt_template_service::load_optional_character(
            self.character_repository.as_ref(),
            character_stem,
        )
        .await?
        else {
            return Ok(Map::new());
        };
        Ok(extract_character_tavern_variables(
            character.data.extensions.as_map(),
        ))
    }

    pub(super) async fn save_character_variables(
        &self,
        character_stem: &str,
        variables: &Map<String, Value>,
    ) -> Result<(), ApplicationError> {
        persist_character_tavern_variables(
            self.character_repository.as_ref(),
            character_stem,
            variables,
        )
        .await
    }

    pub(super) async fn load_script_variables(
        &self,
        key: &ScriptKey,
    ) -> Result<Map<String, Value>, ApplicationError> {
        self.script_repository.get_data(key).await?.ok_or_else(|| {
            ApplicationError::NotFound(format!(
                "Script `{}` is not registered in SQLite scripts table",
                key.canonical_instance_key()
            ))
        })
    }

    pub(super) async fn resolve_script_key(
        &self,
        ctx: &TavernChatContextDto,
        option: &TavernVariableOptionDto,
    ) -> Result<ScriptKey, ApplicationError> {
        let script_id = require_script_id(ctx, option)?;
        if let Some(scope) = option.script_scope_kind.or(ctx.script_scope_kind) {
            let raw_owner = option
                .script_owner_id
                .as_deref()
                .or(ctx.script_owner_id.as_deref())
                .unwrap_or_default();
            let owner = if scope == ScriptScopeKind::Character && !raw_owner.trim().is_empty() {
                resolve_registered_character_stem(self.character_repository.as_ref(), raw_owner)
                    .await?
                    .unwrap_or_else(|| raw_owner.trim().to_string())
            } else {
                raw_owner.to_string()
            };
            return Ok(ScriptKey::new(scope, owner, script_id)?);
        }

        // Deterministic scope resolution order when callers only provide `script_id`:
        // active character -> active preset -> global.
        if let Ok(stem) = self.resolve_context_character_stem(ctx).await
            && let Ok(key) = ScriptKey::new(ScriptScopeKind::Character, &stem, script_id)
            && self.script_repository.get(&key).await?.is_some()
        {
            return Ok(key);
        }
        if let Ok(preset) = self.resolve_context_preset_name(ctx).await
            && let Ok(key) = ScriptKey::new(ScriptScopeKind::Preset, &preset, script_id)
            && self.script_repository.get(&key).await?.is_some()
        {
            return Ok(key);
        }
        Ok(ScriptKey::new(ScriptScopeKind::Global, "", script_id)?)
    }

    pub(super) async fn load_extension_variables(
        &self,
        extension_id: &str,
    ) -> Result<Map<String, Value>, ApplicationError> {
        self.load_native_json_map(&format!("tavern_extension_vars:{extension_id}"))
            .await
    }

    pub(super) async fn save_extension_variables(
        &self,
        extension_id: &str,
        variables: &Map<String, Value>,
    ) -> Result<(), ApplicationError> {
        self.save_native_json_map(&format!("tavern_extension_vars:{extension_id}"), variables)
            .await
    }

    async fn load_native_json_map(
        &self,
        key: &str,
    ) -> Result<Map<String, Value>, ApplicationError> {
        let Some(raw) = self.settings_repository.load_native_json(key).await? else {
            return Ok(Map::new());
        };
        let value: Value = serde_json::from_str(&raw).map_err(|err| {
            ApplicationError::InternalError(format!(
                "Invalid JSON stored under native settings key `{key}`: {err}"
            ))
        })?;
        Ok(value.as_object().cloned().unwrap_or_default())
    }

    async fn save_native_json_map(
        &self,
        key: &str,
        variables: &Map<String, Value>,
    ) -> Result<(), ApplicationError> {
        let raw = serde_json::to_string(variables).map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to serialize variables for `{key}`: {err}"
            ))
        })?;
        self.settings_repository.save_native_json(key, &raw).await?;
        Ok(())
    }
}

/// Strictly resolves `(scope_key, resolved_message_id, resolved_swipe_id)` for Chat-scoped
/// variable operations in one step:
/// - rejects out-of-bounds `message_id` instead of clamping (P1-R3-06),
/// - validates `swipe_id` bounds unconditionally (P0-R2-01),
/// - uses live `chat:<key>` ONLY when targeting the tail message's active swipe; otherwise uses
///   the isolated historical/non-active key `chat:<key>:floor:<idx>:<swipe>` (P1-R2-05, P1-R3-06).
pub(super) fn resolve_chat_scope_target_checked(
    chat_key: &str,
    messages: &[Value],
    option_message_id: Option<i64>,
    ctx_message_id: Option<i64>,
    option_swipe_id: Option<usize>,
    ctx_swipe_id: Option<usize>,
) -> Result<(String, Option<usize>, Option<usize>), ApplicationError> {
    if messages.is_empty() {
        if let Some(explicit) = option_message_id {
            return Err(ApplicationError::NotFound(format!(
                "Message index {explicit} out of bounds (chat has no messages)"
            )));
        }
        if let Some(explicit_swipe) = option_swipe_id {
            return Err(ApplicationError::ValidationError(format!(
                "Swipe index {explicit_swipe} out of bounds (chat has no messages)"
            )));
        }
        return Ok((format!("chat:{chat_key}"), None, None));
    }
    let last_idx = messages.len() - 1;
    let (resolved_idx, same_as_ctx) = if option_message_id.is_some() || ctx_message_id.is_some() {
        resolve_message_target(option_message_id, ctx_message_id, messages.len())?
    } else {
        (last_idx, true)
    };
    let swipe_id = resolve_target_swipe_id(
        &messages[resolved_idx],
        option_swipe_id,
        if same_as_ctx { ctx_swipe_id } else { None },
    );
    validate_message_swipe_index(&messages[resolved_idx], swipe_id, false)?;
    let active_swipe = messages[resolved_idx]
        .get("swipe_id")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let is_live_tail_active = resolved_idx == last_idx && swipe_id == active_swipe;
    if is_live_tail_active {
        Ok((
            format!("chat:{chat_key}"),
            Some(resolved_idx),
            Some(swipe_id),
        ))
    } else {
        Ok((
            format!("chat:{chat_key}:floor:{resolved_idx}:{swipe_id}"),
            Some(resolved_idx),
            Some(swipe_id),
        ))
    }
}

pub(super) fn require_script_id<'a>(
    ctx: &'a TavernChatContextDto,
    option: &'a TavernVariableOptionDto,
) -> Result<&'a str, ApplicationError> {
    option
        .script_id
        .as_deref()
        .or(ctx.script_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApplicationError::ValidationError(
                "script_id is required for script-scoped TavernHelper variables".to_string(),
            )
        })
}

pub(super) fn require_extension_id<'a>(
    ctx: &'a TavernChatContextDto,
    option: &'a TavernVariableOptionDto,
) -> Result<&'a str, ApplicationError> {
    option
        .extension_id
        .as_deref()
        .or(ctx.extension_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApplicationError::ValidationError(
                "extension_id is required for extension-scoped TavernHelper variables".to_string(),
            )
        })
}

pub(super) fn deep_merge_objects(target: &mut Map<String, Value>, patch: Map<String, Value>) {
    for (key, value) in patch {
        match (target.get_mut(&key), value) {
            (Some(Value::Object(dst)), Value::Object(src)) => deep_merge_objects(dst, src),
            (_, next) => {
                target.insert(key, next);
            }
        }
    }
}

pub(super) fn deep_insert_missing_objects(
    target: &mut Map<String, Value>,
    patch: Map<String, Value>,
) {
    for (key, value) in patch {
        match (target.get_mut(&key), value) {
            (Some(Value::Object(dst)), Value::Object(src)) => {
                deep_insert_missing_objects(dst, src);
            }
            (Some(_), _) => {}
            (None, next) => {
                target.insert(key, next);
            }
        }
    }
}
