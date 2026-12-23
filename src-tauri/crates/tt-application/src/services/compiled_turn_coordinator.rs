use std::sync::Arc;

use serde_json::Value;
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::settings::revision::GlobalVariablesUpdate;
use tt_ports::repositories::chat_state_repository::ChatStateCommitOutcome;

use crate::errors::ApplicationError;
use crate::services::chat_state_service::ChatStateService;
use crate::services::context_compiler_service::{
    CompiledContext, ContextCompilerService, StandaloneTimedWorldInfoContext,
};
use crate::services::prompt_template_service::{
    HostVariableScopeCoordinator, character_scope_lock_key, chat_locator_lock_key,
    chat_scope_lock_key, global_scope_lock_key, preset_scope_lock_key,
};

/// Frozen compile-time identities, baseline revision clock, and canonical scope locks held
/// across compilation reads.
pub struct ResolvedCompileScopes {
    pub stable_chat_id: String,
    pub character_id: Option<String>,
    pub preset_name: Option<String>,
    pub base_clock: u64,
    _guards: Vec<tokio::sync::OwnedMutexGuard<()>>,
}

/// Consolidated result of committing a compiled turn's primary SQLite state, message/global
/// variables, and auxiliary character/preset variable mutations.
#[derive(Debug, Clone, Default)]
pub struct CompiledTurnCommitOutcome {
    pub state_commit: ChatStateCommitOutcome,
    pub committed_scopes: Vec<CommittedScopeUpdateDto>,
}

/// Consolidates cross-service turn compile, canonical scope locking, conflict detection,
/// primary/auxiliary commit sequencing, revision progression, and standalone WorldInfo locking.
pub struct CompiledTurnCoordinator {
    context_compiler: Arc<ContextCompilerService>,
    chat_state_service: Arc<ChatStateService>,
    host_scope_coordinator: Arc<HostVariableScopeCoordinator>,
}

impl CompiledTurnCoordinator {
    pub fn new(
        context_compiler: Arc<ContextCompilerService>,
        chat_state_service: Arc<ChatStateService>,
        host_scope_coordinator: Arc<HostVariableScopeCoordinator>,
    ) -> Self {
        Self {
            context_compiler,
            chat_state_service,
            host_scope_coordinator,
        }
    }

    pub fn host_scope_coordinator(&self) -> &Arc<HostVariableScopeCoordinator> {
        &self.host_scope_coordinator
    }

