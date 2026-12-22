mod generation;
mod lorebook;
mod messages;
mod preset_and_character;
mod regex;
mod slash;
mod snapshot;
mod variable_store;
mod variables;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use serde_json::Value;
use tt_contracts::tavern_helper::TavernChatContextDto;
use tt_domain::models::agent::AgentChatRef;
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::script_repository::ScriptRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::chat_commit_service::ChatCommitService;
use crate::services::chat_completion_service::ChatCompletionService;
use crate::services::chat_payload_loader::load_chat_header_and_messages;
use crate::services::chat_state_service::ChatStateService;
use crate::services::compiled_turn_coordinator::CompiledTurnCoordinator;
use crate::services::context_compiler_service::ContextCompilerService;
use crate::services::generation_runtime::GenerationRuntime;
use crate::services::llm_connection_service::LlmConnectionService;
use crate::services::prompt_template_service::{
    HostVariableScopeCoordinator, resolve_authoritative_chat_scope_key,
    resolve_canonical_openai_preset_name, resolve_registered_character_stem,
};
use crate::services::regex_service::RegexService;
use crate::services::world_info_engine_service::WorldInfoEngineService;

use generation::ActiveTavernGeneration;

pub use generation::PreparedTavernGeneration;
#[cfg(test)]
pub(crate) use generation::tests::NoopDeps;

