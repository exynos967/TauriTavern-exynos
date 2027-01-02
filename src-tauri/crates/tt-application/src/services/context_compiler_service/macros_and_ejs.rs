use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::{TemplateSession, TemplateSessionInit};
use tt_contracts::prompt_template::{CommittedScopeUpdateDto, TemplateEvalMode};
use tt_domain::macro_engine::{MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::ChatStateVersion;
use tt_domain::models::preset::PresetDocument;
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::ContextCompilerService;
use super::types::{CompileChatContextInput, CompiledContext, ResolvedCardFields};

pub(super) struct ChatVariableSnapshots {
    pub(super) global_variables: Map<String, Value>,
    pub(super) preset_variables: Map<String, Value>,
    pub(super) character_variables: Map<String, Value>,
    pub(super) message_variables: Map<String, Value>,
}

impl ContextCompilerService {
    /// Resolves and freezes the canonical `(chat_key, character_stem, preset_name)` identities
    /// used to acquire cross-service variable locks BEFORE compilation reads begin (P1-R5-05, P1-R6-05, P1-R7-05, P1-R7-06).
    ///
    /// Matches `compile_chat_context` precedence 100%:
    /// - Character chats resolve `character_hint` -> `chat_ref.character_id` (NEVER `active_character_name`);
    /// - Group chats resolve `character_hint` -> `active_character_name`;
    /// - Registry & settings storage/schema errors propagate fail-fast.
    pub async fn resolve_compile_scope_lock_identities(
        &self,
        chat_ref: &AgentChatRef,
        explicit_stable_chat_id: Option<&str>,
        character_hint: Option<&str>,
        active_character_name: Option<&str>,
        explicit_preset_name: Option<&str>,
        inline_preset: Option<&Value>,
    ) -> Result<(String, Option<String>, Option<String>), ApplicationError> {
        let chat_key =
            crate::services::prompt_template_service::resolve_authoritative_chat_scope_key(
                chat_ref,
                explicit_stable_chat_id,
                self.chat_repository.as_ref(),
                self.group_chat_repository.as_ref(),
            )
            .await?;
        let char_lookup = match chat_ref {
            AgentChatRef::Character { character_id, .. } => character_hint
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let trimmed = character_id.trim();
                    (!trimmed.is_empty()).then_some(trimmed)
                }),
            AgentChatRef::Group { .. } => character_hint
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    active_character_name
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                }),
        };
        let character_stem = match char_lookup {
            Some(lookup) => {
                match crate::services::prompt_template_service::resolve_registered_character_stem(
                    self.character_repository.as_ref(),
                    lookup,
                )
                .await?
                {
                    Some(stem) => Some(stem),
                    None => {
                        let s = lookup
                            .strip_suffix(".png")
                            .or_else(|| lookup.strip_suffix(".PNG"))
                            .unwrap_or(lookup);
                        (!s.is_empty()).then(|| s.to_string())
                    }
                }
            }
            None => None,
        };
        let preset_name =
            crate::services::prompt_template_service::resolve_canonical_openai_preset_name(
                Some(self.settings_repository.as_ref()),
                explicit_preset_name,
                inline_preset,
                true,
            )
            .await?;
        Ok((chat_key, character_stem, preset_name))
    }

    /// Resolves `(chat_key, character_stem, preset_name)` for inline/unpersisted compilation
    /// requests where `chat_ref` may be absent or `inline_messages` is supplied (never hitting
    /// chat storage `NotFound` while still freezing character stem and active preset).
    pub async fn resolve_inline_compile_identities(
        &self,
        explicit_stable_chat_id: Option<&str>,
        character_hint: Option<&str>,
        active_character_name: Option<&str>,
        explicit_preset_name: Option<&str>,
        inline_preset: Option<&Value>,
    ) -> Result<(String, Option<String>, Option<String>), ApplicationError> {
        let chat_key = explicit_stable_chat_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("inline")
            .to_string();
        let char_lookup = character_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                active_character_name
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let character_stem = match char_lookup {
            Some(lookup) => {
                match crate::services::prompt_template_service::resolve_registered_character_stem(
                    self.character_repository.as_ref(),
                    lookup,
                )
                .await?
                {
                    Some(stem) => Some(stem),
                    None => {
                        let s = lookup
                            .strip_suffix(".png")
                            .or_else(|| lookup.strip_suffix(".PNG"))
                            .unwrap_or(lookup);
                        (!s.is_empty()).then(|| s.to_string())
                    }
                }
            }
            None => None,
        };
        let preset_name =
            crate::services::prompt_template_service::resolve_canonical_openai_preset_name(
                Some(self.settings_repository.as_ref()),
                explicit_preset_name,
                inline_preset,
                true,
            )
            .await?;
        Ok((chat_key, character_stem, preset_name))
    }

    /// Persists any character- or preset-scoped variable mutations produced during EJS compilation,
    /// advancing each scope's host revision immediately upon its individual persistence so a
    /// partial failure never leaves an already-committed scope with a stale revision (P1-R5-05).
    pub async fn persist_auxiliary_variable_mutations(
        &self,
        compiled: &CompiledContext,
    ) -> Result<Vec<CommittedScopeUpdateDto>, ApplicationError> {
        let mut committed = Vec::new();
        if let Some((stem, vars)) = &compiled.next_character_variables {
            crate::services::prompt_template_service::persist_character_tavern_variables(
                self.character_repository.as_ref(),
                stem,
                vars,
            )
            .await?;
            let scope_key = format!("character:{stem}");
            let rev = self
                .prompt_template_service
                .host_scope_coordinator()
                .advance_scope_revision(&scope_key);
            committed.push(CommittedScopeUpdateDto {
                scope: "character".to_string(),
                scope_key,
                revision: rev,
                variables: vars.clone(),
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
        }
        if let Some((preset_name, vars)) = &compiled.next_preset_variables {
            crate::services::prompt_template_service::persist_preset_tavern_variables(
                self.preset_repository.as_ref(),
                preset_name,
                vars,
            )
            .await?;
            let scope_key = format!("preset:{preset_name}");
            let rev = self
                .prompt_template_service
                .host_scope_coordinator()
                .advance_scope_revision(&scope_key);
            committed.push(CommittedScopeUpdateDto {
                scope: "preset".to_string(),
                scope_key,
                revision: rev,
                variables: vars.clone(),
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
        }
        Ok(committed)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_chat_macro_engine(
        request: &CompileChatContextInput,
        character: Option<&Character>,
        resolved_cards: &ResolvedCardFields,
        raw_messages: &[Value],
        generation_parameters: &Map<String, Value>,
        effective_state: &ChatStateVersion,
        vars: &ChatVariableSnapshots,
        deterministic_seed: u64,
    ) -> MacroEngine {
        let user_name = request
            .user_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "User".to_string());
        let char_name = character
            .map(|c| c.name.clone())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                request
                    .active_character_name
                    .clone()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| "Assistant".to_string());

        let (last_message, last_user_message, last_char_message) =
            extract_recent_role_texts(raw_messages);

        let group_names =
            (!request.group_member_names.is_empty()).then(|| request.group_member_names.join(", "));
        MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name,
            char_name,
            group_names,
            description: resolved_cards
                .description
                .clone()
                .or_else(|| character.map(|c| c.description.clone())),
            personality: resolved_cards
                .personality
                .clone()
                .or_else(|| character.map(|c| c.personality.clone())),
            scenario: resolved_cards
                .scenario
                .clone()
                .or_else(|| character.map(|c| c.scenario.clone())),
            persona: request.persona_description.clone(),
            mes_examples: resolved_cards
                .mes_example
                .clone()
                .or_else(|| character.map(|c| c.mes_example.clone())),
            system_prompt: resolved_cards
                .system_prompt
                .clone()
                .or_else(|| character.map(|c| c.data.system_prompt.clone())),
            post_history_instructions: character.map(|c| c.data.post_history_instructions.clone()),
            creator_notes: character.map(|c| c.creator_notes.clone()),
            character_version: character.map(|c| c.character_version.clone()),
            first_message: character.map(|c| c.first_mes.clone()),
            alternate_greetings: character
                .map(|c| c.data.alternate_greetings.clone())
                .unwrap_or_default(),
            model: generation_parameters
                .get("model")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            last_message,
            last_user_message,
            last_char_message,
            last_message_id: raw_messages.len().checked_sub(1).map(|i| i as i64),
            current_swipe_id: raw_messages
                .last()
                .and_then(|m| m.get("swipe_id"))
                .and_then(Value::as_i64),
            input: None,
            local_variables: effective_state.variables.clone(),
            global_variables: vars.global_variables.clone(),
            preset_variables: vars.preset_variables.clone(),
            character_variables: vars.character_variables.clone(),
            message_variables: vars.message_variables.clone(),
            outlets: HashMap::new(),
            seed: deterministic_seed,
            now: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn begin_chat_template_session(
        &self,
        request: &CompileChatContextInput,
        effective_read_only_preview: bool,
        character: Option<Arc<Character>>,
        raw_messages: Vec<Value>,
        active_world_books: Vec<String>,
        effective_state: &ChatStateVersion,
        vars: ChatVariableSnapshots,
        materialize_initial: bool,
        macro_engine: MacroEngine,
        preset_doc: &PresetDocument,
        preloaded_headers: Option<Arc<Vec<WorldEntryHeader>>>,
    ) -> Result<TemplateSession, ApplicationError> {
        let preset_json = serde_json::to_value(preset_doc).unwrap_or(Value::Null);
        let quick_replies_json =
            crate::services::prompt_template_service::load_quick_replies_index(
                self.settings_repository.as_ref(),
            )
            .await;

        let init = TemplateSessionInit {
            mode: if effective_read_only_preview {
                TemplateEvalMode::ReadOnlyPreview
            } else {
                TemplateEvalMode::Commit
            },
            character,
            chat_messages: raw_messages,
            active_world_books,
            global_variables: vars.global_variables,
            preset_variables: vars.preset_variables,
            character_variables: vars.character_variables,
            local_variables: effective_state.variables.clone(),
            message_variables: vars.message_variables,
            evaluate_ejs: request.evaluate_ejs,
            materialize_initial_into_local: materialize_initial,
            macro_engine,
            preset_json,
            quick_replies_json,
        };

        if let Some(headers) = preloaded_headers {
            self.prompt_template_service
                .begin_session_with_headers(init, Some(headers))
                .await
        } else {
            self.prompt_template_service.begin_session(init).await
        }
    }
}

pub(super) fn derive_seed(stable_id: &str, message_count: usize, generation_type: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(stable_id.as_bytes());
    hasher.update((message_count as u64).to_le_bytes());
    hasher.update(generation_type.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 >= 8 bytes"))
}

pub(super) fn extract_recent_role_texts(
    messages: &[Value],
) -> (Option<String>, Option<String>, Option<String>) {
    let last_message = messages
        .last()
        .and_then(|m| m.get("mes"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let last_user = messages
        .iter()
        .rev()
        .find(|m| m.get("is_user").and_then(Value::as_bool).unwrap_or(false))
        .and_then(|m| m.get("mes"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let last_char = messages
        .iter()
        .rev()
        .find(|m| {
            !m.get("is_user").and_then(Value::as_bool).unwrap_or(false)
                && !m.get("is_system").and_then(Value::as_bool).unwrap_or(false)
        })
        .and_then(|m| m.get("mes"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    (last_message, last_user, last_char)
}