    /// Freezes `(chat_key, character_stem, preset_name)` BEFORE acquiring canonical scope locks,
    /// acquires locks in ascending canonical order (skipped when `read_only_preview` or inline),
    /// and captures the monotonic `base_clock` under the lock.
    #[allow(clippy::too_many_arguments)]
    pub async fn resolve_and_lock_compile_scopes(
        &self,
        chat_ref: Option<&AgentChatRef>,
        explicit_stable_chat_id: Option<&str>,
        explicit_character_id: Option<&str>,
        active_character_name: Option<&str>,
        explicit_preset_name: Option<&str>,
        inline_preset: Option<&Value>,
        read_only_preview: bool,
    ) -> Result<ResolvedCompileScopes, ApplicationError> {
        let is_inline = chat_ref.is_none();
        let effective_preview = read_only_preview || is_inline;

        let (chat_key, char_stem, frozen_preset) = match chat_ref {
            Some(chat_ref) => {
                self.context_compiler
                    .resolve_compile_scope_lock_identities(
                        chat_ref,
                        explicit_stable_chat_id,
                        explicit_character_id,
                        active_character_name,
                        explicit_preset_name,
                        inline_preset,
                    )
                    .await?
            }
            None => {
                self.context_compiler
                    .resolve_inline_compile_identities(
                        explicit_stable_chat_id,
                        explicit_character_id,
                        active_character_name,
                        explicit_preset_name,
                        inline_preset,
                    )
                    .await?
            }
        };

        let trimmed_chat_key = chat_key.trim().to_string();
        if trimmed_chat_key.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Unable to resolve authoritative stableChatId for context compilation".to_string(),
            ));
        }

        let character_id = explicit_character_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| char_stem.clone());

        let preset_name = if inline_preset.is_some() {
            explicit_preset_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        } else {
            explicit_preset_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| frozen_preset.clone())
        };

        let guards = if effective_preview {
            Vec::new()
        } else {
            let mut keys = vec![
                chat_scope_lock_key(&trimmed_chat_key),
                global_scope_lock_key(),
            ];
            if let Some(AgentChatRef::Character {
                character_id,
                file_name,
            }) = chat_ref
                && !character_id.trim().is_empty()
                && !file_name.trim().is_empty()
            {
                keys.push(chat_locator_lock_key(character_id, file_name));
            }
            if let Some(ref stem) = char_stem {
                keys.push(character_scope_lock_key(stem));
            }
            if let Some(ref preset) = frozen_preset {
                keys.push(preset_scope_lock_key(preset));
            }
            self.host_scope_coordinator.lock_scopes(&keys).await
        };

        let base_clock = self.host_scope_coordinator.current_variable_revision();
        Ok(ResolvedCompileScopes {
            stable_chat_id: trimmed_chat_key,
            character_id,
            preset_name,
            base_clock,
            _guards: guards,
        })
    }

    /// Computes canonical `(chat_scope_key, msg_scope_key)` for a compiled turn so revision
    /// tracking and conflict checks use identical keys across every caller.
    pub fn compute_compiled_scope_keys(
        stable_chat_id: &str,
        compiled: &CompiledContext,
    ) -> (String, String) {
        let chat_key = stable_chat_id.trim();
        let chat_scope_key = if chat_key.is_empty() {
            String::new()
        } else if compiled.is_live_tail_bound {
            format!("chat:{chat_key}")
        } else if let Some(binding) = compiled
            .state_binding
            .as_ref()
            .filter(|b| b.bind_chat_state_pointer)
        {
            format!(
                "chat:{chat_key}:floor:{}:{}",
                binding.message_index, binding.swipe_id
            )
        } else {
            String::new()
        };
        let msg_scope_key = if let (Some(_), Some(binding)) =
            (&compiled.next_message_variables, &compiled.state_binding)
            && !chat_key.is_empty()
        {
            format!(
                "message:{chat_key}:{}:{}",
                binding.message_index, binding.swipe_id
            )
        } else {
            String::new()
        };
        (chat_scope_key, msg_scope_key)
    }

    /// Acquires minimal canonical scope locks for all mutated scopes in a prepared turn and
    /// verifies no mutated scope advanced past `base_clock` while endpoint authorization was
    /// pending (P1-R4-06 two-phase authorization safety).
    pub async fn lock_prepared_commit_scopes_and_check_conflicts(
        &self,
        stable_chat_id: &str,
        base_clock: u64,
        compiled: &CompiledContext,
    ) -> Result<Vec<tokio::sync::OwnedMutexGuard<()>>, ApplicationError> {
        let (chat_scope_key, msg_scope_key) =
            Self::compute_compiled_scope_keys(stable_chat_id, compiled);
        let chat_key = stable_chat_id.trim();

        let mut lock_keys = Vec::new();
        if !chat_key.is_empty() && (!chat_scope_key.is_empty() || !msg_scope_key.is_empty()) {
            lock_keys.push(chat_scope_lock_key(chat_key));
            if let Some(binding) = &compiled.state_binding
                && let AgentChatRef::Character {
                    character_id,
                    file_name,
                } = &binding.chat_ref
                && !character_id.trim().is_empty()
                && !file_name.trim().is_empty()
            {
                lock_keys.push(chat_locator_lock_key(character_id, file_name));
            }
        }
        if !compiled.next_global_variable_ops.is_empty() {
            lock_keys.push(global_scope_lock_key());
        }
        if let Some((ref stem, _)) = compiled.next_character_variables {
            lock_keys.push(character_scope_lock_key(stem));
        }
        if let Some((ref preset_name, _)) = compiled.next_preset_variables {
            lock_keys.push(preset_scope_lock_key(preset_name));
        }

        let guards = self.host_scope_coordinator.lock_scopes(&lock_keys).await;

        let chat_state_mutated = compiled.next_variables != compiled.effective_state.variables
            || compiled.next_scene_working_set != compiled.effective_state.scene_working_set;
        let mut mutated_scope_keys = Vec::new();
        if chat_state_mutated && !chat_scope_key.is_empty() {
            mutated_scope_keys.push(chat_scope_key);
        }
        if compiled.next_message_variables.is_some() && !msg_scope_key.is_empty() {
            mutated_scope_keys.push(msg_scope_key);
        }
        if !compiled.next_global_variable_ops.is_empty() {
            mutated_scope_keys.push("global".to_string());
        }
        if let Some((ref stem, _)) = compiled.next_character_variables {
            mutated_scope_keys.push(format!("character:{stem}"));
        }
        if let Some((ref preset_name, _)) = compiled.next_preset_variables {
            mutated_scope_keys.push(format!("preset:{preset_name}"));
        }

        for scope_key in &mutated_scope_keys {
            let current_rev = self
                .host_scope_coordinator
                .current_scope_revision(scope_key);
            if current_rev > base_clock {
                return Err(ApplicationError::Conflict(format!(
                    "Variable scope `{scope_key}` changed while generation authorization was pending (prepared clock {base_clock}, current revision {current_rev})"
                )));
            }
        }

        Ok(guards)
    }

    /// Commits primary compiled SQLite state & globals, immediately advances host revisions for
    /// primary committed scopes, then persists auxiliary character/preset variable mutations.
    pub async fn commit_compiled_context_state_and_scopes(
        &self,
        stable_chat_id: &str,
        preview: bool,
        compiled: &CompiledContext,
    ) -> Result<CompiledTurnCommitOutcome, ApplicationError> {
        self.commit_compiled_context_state_and_scopes_with_notify(
            stable_chat_id,
            preview,
            compiled,
            true,
        )
        .await
    }

    pub(crate) async fn commit_compiled_context_state_and_scopes_with_notify(
        &self,
        stable_chat_id: &str,
        preview: bool,
        compiled: &CompiledContext,
        notify_projection_revision_on_failure: bool,
    ) -> Result<CompiledTurnCommitOutcome, ApplicationError> {
        let effective_preview = preview || compiled.read_only_preview;
        if effective_preview {
            return Ok(CompiledTurnCommitOutcome::default());
        }

        let (chat_scope_key, msg_scope_key) =
            Self::compute_compiled_scope_keys(stable_chat_id, compiled);
        let global_update = (!compiled.next_global_variable_ops.is_empty())
            .then(|| GlobalVariablesUpdate::Patch(compiled.next_global_variable_ops.clone()));

        let state_commit = self
            .chat_state_service
            .commit_compiled_context_state(
                compiled.state_binding.clone(),
                &compiled.effective_state,
                compiled.next_variables.clone(),
                compiled.next_scene_working_set.clone(),
                global_update,
            )
            .await?;

        // Advance SQLite-committed scope revisions IMMEDIATELY before persisting auxiliary
        // character/preset variables so a partial auxiliary failure can NEVER leave SQLite-committed
        // chat/message/global state with a stale revision (P1-R5-05).
        let mut committed_scopes = Vec::new();
        if state_commit.state.is_some() && !chat_scope_key.is_empty() {
            let rev = self
                .host_scope_coordinator
                .advance_scope_revision(&chat_scope_key);
            committed_scopes.push(CommittedScopeUpdateDto {
                scope: "chat".to_string(),
                scope_key: chat_scope_key,
                revision: rev,
                variables: compiled.next_variables.clone(),
                resolved_message_id: compiled.state_binding.as_ref().map(|b| b.message_index),
                resolved_swipe_id: compiled.state_binding.as_ref().map(|b| b.swipe_id),
            });
        }
        if let (Some(msg_vars), Some(binding)) =
            (&compiled.next_message_variables, &compiled.state_binding)
            && !msg_scope_key.is_empty()
        {
            let rev = self
                .host_scope_coordinator
                .advance_scope_revision(&msg_scope_key);
            committed_scopes.push(CommittedScopeUpdateDto {
                scope: "message".to_string(),
                scope_key: msg_scope_key,
                revision: rev,
                variables: msg_vars.clone(),
                resolved_message_id: Some(binding.message_index),
                resolved_swipe_id: Some(binding.swipe_id),
            });
        }
        if let Some(ref globals) = state_commit.global_variables {
            let rev = self.host_scope_coordinator.advance_scope_revision("global");
            committed_scopes.push(CommittedScopeUpdateDto {
                scope: "global".to_string(),
                scope_key: "global".to_string(),
                revision: rev,
                variables: globals.clone(),
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
        }

        let primary_committed = state_commit.state.is_some()
            || state_commit.global_variables.is_some()
            || (compiled.next_message_variables.is_some() && compiled.state_binding.is_some());
        let aux_committed = self
            .context_compiler
            .persist_auxiliary_variable_mutations(compiled)
            .await
            .map_err(|err| {
                if notify_projection_revision_on_failure
                    && let (Some(rev), Some(binding)) =
                        (state_commit.chat_revision, compiled.state_binding.as_ref())
                {
                    self.host_scope_coordinator
                        .notify_chat_projection_revision(&binding.chat_ref, rev);
                }
                if primary_committed {
                    ApplicationError::InternalError(format!(
                        "generation_commit.partial_state_committed: auxiliary variable commit failed after primary state commit: {err}"
                    ))
                } else {
                    err
                }
            })?;
        committed_scopes.extend(aux_committed);

        Ok(CompiledTurnCommitOutcome {
            state_commit,
            committed_scopes,
        })
    }

    /// Loads standalone timed WorldInfo chat state under double-checked canonical chat scope locks
    /// when `allow_timed_commit` is enabled, keeping presentation commands free of direct locking.
    pub async fn load_standalone_world_info_chat_locked(
        &self,
        chat_ref: &AgentChatRef,
        explicit_stable_chat_id: Option<&str>,
        allow_timed_commit: bool,
    ) -> Result<
        (
            Option<StandaloneTimedWorldInfoContext>,
            Vec<tokio::sync::OwnedMutexGuard<()>>,
        ),
        ApplicationError,
    > {
        let explicit_sid = explicit_stable_chat_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if !allow_timed_commit {
            let ctx = self
                .context_compiler
                .load_chat_timed_world_info_state(chat_ref, explicit_sid)
                .await?;
            return Ok((ctx, Vec::new()));
        }

        let known_sid = explicit_sid.or_else(|| match chat_ref {
            AgentChatRef::Group { chat_id } => {
                let trimmed = chat_id.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            AgentChatRef::Character { .. } => None,
        });
        if let Some(sid) = known_sid {
            let lock_keys = standalone_chat_lock_keys(chat_ref, sid);
            let guards = self.host_scope_coordinator.lock_scopes(&lock_keys).await;
            let ctx = self
                .context_compiler
                .load_chat_timed_world_info_state(chat_ref, Some(sid))
                .await?;
            return Ok((ctx, guards));
        }

        let probed = self
            .context_compiler
            .load_chat_timed_world_info_state(chat_ref, None)
            .await?;
        if let Some(probe) = probed {
            let lock_keys = standalone_chat_lock_keys(chat_ref, &probe.stable_chat_id);
            let guards = self.host_scope_coordinator.lock_scopes(&lock_keys).await;
            let ctx = self
                .context_compiler
                .load_chat_timed_world_info_state(chat_ref, Some(&probe.stable_chat_id))
                .await?;
            Ok((ctx, guards))
        } else {
            Ok((None, Vec::new()))
        }
    }
}

fn standalone_chat_lock_keys(chat_ref: &AgentChatRef, stable_chat_id: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let trimmed_sid = stable_chat_id.trim();
    if !trimmed_sid.is_empty() {
        keys.push(chat_scope_lock_key(trimmed_sid));
    }
    if let AgentChatRef::Character {
        character_id,
        file_name,
    } = chat_ref
        && !character_id.trim().is_empty()
        && !file_name.trim().is_empty()
    {
        keys.push(chat_locator_lock_key(character_id, file_name));
    }
    keys
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Map, json};
    use tt_contracts::context_compiler::CompilationMode;
    use tt_contracts::observability::PromptProvenanceDto;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::macro_engine::MacroEngine;
    use tt_domain::models::agent::AgentChatRef;
    use tt_domain::models::chat_state::{ChatStateVersion, SceneWorkingSet};
    use tt_domain::models::settings::revision::GlobalVariableOp;
    use tt_ports::repositories::chat_state_repository::ChatStateBinding;

    use super::*;
    use crate::services::context_compiler_service::ContextLimits;
    use crate::services::embedding_service::EmbeddingService;
    use crate::services::llm_connection_service::LlmConnectionService;
    use crate::services::noop_deps_test_support::NoopDeps;
    use crate::services::prompt_template_service::PromptTemplateService;
    use crate::services::regex_service::RegexService;
    use crate::services::tokenization_service::TokenizationService;
    use crate::services::world_info_engine_service::{
        WorldInfoActivationResult, WorldInfoEngineService,
    };

    fn build_test_coordinator() -> (CompiledTurnCoordinator, Arc<HostVariableScopeCoordinator>) {
        let stub = Arc::new(NoopDeps);
        let ios_policy = resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
            .expect("ignored ios policy");
        let embedding = Arc::new(EmbeddingService::new(
            stub.clone(),
            stub.clone(),
            stub.clone(),
            ios_policy,
        ));
        let tokenization = Arc::new(TokenizationService::new(stub.clone()));
        let world_info_engine = Arc::new(WorldInfoEngineService::new(
            stub.clone(),
            stub.clone(),
            embedding,
            tokenization.clone(),
        ));
        let chat_state_service = Arc::new(ChatStateService::new(stub.clone(), stub.clone()));
        let host_scope_coordinator = Arc::new(HostVariableScopeCoordinator::new());
        let prompt_template_service = Arc::new(
            PromptTemplateService::new(
                stub.clone(),
                chat_state_service.clone(),
                stub.clone(),
                stub.clone(),
                stub.clone(),
                stub.clone(),
            )
            .with_host_scope_coordinator(host_scope_coordinator.clone()),
        );
        let regex_service = Arc::new(RegexService::new(stub.clone(), stub.clone(), stub.clone()));
        let llm_connection_service =
            Arc::new(LlmConnectionService::new(stub.clone(), stub.clone()));
        let context_compiler = Arc::new(ContextCompilerService::new(
            world_info_engine,
            chat_state_service.clone(),
            prompt_template_service,
            regex_service,
            stub.clone(),
            stub.clone(),
            stub.clone(),
            stub.clone(),
            stub.clone(),
            tokenization,
            llm_connection_service,
        ));
        let coordinator = CompiledTurnCoordinator::new(
            context_compiler,
            chat_state_service,
            host_scope_coordinator.clone(),
        );
        (coordinator, host_scope_coordinator)
    }

    fn sample_compiled_context(
        is_live_tail_bound: bool,
        bind_chat_state_pointer: bool,
        with_message_vars: bool,
    ) -> CompiledContext {
        let binding = ChatStateBinding {
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: "chat.jsonl".to_string(),
            },
            message_index: 3,
            swipe_id: 2,
            message_variables: None,
            allow_append_next_swipe: false,
            bind_chat_state_pointer,
        };
        CompiledContext {
            mode: CompilationMode::Standard,
            messages: Vec::new(),
            static_prefix_end_index: 0,
            history_end_index: 0,
            generation_parameters: Map::new(),
            context_limits: ContextLimits::default(),
            cache_scope: "test".to_string(),
            preset_name: "Default".to_string(),
            accepts_images: false,
            active_world_books: Vec::new(),
            world_info: WorldInfoActivationResult::default(),
            macro_engine: Arc::new(MacroEngine::default()),
            effective_state: ChatStateVersion::empty_root("ws:test", 0),
            state_binding: Some(binding),
            is_live_tail_bound,
            read_only_preview: false,
            next_variables: Map::new(),
            next_global_variables: None,
            next_global_variable_ops: Vec::new(),
            next_message_variables: with_message_vars.then(Map::new),
            next_character_variables: None,
            next_preset_variables: None,
            next_scene_working_set: SceneWorkingSet::default(),
            provenance: PromptProvenanceDto::default(),
            preset_tool_definitions: Vec::new(),
        }
    }

    #[test]
    fn compute_compiled_scope_keys_handles_live_tail_floor_and_message_scopes() {
        let live_with_msg = sample_compiled_context(true, true, true);
        let (chat_key, msg_key) =
            CompiledTurnCoordinator::compute_compiled_scope_keys(" chat-42 ", &live_with_msg);
        assert_eq!(chat_key, "chat:chat-42");
        assert_eq!(msg_key, "message:chat-42:3:2");

        let floor_without_msg = sample_compiled_context(false, true, false);
        let (chat_key, msg_key) =
            CompiledTurnCoordinator::compute_compiled_scope_keys("chat-42", &floor_without_msg);
        assert_eq!(chat_key, "chat:chat-42:floor:3:2");
        assert_eq!(msg_key, "");

        let unbound = sample_compiled_context(false, false, false);
        let (chat_key, msg_key) =
            CompiledTurnCoordinator::compute_compiled_scope_keys("chat-42", &unbound);
        assert_eq!(chat_key, "");
        assert_eq!(msg_key, "");

        let empty_id = sample_compiled_context(true, true, true);
        let (chat_key, msg_key) =
            CompiledTurnCoordinator::compute_compiled_scope_keys("   ", &empty_id);
        assert_eq!(chat_key, "");
        assert_eq!(msg_key, "");
    }

    #[tokio::test]
    async fn lock_prepared_commit_scopes_detects_concurrent_revision_conflict() {
        let (coordinator, host_scopes) = build_test_coordinator();

        let mut compiled = sample_compiled_context(true, true, false);
        compiled.next_variables.insert("hp".to_string(), json!(99));
        compiled
            .next_global_variable_ops
            .push(GlobalVariableOp::Set {
                key: "turn".to_string(),
                value: json!(1),
            });
        compiled.next_character_variables = Some(("Alice".to_string(), Map::new()));
        compiled.next_preset_variables = Some(("Default".to_string(), Map::new()));

        let base_clock = host_scopes.current_variable_revision();

        // No concurrent write -> succeeds and returns guards for all 5 canonical keys
        // (0_chat, 1_global, 2_character, 3_preset, chat_locator).
        let guards = coordinator
            .lock_prepared_commit_scopes_and_check_conflicts("chat-42", base_clock, &compiled)
            .await
            .expect("unmodified scopes should pass conflict check");
        assert_eq!(guards.len(), 5);
        drop(guards);

        // Concurrent write to an UNRELATED scope does not conflict.
        host_scopes.advance_scope_revision("chat:other-chat");
        let guards = coordinator
            .lock_prepared_commit_scopes_and_check_conflicts("chat-42", base_clock, &compiled)
            .await
            .expect("unrelated scope advance should not conflict");
        drop(guards);

        // Concurrent write to a mutated scope (`character:Alice`) advances past `base_clock` -> Conflict!
        host_scopes.advance_scope_revision("character:Alice");
        let err = coordinator
            .lock_prepared_commit_scopes_and_check_conflicts("chat-42", base_clock, &compiled)
            .await
            .expect_err("concurrent write to mutated scope must fail with Conflict");
        match err {
            ApplicationError::Conflict(msg) => {
                assert!(
                    msg.contains("character:Alice"),
                    "conflict message should name offending scope: {msg}"
                );
            }
            other => panic!("expected ApplicationError::Conflict, got {other:?}"),
        }
    }
}
