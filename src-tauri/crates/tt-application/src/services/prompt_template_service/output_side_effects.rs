use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tt_contracts::prompt_template::{
    CommittedScopeUpdateDto, OutputSideEffectRequestDto, OutputSideEffectResultDto,
    TemplateEvalMode,
};
use tt_domain::macro_engine::{MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::chat_state::{ChatStateVersion, extract_swipe_message_vars};
use tt_domain::models::settings::revision::{
    GlobalVariableOp, GlobalVariablesUpdate, SettingsRevisionTransition,
};
use tt_domain::models::tavern_helper::extract_character_tavern_variables;
use tt_ports::repositories::chat_state_repository::{
    AtomicOutputSideEffectOutcome, ChatStateBinding,
};

use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::chat_payload_loader::require_message_at_index;

use super::PromptTemplateService;
use super::loaders::{
    load_optional_character, load_preset_json_and_variables, load_quick_replies_index,
};
use super::scope_coordinator::{
    character_scope_lock_key, chat_scope_lock_key, global_scope_lock_key, preset_scope_lock_key,
    resolve_authoritative_chat_scope_key, resolve_canonical_openai_preset_name,
    resolve_registered_character_stem,
};
use super::session_executor::{
    TemplateSessionInit, build_optional_chat_ref, merge_persistent_injects,
};

/// Serializable outbox payload persisted inside `chat_output_side_effects.pending_aux_json`
/// so retries recover partial auxiliary character/preset persistence (via incremental ops so
/// concurrent writes to disjoint keys are never clobbered, P1-R6-08) AND the committed global
/// `SettingsRevisionTransition` without re-evaluating EJS (P1-R3-10, P1-R4-08, P1-R6-07).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PendingOutputAuxVariables {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) character: Option<(String, Map<String, Value>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) character_ops: Option<(String, Vec<GlobalVariableOp>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) preset: Option<(String, Map<String, Value>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) preset_ops: Option<(String, Vec<GlobalVariableOp>)>,
    /// Auxiliary scopes already persisted in a prior partial attempt whose `CommittedScopeUpdateDto`
    /// has not yet been delivered to the caller (P1-R7-07).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) completed_scopes: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) settings_revision_transition: Option<SettingsRevisionTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) global_variables: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) chat_revision: Option<i64>,
}

impl PendingOutputAuxVariables {
    pub(super) fn has_character(&self) -> bool {
        self.character_ops.is_some() || self.character.is_some()
    }

    pub(super) fn has_preset(&self) -> bool {
        self.preset_ops.is_some() || self.preset.is_some()
    }

    pub(super) fn has_global_recovery(&self) -> bool {
        self.global_variables.is_some() || self.settings_revision_transition.is_some()
    }

    pub(super) fn character_stem(&self) -> Option<&str> {
        self.character_ops
            .as_ref()
            .map(|(s, _)| s.as_str())
            .or_else(|| self.character.as_ref().map(|(s, _)| s.as_str()))
    }

    pub(super) fn preset_name(&self) -> Option<&str> {
        self.preset_ops
            .as_ref()
            .map(|(s, _)| s.as_str())
            .or_else(|| self.preset.as_ref().map(|(s, _)| s.as_str()))
    }
}

pub(super) struct DrainedOutputAux {
    pub(super) committed_scopes: Vec<CommittedScopeUpdateDto>,
    pub(super) settings_revision_transition: Option<SettingsRevisionTransition>,
    pub(super) global_variables: Option<Map<String, Value>>,
    pub(super) chat_revision: Option<i64>,
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Computes the deterministic output idempotency key for a message/swipe commit,
/// scoped by the concrete chat target so characters sharing the same `integrity`
/// never collide on `(workspace_key, idempotency_key)`.
pub fn compute_output_idempotency_key(
    chat_ref: &AgentChatRef,
    stable_chat_id: &str,
    message_index: usize,
    swipe_id: usize,
    content: &str,
) -> String {
    let target_tag = match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => sha256_hex(&serde_json::json!(["character", character_id, file_name]).to_string()),
        AgentChatRef::Group { chat_id } => {
            sha256_hex(&serde_json::json!(["group", chat_id]).to_string())
        }
    };
    format!(
        "{}:{stable_chat_id}:{message_index}:{swipe_id}:{}",
        &target_tag[..16],
        sha256_hex(content)
    )
}