/// Unified native backend service backing `window.TavernHelper` protocol RPCs,
/// thin `SillyTavern.getContext()` data proxies, and the high-frequency `triggerSlash` subset.
pub struct TavernHelperService {
    chat_state_service: Arc<ChatStateService>,
    world_info_engine: Arc<WorldInfoEngineService>,
    world_info_repository: Arc<dyn WorldInfoRepository>,
    chat_repository: Arc<dyn ChatRepository>,
    group_chat_repository: Arc<dyn GroupChatRepository>,
    chat_commit_service: Arc<ChatCommitService>,
    character_repository: Arc<dyn CharacterRepository>,
    preset_repository: Arc<dyn PresetRepository>,
    script_repository: Arc<dyn ScriptRepository>,
    settings_repository: Arc<dyn SettingsRepository>,
    regex_service: Arc<RegexService>,
    context_compiler: Arc<ContextCompilerService>,
    host_scope_coordinator: Arc<HostVariableScopeCoordinator>,
    compiled_turn_coordinator: Arc<CompiledTurnCoordinator>,
    chat_completion_service: Arc<ChatCompletionService>,
    generation_runtime: Arc<GenerationRuntime>,
    llm_connection_service: Arc<LlmConnectionService>,
    active_generations: Mutex<HashMap<String, ActiveTavernGeneration>>,
    /// Weak-referenced keyed mutexes so idle target locks are automatically reclaimed (P2-R2-04).
    target_locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl TavernHelperService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chat_state_service: Arc<ChatStateService>,
        world_info_engine: Arc<WorldInfoEngineService>,
        world_info_repository: Arc<dyn WorldInfoRepository>,
        chat_repository: Arc<dyn ChatRepository>,
        group_chat_repository: Arc<dyn GroupChatRepository>,
        chat_commit_service: Arc<ChatCommitService>,
        character_repository: Arc<dyn CharacterRepository>,
        preset_repository: Arc<dyn PresetRepository>,
        script_repository: Arc<dyn ScriptRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
        regex_service: Arc<RegexService>,
        context_compiler: Arc<ContextCompilerService>,
        chat_completion_service: Arc<ChatCompletionService>,
        generation_runtime: Arc<GenerationRuntime>,
        llm_connection_service: Arc<LlmConnectionService>,
    ) -> Self {
        let host_scope_coordinator = Arc::clone(context_compiler.host_scope_coordinator());
        let compiled_turn_coordinator = Arc::new(CompiledTurnCoordinator::new(
            Arc::clone(&context_compiler),
            Arc::clone(&chat_state_service),
            Arc::clone(&host_scope_coordinator),
        ));
        Self {
            chat_state_service,
            world_info_engine,
            world_info_repository,
            chat_repository,
            group_chat_repository,
            chat_commit_service,
            character_repository,
            preset_repository,
            script_repository,
            settings_repository,
            regex_service,
            context_compiler,
            host_scope_coordinator,
            compiled_turn_coordinator,
            chat_completion_service,
            generation_runtime,
            llm_connection_service,
            active_generations: Mutex::new(HashMap::new()),
            target_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_host_scope_coordinator(
        mut self,
        coordinator: Arc<HostVariableScopeCoordinator>,
    ) -> Self {
        self.compiled_turn_coordinator = Arc::new(CompiledTurnCoordinator::new(
            Arc::clone(&self.context_compiler),
            Arc::clone(&self.chat_state_service),
            Arc::clone(&coordinator),
        ));
        self.host_scope_coordinator = coordinator;
        self
    }

    pub fn with_compiled_turn_coordinator(
        mut self,
        coordinator: Arc<CompiledTurnCoordinator>,
    ) -> Self {
        self.host_scope_coordinator = Arc::clone(coordinator.host_scope_coordinator());
        self.compiled_turn_coordinator = coordinator;
        self
    }

    pub fn host_scope_coordinator(&self) -> &Arc<HostVariableScopeCoordinator> {
        &self.host_scope_coordinator
    }

    fn current_scope_revision(&self, scope_key: &str) -> u64 {
        self.host_scope_coordinator
            .current_scope_revision(scope_key)
    }

    fn verify_expected_revision(
        &self,
        scope_key: &str,
        expected: Option<u64>,
    ) -> Result<(), ApplicationError> {
        if let Some(expected_rev) = expected {
            let current = self.current_scope_revision(scope_key);
            let global_now = self.host_scope_coordinator.current_variable_revision();
            if current > expected_rev || expected_rev > global_now {
                return Err(ApplicationError::Conflict(format!(
                    "Variable revision mismatch for `{scope_key}`: expected {expected_rev}, current {current}"
                )));
            }
        }
        Ok(())
    }

    fn advance_scope_revision(&self, scope_key: &str) -> u64 {
        self.host_scope_coordinator
            .advance_scope_revision(scope_key)
    }

    async fn lock_target(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut map = self
                .target_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if map.len() > 64 {
                map.retain(|_, weak| weak.strong_count() > 0);
            }
            if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key.to_string(), Arc::downgrade(&created));
                created
            }
        };
        mutex.lock_owned().await
    }

    async fn resolve_context_character_stem(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<String, ApplicationError> {
        let raw = require_character_name(ctx)?;
        self.resolve_trusted_character_stem(&raw).await
    }

    async fn resolve_trusted_character_stem(&self, raw: &str) -> Result<String, ApplicationError> {
        resolve_registered_character_stem(self.character_repository.as_ref(), raw)
            .await?
            .ok_or_else(|| {
                ApplicationError::NotFound(format!(
                    "Registered character `{}` not found",
                    raw.trim()
                ))
            })
    }

    async fn resolve_authoritative_chat_key(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<String, ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        resolve_authoritative_chat_scope_key(
            &chat_ref,
            ctx.stable_chat_id.as_deref(),
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await
    }

    async fn resolve_context_preset_name(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<String, ApplicationError> {
        resolve_canonical_openai_preset_name(
            Some(self.settings_repository.as_ref()),
            ctx.preset_name.as_deref(),
            None,
            false,
        )
        .await?
        .ok_or_else(|| {
            ApplicationError::ValidationError(
                "Active presetName is required for preset-scoped TavernHelper variables"
                    .to_string(),
            )
        })
    }

    async fn load_workspace_and_messages(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<(String, Option<Value>, Vec<Value>), ApplicationError> {
        let (workspace_key, header, messages) =
            self.load_workspace_header_and_messages(ctx).await?;
        let meta = header.and_then(|h| h.get("chat_metadata").cloned());
        Ok((workspace_key, meta, messages))
    }

    async fn load_workspace_header_and_messages(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<(String, Option<Value>, Vec<Value>), ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let (header, messages) = self.load_raw_chat_records(ctx).await?;
        let stable_chat_id =
            resolve_stable_chat_id(&chat_ref, ctx.stable_chat_id.as_deref(), header.as_ref())?;
        let workspace_key = workspace_id_for_stable_chat_id(&chat_ref, &stable_chat_id)?;
        Ok((workspace_key, header, messages))
    }

    async fn load_raw_chat_records(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        load_chat_header_and_messages(
            &chat_ref,
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await
    }

    #[allow(dead_code)]
    pub fn world_info_repository(&self) -> &Arc<dyn WorldInfoRepository> {
        &self.world_info_repository
    }
}

fn require_chat_ref(ctx: &TavernChatContextDto) -> Result<AgentChatRef, ApplicationError> {
    ctx.chat_ref.clone().ok_or_else(|| {
        ApplicationError::ValidationError(
            "Active chatRef is required for chat-scoped TavernHelper operations".to_string(),
        )
    })
}

fn require_character_name(ctx: &TavernChatContextDto) -> Result<String, ApplicationError> {
    if let Some(id) = ctx
        .character_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(id.to_string());
    }
    if let Some(AgentChatRef::Character { character_id, .. }) = &ctx.chat_ref {
        let trimmed = character_id.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(name) = ctx
        .character_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(name.to_string());
    }
    Err(ApplicationError::ValidationError(
        "Active characterId or characterName is required for character-scoped TavernHelper operations".to_string(),
    ))
}

fn resolve_stable_chat_id(
    chat_ref: &AgentChatRef,
    explicit_stable_chat_id: Option<&str>,
    header: Option<&Value>,
) -> Result<String, ApplicationError> {
    if let Some(explicit) = explicit_stable_chat_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(explicit.to_owned());
    }
    match chat_ref {
        AgentChatRef::Group { chat_id } => {
            let trimmed = chat_id.trim();
            if trimmed.is_empty() {
                return Err(ApplicationError::ValidationError(
                    "Group chatRef.chatId is required to derive stableChatId".to_string(),
                ));
            }
            Ok(trimmed.to_owned())
        }
        AgentChatRef::Character {
            character_id,
            file_name,
        } => header
            .and_then(|h| h.pointer("/chat_metadata/integrity"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "Character chat `{character_id}/{file_name}` is missing chat_metadata.integrity; pass stableChatId or initialize chat header integrity"
                ))
            }),
    }
}

