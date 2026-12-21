use serde_json::{Map, Value, json};
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessageDto, TavernContextSnapshotDto, TavernVariableOptionDto,
    TavernVariableScopeDto,
};
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::chat_state::extract_swipe_message_vars;
use tt_domain::models::tavern_helper::extract_character_tavern_variables;

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::current_host_variable_revision;

use super::messages::raw_record_to_tavern_message;
use super::{TavernHelperService, resolve_message_index, resolve_target_swipe_id};

impl TavernHelperService {
    // =========================================================================
    // 6. Thin `SillyTavern.getContext()` Data Snapshot & Macro Substitution
    // =========================================================================

    pub async fn get_context_snapshot(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<TavernContextSnapshotDto, ApplicationError> {
        // Capture snapshot revision BEFORE reading variables so a mutation committing mid-snapshot
        // strictly has a higher revision and a late snapshot can NEVER stamp stale data with a newer revision (P1-R2-07).
        let snapshot_revision = current_host_variable_revision();
        let (header, raw_messages) = if ctx.chat_ref.is_some() {
            self.load_raw_chat_records(ctx).await?
        } else {
            (None, Vec::new())
        };
        let chat: Vec<TavernChatMessageDto> = raw_messages
            .iter()
            .enumerate()
            .map(|(i, rec)| raw_record_to_tavern_message(i, rec, true))
            .collect();

        let resolved_char_stem = self.resolve_context_character_stem(ctx).await.ok();
        let all_chars = self.character_repository.find_all(true).await?;
        let character_id = resolved_char_stem
            .as_deref()
            .and_then(|stem| {
                let expected_png = format!("{stem}.png");
                all_chars
                    .iter()
                    .position(|c| c.avatar == expected_png || c.avatar == stem)
            })
            .or_else(|| {
                ctx.character_name.as_deref().and_then(|target| {
                    all_chars
                        .iter()
                        .position(|c| c.name == target || c.avatar == target)
                })
            });
        let characters: Vec<Value> = all_chars
            .into_iter()
            .filter_map(|c| serde_json::to_value(c).ok())
            .collect();

        let global_variables = self.chat_state_service.get_global_variables().await?;
        let preset_variables = match ctx
            .preset_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(name) => self.load_preset_variables(name).await?,
            None => Map::new(),
        };
        let character_variables = match resolved_char_stem.as_deref() {
            Some(stem) => self.load_character_variables(stem).await?,
            None => Map::new(),
        };
        let variables = match ctx.chat_ref.as_ref() {
            Some(_) => match self
                .get_variables(
                    ctx,
                    &TavernVariableOptionDto {
                        scope: TavernVariableScopeDto::Chat,
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(res) => res.variables,
                Err(ApplicationError::NotFound(_)) => {
                    let mut tail_ctx = ctx.clone();
                    tail_ctx.message_id = None;
                    tail_ctx.swipe_id = None;
                    self.get_variables(
                        &tail_ctx,
                        &TavernVariableOptionDto {
                            scope: TavernVariableScopeDto::Chat,
                            ..Default::default()
                        },
                    )
                    .await
                    .map(|res| res.variables)
                    .unwrap_or_default()
                }
                Err(err) => return Err(err),
            },
            None => Map::new(),
        };
        let (message_variables, resolved_swipe_id) = if !raw_messages.is_empty() {
            match resolve_message_index(ctx.message_id, raw_messages.len()) {
                Ok(idx) => {
                    let swipe_id = resolve_target_swipe_id(&raw_messages[idx], None, ctx.swipe_id);
                    (
                        extract_swipe_message_vars(&raw_messages[idx], Some(swipe_id)),
                        Some(swipe_id),
                    )
                }
                Err(_) => (Map::new(), None),
            }
        } else {
            (Map::new(), None)
        };
        let (latest_message_variables, latest_swipe_id) = if let Some(last) = raw_messages.last() {
            let sw = resolve_target_swipe_id(last, None, None);
            (extract_swipe_message_vars(last, Some(sw)), Some(sw))
        } else {
            (Map::new(), None)
        };
        let script_variables = if ctx
            .script_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        {
            match self
                .resolve_script_key(ctx, &TavernVariableOptionDto::default())
                .await
            {
                Ok(key) => self.load_script_variables(&key).await.unwrap_or_default(),
                Err(_) => Map::new(),
            }
        } else {
            Map::new()
        };
        let extension_variables = match ctx
            .extension_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(id) => self.load_extension_variables(id).await?,
            None => Map::new(),
        };
        let worldbook_names = self.get_lorebook_names().await.unwrap_or_default();
        let global_worldbook_names = self.get_global_worldbook_names().await.unwrap_or_default();
        let char_worldbooks = match resolved_char_stem.as_deref() {
            Some(stem) => self.get_char_lorebooks(stem).await.ok(),
            None => None,
        };
        let chat_worldbook_name = header
            .as_ref()
            .and_then(|h| h.pointer("/chat_metadata/world_info"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let last_message_id = raw_messages.len() as i64 - 1;

        let chat_metadata = header
            .as_ref()
            .and_then(|h| h.get("chat_metadata"))
            .cloned()
            .unwrap_or_else(|| json!({}));

        let group_id = match &ctx.chat_ref {
            Some(AgentChatRef::Group { chat_id }) => Some(chat_id.clone()),
            _ => None,
        };
        let chat_id = match &ctx.chat_ref {
            Some(AgentChatRef::Character { file_name, .. }) => Some(file_name.clone()),
            Some(AgentChatRef::Group { chat_id }) => Some(chat_id.clone()),
            None => ctx.stable_chat_id.clone(),
        };

        let character_regexes_enabled = match resolved_char_stem.as_deref() {
            Some(stem) => self
                .regex_service
                .is_character_regexes_enabled(stem)
                .await
                .unwrap_or(false),
            None => false,
        };

        Ok(TavernContextSnapshotDto {
            chat,
            characters,
            character_id,
            group_id,
            name1: ctx
                .user_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "User".to_string()),
            name2: ctx
                .character_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Assistant".to_string()),
            chat_id,
            chat_metadata,
            variables,
            global_variables,
            preset_variables,
            character_variables,
            message_variables,
            latest_message_variables,
            script_variables,
            extension_variables,
            worldbook_names,
            global_worldbook_names,
            char_worldbooks,
            chat_worldbook_name,
            last_message_id,
            message_id: ctx.message_id,
            swipe_id: resolved_swipe_id,
            latest_swipe_id,
            character_storage_id: resolved_char_stem,
            character_regexes_enabled,
            revision: snapshot_revision,
        })
    }

    pub async fn substitute_params(
        &self,
        ctx: &TavernChatContextDto,
        text: &str,
    ) -> Result<String, ApplicationError> {
        let macros = self.build_macro_engine(ctx).await?;
        macros
            .render(text, MAX_EXPANDED_TEXT_BYTES)
            .map(std::borrow::Cow::into_owned)
            .map_err(ApplicationError::from)
    }

    pub(super) async fn build_macro_engine(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<MacroEngine, ApplicationError> {
        let character = match ctx
            .character_id
            .as_deref()
            .or(ctx.character_name.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            Some(name) => {
                crate::services::prompt_template_service::load_optional_character(
                    self.character_repository.as_ref(),
                    name,
                )
                .await?
            }
            None => None,
        };
        let global_variables = self.chat_state_service.get_global_variables().await?;
        let preset_variables = match ctx
            .preset_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(preset_name) => self.load_preset_variables(preset_name).await?,
            None => Map::new(),
        };
        let character_variables = character
            .as_deref()
            .map(|c| extract_character_tavern_variables(c.data.extensions.as_map()))
            .unwrap_or_default();
        let (local_variables, message_variables) = match ctx.chat_ref.as_ref() {
            Some(_) => {
                let chat_vars = self
                    .get_variables(
                        ctx,
                        &TavernVariableOptionDto {
                            scope: TavernVariableScopeDto::Chat,
                            ..Default::default()
                        },
                    )
                    .await?
                    .variables;
                let msg_vars = match self
                    .get_variables(
                        ctx,
                        &TavernVariableOptionDto {
                            scope: TavernVariableScopeDto::Message,
                            ..Default::default()
                        },
                    )
                    .await
                {
                    Ok(res) => res.variables,
                    Err(ApplicationError::NotFound(_)) => Map::new(),
                    Err(err) => return Err(err),
                };
                (chat_vars, msg_vars)
            }
            None => (Map::new(), Map::new()),
        };

        Ok(MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name: ctx
                .user_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "User".to_string()),
            char_name: character
                .as_ref()
                .map(|c| c.name.clone())
                .or_else(|| ctx.character_name.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Assistant".to_string()),
            description: character.as_ref().map(|c| c.description.clone()),
            personality: character.as_ref().map(|c| c.personality.clone()),
            scenario: character.as_ref().map(|c| c.scenario.clone()),
            local_variables,
            global_variables,
            preset_variables,
            character_variables,
            message_variables,
            ..Default::default()
        }))
    }
}