impl PromptTemplateService {
    /// Evaluates AI-output side effects (EJS + mutating macros + `@INJECT`) **strictly once**
    /// per `(stable_chat_id, message_index, swipe_id, content_sha256)`.
    ///
    /// Re-invocations (page reload, virtual list remount, re-export) hit the persisted
    /// idempotency key on the active `ChatStateVersion` and return `applied: false` with zero
    /// writes or duplicate variable mutations.
    pub async fn apply_output_side_effects(
        &self,
        request: OutputSideEffectRequestDto,
    ) -> Result<OutputSideEffectResultDto, ApplicationError> {
        let chat_ref = build_optional_chat_ref(
            request.character_name.as_deref(),
            request.chat_file.as_deref(),
            request.group_id.as_deref(),
        )
        .ok_or_else(|| {
            ApplicationError::ValidationError(
                "Output side-effect commit requires characterName+chatFile or groupId".to_string(),
            )
        })?;
        // Resolve authoritative trimmed chat identity ONCE BEFORE computing workspace, idempotency
        // key, scope locks, or revision keys so all four are strictly unified (P1-R6-04).
        let _commit_guard = self.output_commit_lock.lock().await;
        let chat_key = resolve_authoritative_chat_scope_key(
            &chat_ref,
            Some(&request.stable_chat_id),
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await?
        .trim()
        .to_string();
        if chat_key.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Unable to resolve authoritative stableChatId for output side-effects".to_string(),
            ));
        }
        let idempotency_key = compute_output_idempotency_key(
            &chat_ref,
            &chat_key,
            request.message_index,
            request.swipe_id,
            &request.content,
        );
        let workspace_key = workspace_id_for_stable_chat_id(&chat_ref, &chat_key)?;

        // Serialize in-process output side-effect evaluation + commit under canonical cross-service
        // scope locks BEFORE reading chat history or any variable scope (P1-R4-06, P1-R5-05).
        // Lock acquisition strictly obeys `0_chat < 1_global < 2_character < 3_preset`.
        let _chat_lock_guard = Some(
            self.host_scope_coordinator
                .lock_scope(&chat_scope_lock_key(&chat_key))
                .await,
        );

        let (header_meta, raw_messages) = self.load_chat_history(&chat_ref).await?;
        let target_message =
            require_message_at_index(&raw_messages, request.message_index, &chat_ref)?;
        let message_variables = request
            .base_message_vars
            .unwrap_or_else(|| extract_swipe_message_vars(target_message, Some(request.swipe_id)));

        // Fast-path idempotency lookup against the single authoritative SQLite guard table.
        // If a previous attempt committed SQLite but failed mid-auxiliary persistence, drain ONLY
        // the pending auxiliary outbox here (recovering any committed settings transition too)
        // without re-evaluating EJS (P1-R3-10, P1-R4-08).
        if let Some(existing_record) = self
            .chat_state_service
            .get_output_side_effect_record(&workspace_key, &idempotency_key)
            .await?
        {
            let drained = if let Some(pending_raw) = existing_record.pending_aux_json {
                self.drain_pending_output_aux(&workspace_key, &idempotency_key, &pending_raw)
                    .await?
            } else {
                DrainedOutputAux {
                    committed_scopes: Vec::new(),
                    settings_revision_transition: None,
                    global_variables: None,
                    chat_revision: None,
                }
            };
            let applied = !drained.committed_scopes.is_empty();
            if !applied && let Some(rev) = drained.chat_revision {
                self.host_scope_coordinator
                    .notify_chat_projection_revision(&chat_ref, rev);
            }
            let existing_state = existing_record.state;
            return Ok(OutputSideEffectResultDto {
                applied,
                idempotency_key,
                rendered_text: request.content,
                state_id: existing_state
                    .as_ref()
                    .filter(|s| !s.state_id.is_empty())
                    .map(|s| s.state_id.clone()),
                duration_ms: 0,
                mutations: Vec::new(),
                injects: Vec::new(),
                next_variables: existing_state.map(|s| s.variables).unwrap_or_default(),
                next_message_vars: message_variables,
                committed_scopes: drained.committed_scopes,
                next_global_variables: drained.global_variables,
                settings_revision_transition: drained.settings_revision_transition,
                chat_revision: drained.chat_revision,
            });
        }

        // Resolve speaker stem & preset name BEFORE acquiring remaining variable locks in
        // canonical ascending order (`1_global < 2_character < 3_preset`) so NO variable is ever
        // read outside the shared read-modify-write lock (P1-R4-06).
        let speaker_lookup: Option<String> = match &chat_ref {
            AgentChatRef::Character { character_id, .. } => Some(
                request
                    .active_character_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(character_id.as_str())
                    .to_string(),
            ),
            AgentChatRef::Group { .. } => request
                .active_character_id
                .as_deref()
                .or(request.active_character_name.as_deref())
                .or_else(|| {
                    target_message
                        .get("original_avatar")
                        .and_then(Value::as_str)
                })
                .or_else(|| {
                    (!target_message
                        .get("is_user")
                        .and_then(Value::as_bool)
                        .unwrap_or(false))
                    .then(|| target_message.get("name").and_then(Value::as_str))
                    .flatten()
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
        };
        let mut pre_character_stem: Option<String> = match speaker_lookup.as_deref() {
            Some(lookup) => {
                // Propagate registry lookup errors fail-fast instead of swallowing them with
                // `.ok().flatten()` and locking the wrong character owner (P1-R8-05).
                resolve_registered_character_stem(self.character_repository.as_ref(), lookup)
                    .await?
                    .or_else(|| {
                        let s = lookup
                            .strip_suffix(".png")
                            .or_else(|| lookup.strip_suffix(".PNG"))
                            .unwrap_or(lookup);
                        (!s.is_empty()).then(|| s.to_string())
                    })
            }
            None => None,
        };
        let pre_preset_name = resolve_canonical_openai_preset_name(
            self.settings_repository.as_deref(),
            request.preset_name.as_deref(),
            None,
            false,
        )
        .await?;
        let mut aux_lock_keys = vec![global_scope_lock_key()];
        if let Some(ref stem) = pre_character_stem {
            aux_lock_keys.push(character_scope_lock_key(stem));
        }
        if let Some(ref preset) = pre_preset_name {
            aux_lock_keys.push(preset_scope_lock_key(preset));
        }
        let _aux_scope_guards = self
            .host_scope_coordinator
            .lock_scopes(&aux_lock_keys)
            .await;

        let base_state = match request.parent_state_id.as_deref() {
            Some(raw) if raw.trim().is_empty() => {
                // Explicit empty parent state means the turn compiled from a clean root state.
                ChatStateVersion::empty_root(&workspace_key, chrono::Utc::now().timestamp_millis())
            }
            Some(raw) => {
                let parent_id = raw.trim();
                self.chat_state_service
                    .get_state(&workspace_key, parent_id)
                    .await?
                    .ok_or_else(|| {
                        ApplicationError::NotFound(format!(
                            "Parent branch state `{parent_id}` not found in workspace `{workspace_key}` for message index {}",
                            request.message_index
                        ))
                    })?
            }
            None => {
                // Strictly resolve parent state from messages preceding `message_index` so a
                // swipe/regenerate on `message_index` never inherits its own sibling's state.
                if let Some(prev_idx) = request.message_index.checked_sub(1) {
                    self.chat_state_service
                        .resolve_effective_state(
                            &workspace_key,
                            &raw_messages,
                            Some(prev_idx),
                            header_meta.as_ref(),
                        )
                        .await?
                } else {
                    self.chat_state_service
                        .resolve_effective_state(&workspace_key, &[], None, header_meta.as_ref())
                        .await?
                }
            }
        };

        // Load the character strictly using the already-locked `pre_character_stem` when available,
        // and verify the resolved character's storage stem matches the locked stem so writes NEVER
        // escape the held `2_character:{stem}` canonical mutex (P1-R8-05).
        let character = match pre_character_stem.as_deref() {
            Some(locked_stem) => {
                let loaded =
                    load_optional_character(self.character_repository.as_ref(), locked_stem)
                        .await?;
                if let Some(ref ch) = loaded {
                    let loaded_stem = ch
                        .avatar
                        .strip_suffix(".png")
                        .or_else(|| ch.avatar.strip_suffix(".PNG"))
                        .unwrap_or(&ch.avatar);
                    if !loaded_stem.is_empty() && loaded_stem != locked_stem {
                        return Err(ApplicationError::Conflict(format!(
                            "Locked character stem `{locked_stem}` diverged from loaded character `{loaded_stem}` during output side-effect commit"
                        )));
                    }
                }
                loaded
            }
            None => None,
        };
        let mut active_books = request.active_world_books.clone();
        if let Some(ch) = character.as_deref() {
            let primary = ch.data.extensions.world().trim();
            if !primary.is_empty() && !active_books.iter().any(|b| b == primary) {
                active_books.push(primary.to_string());
            }
        }

        let global_variables = self.chat_state_service.get_global_variables().await?;
        let is_empty_root = base_state.state_id.is_empty() && base_state.variables.is_empty();

        let user_name = request
            .user_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "User".to_string());
        let char_name = character
            .as_ref()
            .map(|c| c.name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Assistant".to_string());

        let character_variables = character
            .as_deref()
            .map(|c| extract_character_tavern_variables(c.data.extensions.as_map()))
            .unwrap_or_default();
        // Freeze the already-locked preset identity when loading preset variables so pre-lock
        // and load can NEVER resolve different presets (P1-R5-05).
        let (resolved_preset_name, preset_json, preset_variables, quick_replies_json) =
            match (&self.preset_repository, &pre_preset_name) {
                (Some(repo), Some(name)) => {
                    let (preset_json, preset_variables) =
                        load_preset_json_and_variables(repo.as_ref(), name).await?;
                    let qr = match &self.settings_repository {
                        Some(srepo) => load_quick_replies_index(srepo.as_ref()).await,
                        None => Value::Null,
                    };
                    (Some(name.clone()), preset_json, preset_variables, qr)
                }
                _ => {
                    let qr = match &self.settings_repository {
                        Some(srepo) => load_quick_replies_index(srepo.as_ref()).await,
                        None => Value::Null,
                    };
                    (pre_preset_name.clone(), Value::Null, Map::new(), qr)
                }
            };
        let character_stem = character
            .as_ref()
            .and_then(|c| c.avatar.strip_suffix(".png").map(ToOwned::to_owned))
            .or_else(|| pre_character_stem.take())
            .or_else(|| match &chat_ref {
                AgentChatRef::Character { character_id, .. } => Some(character_id.clone()),
                AgentChatRef::Group { .. } => None,
            });

        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name,
            char_name,
            description: character.as_ref().map(|c| c.description.clone()),
            personality: character.as_ref().map(|c| c.personality.clone()),
            scenario: character.as_ref().map(|c| c.scenario.clone()),
            local_variables: base_state.variables.clone(),
            global_variables: global_variables.clone(),
            preset_variables: preset_variables.clone(),
            character_variables: character_variables.clone(),
            message_variables: message_variables.clone(),
            ..Default::default()
        });

        let session = self
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::Commit,
                character,
                chat_messages: raw_messages.clone(),
                active_world_books: active_books,
                global_variables,
                preset_variables,
                character_variables,
                local_variables: base_state.variables.clone(),
                message_variables: message_variables.clone(),
                evaluate_ejs: true,
                materialize_initial_into_local: is_empty_root,
                macro_engine,
                preset_json,
                quick_replies_json,
            })
            .await?;

        let source_label = format!(
            "output:msg#{}#swipe{}",
            request.message_index, request.swipe_id
        );
        let rendered_text = session
            .evaluate_segment(&request.content, &source_label, None)
            .await?;
        let finalized = session.finalize();

        let mut next_working_set = base_state.scene_working_set.clone();
        merge_persistent_injects(&mut next_working_set.persistent_injects, &finalized.injects);

        let parent_state_id = (!base_state.state_id.is_empty()).then_some(base_state.state_id);
        let global_ops = finalized.global_variable_ops();
        let global_update =
            (!global_ops.is_empty()).then_some(GlobalVariablesUpdate::Patch(global_ops));

        let chat_key = chat_key.as_str();
        let msg_active_swipe = target_message
            .get("swipe_id")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        // Strictly match SQLite projection semantics (`state_projection.rs:153-158`): ONLY the
        // tail message's CURRENT active swipe is live `chat:<id>`. Newly appended swipes not yet
        // switched to active belong to `chat:<id>:floor:<idx>:<swipe>` (P1-R4-07).
        let is_live_tail_active_swipe =
            request.message_index + 1 == raw_messages.len() && request.swipe_id == msg_active_swipe;
        let chat_scope_key = if chat_key.is_empty() {
            String::new()
        } else if is_live_tail_active_swipe {
            format!("chat:{chat_key}")
        } else {
            format!(
                "chat:{chat_key}:floor:{}:{}",
                request.message_index, request.swipe_id
            )
        };
        let msg_scope_key = if chat_key.is_empty() {
            String::new()
        } else {
            format!(
                "message:{chat_key}:{}:{}",
                request.message_index, request.swipe_id
            )
        };

        let mut pending_aux = PendingOutputAuxVariables::default();
        if finalized.character_dirty
            && let Some(stem) = character_stem.as_deref()
        {
            let ops = finalized.scope_variable_ops("character");
            if !ops.is_empty() {
                pending_aux.character_ops = Some((stem.to_string(), ops));
            } else {
                pending_aux.character =
                    Some((stem.to_string(), finalized.character_variables.clone()));
            }
        }
        if finalized.preset_dirty
            && self.preset_repository.is_some()
            && let Some(preset_name) = resolved_preset_name.as_deref()
        {
            let ops = finalized.scope_variable_ops("preset");
            if !ops.is_empty() {
                pending_aux.preset_ops = Some((preset_name.to_string(), ops));
            } else {
                pending_aux.preset =
                    Some((preset_name.to_string(), finalized.preset_variables.clone()));
            }
        }
        let pending_aux_json = if pending_aux.has_character() || pending_aux.has_preset() {
            Some(serde_json::to_string(&pending_aux).map_err(|e| {
                ApplicationError::InternalError(format!(
                    "Failed to serialize pending auxiliary output variables: {e}"
                ))
            })?)
        } else {
            None
        };

        let chat_ref_for_notify = chat_ref.clone();
        match self
            .chat_state_service
            .commit_output_side_effect_atomic(
                &workspace_key,
                &idempotency_key,
                parent_state_id.as_deref(),
                request.run_id.as_deref(),
                finalized.local_variables.clone(),
                next_working_set,
                None,
                global_update,
                ChatStateBinding {
                    chat_ref,
                    message_index: request.message_index,
                    swipe_id: request.swipe_id,
                    message_variables: finalized
                        .message_dirty
                        .then_some(finalized.message_variables.clone()),
                    allow_append_next_swipe: true,
                    bind_chat_state_pointer: true,
                },
                pending_aux_json.clone(),
            )
            .await?
        {
            AtomicOutputSideEffectOutcome::Applied {
                state: committed,
                settings_revision_transition,
                global_variables,
                chat_revision,
                pending_aux_json: stored_pending_aux,
            } => {
                let mut committed_scopes = Vec::new();
                if !chat_scope_key.is_empty() {
                    let chat_rev = self
                        .host_scope_coordinator
                        .advance_scope_revision(&chat_scope_key);
                    committed_scopes.push(CommittedScopeUpdateDto {
                        scope: "chat".to_string(),
                        scope_key: chat_scope_key,
                        revision: chat_rev,
                        variables: committed.variables.clone(),
                        resolved_message_id: Some(request.message_index),
                        resolved_swipe_id: Some(request.swipe_id),
                    });
                    if finalized.message_dirty && !msg_scope_key.is_empty() {
                        let msg_rev = self
                            .host_scope_coordinator
                            .advance_scope_revision(&msg_scope_key);
                        committed_scopes.push(CommittedScopeUpdateDto {
                            scope: "message".to_string(),
                            scope_key: msg_scope_key,
                            revision: msg_rev,
                            variables: finalized.message_variables.clone(),
                            resolved_message_id: Some(request.message_index),
                            resolved_swipe_id: Some(request.swipe_id),
                        });
                    }
                }
                if let Some(ref globals) = global_variables {
                    let global_rev = self.host_scope_coordinator.advance_scope_revision("global");
                    committed_scopes.push(CommittedScopeUpdateDto {
                        scope: "global".to_string(),
                        scope_key: "global".to_string(),
                        revision: global_rev,
                        variables: globals.clone(),
                        resolved_message_id: None,
                        resolved_swipe_id: None,
                    });
                }

                // Drain auxiliary character/preset outbox using the SQLite-persisted enriched JSON
                // (preserving embedded `settingsRevisionTransition` + `globalVariables` + `chatRevision`
                // even when character succeeds and preset fails mid-drain, P1-R3-10, P1-R5-06).
                if let Some(pending_raw) = stored_pending_aux.as_deref() {
                    let drained = match self
                        .drain_pending_output_aux_locked(
                            &workspace_key,
                            &idempotency_key,
                            pending_raw,
                            false,
                        )
                        .await
                    {
                        Ok(drained) => drained,
                        Err(err) => {
                            if let Some(rev) = chat_revision {
                                self.host_scope_coordinator
                                    .notify_chat_projection_revision(&chat_ref_for_notify, rev);
                            }
                            return Err(err);
                        }
                    };
                    committed_scopes.extend(drained.committed_scopes);
                }

                Ok(OutputSideEffectResultDto {
                    applied: true,
                    idempotency_key,
                    rendered_text,
                    state_id: Some(committed.state_id),
                    duration_ms: finalized.duration_ms,
                    mutations: finalized.mutations,
                    injects: finalized.injects,
                    next_variables: committed.variables,
                    next_message_vars: finalized.message_variables,
                    committed_scopes,
                    next_global_variables: global_variables,
                    settings_revision_transition,
                    chat_revision,
                })
            }
            AtomicOutputSideEffectOutcome::AlreadyApplied {
                existing_state,
                pending_aux_json,
            } => {
                let drained = if let Some(pending_raw) = pending_aux_json.as_deref() {
                    self.drain_pending_output_aux_locked(
                        &workspace_key,
                        &idempotency_key,
                        pending_raw,
                        true,
                    )
                    .await?
                } else {
                    DrainedOutputAux {
                        committed_scopes: Vec::new(),
                        settings_revision_transition: None,
                        global_variables: None,
                        chat_revision: None,
                    }
                };
                let applied = !drained.committed_scopes.is_empty();
                if !applied && let Some(rev) = drained.chat_revision {
                    self.host_scope_coordinator
                        .notify_chat_projection_revision(&chat_ref_for_notify, rev);
                }
                let (state_id, next_variables) = match existing_state {
                    Some(st) => (
                        (!st.state_id.is_empty()).then_some(st.state_id),
                        st.variables,
                    ),
                    None => (None, Map::new()),
                };
                Ok(OutputSideEffectResultDto {
                    applied,
                    idempotency_key,
                    rendered_text: request.content,
                    state_id,
                    duration_ms: 0,
                    mutations: Vec::new(),
                    injects: Vec::new(),
                    next_variables,
                    next_message_vars: message_variables,
                    committed_scopes: drained.committed_scopes,
                    next_global_variables: drained.global_variables,
                    settings_revision_transition: drained.settings_revision_transition,
                    chat_revision: drained.chat_revision,
                })
            }
        }
    }
}