fn resolve_target_swipe_id(
    message: &Value,
    option_swipe_id: Option<usize>,
    ctx_swipe_id: Option<usize>,
) -> usize {
    option_swipe_id
        .or(ctx_swipe_id)
        .or_else(|| {
            message
                .get("swipe_id")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
        })
        .unwrap_or(0)
}

fn resolve_message_index(message_id: Option<i64>, len: usize) -> Result<usize, ApplicationError> {
    if len == 0 {
        return Err(ApplicationError::NotFound(
            "Chat has no messages".to_string(),
        ));
    }
    let idx = message_id.unwrap_or(-1);
    let resolved = if idx < 0 { len as i64 + idx } else { idx };
    if resolved < 0 || resolved as usize >= len {
        return Err(ApplicationError::NotFound(format!(
            "Message index {idx} out of bounds (len={len})"
        )));
    }
    Ok(resolved as usize)
}

fn resolve_message_target(
    option_message_id: Option<i64>,
    ctx_message_id: Option<i64>,
    len: usize,
) -> Result<(usize, bool), ApplicationError> {
    let resolved = resolve_message_index(option_message_id.or(ctx_message_id), len)?;
    let same_as_ctx = match (option_message_id, ctx_message_id) {
        (None, _) => true,
        (Some(_), Some(cm)) => resolve_message_index(Some(cm), len).ok() == Some(resolved),
        (Some(_), None) => false,
    };
    Ok((resolved, same_as_ctx))
}
