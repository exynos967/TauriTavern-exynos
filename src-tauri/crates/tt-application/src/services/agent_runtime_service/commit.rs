use serde_json::json;
use uuid::Uuid;

use super::commit_ledger::RunCommitLedger;
use super::{AgentCancelReceiver, AgentRuntimeService, HostChatCommitResult};
use crate::dto::agent_dto::{
    AgentResolveChatCommitDto, AgentResolvePersistentStateMetadataUpdateDto,
};
use crate::errors::ApplicationError;
use crate::services::agent_tools::{
    AgentToolDispatchOutcome, AgentToolEffect, classify_workspace_io_error,
};
use crate::services::agent_workspace_scope::is_auto_commit_text_path;
use crate::services::chat_payload_loader::read_raw_message_by_index;
use tt_domain::errors::DomainError;
use tt_domain::models::agent::{
    AgentChatCommitMode, AgentRun, AgentRunEventLevel, AgentRunStatus, AgentToolResult,
    ArtifactTarget, WorkspacePath, WorkspacePersistentChangeSet,
};
use tt_domain::models::tool::ToolInvocation;
use tt_domain::text_metrics::TextMetrics;
use tt_ports::workspace_fs::WorkspaceFile;

enum HostChatCommitOutcome {
    Committed {
        message_id: Option<String>,
        message_index: Option<usize>,
    },
    Rejected(String),
}

struct HostChatCommit<'a> {
    call_id: &'a str,
    file: &'a WorkspaceFile,
    is_explicit: bool,
    mode: AgentChatCommitMode,
    reason: Option<String>,
    round: usize,
    invocation_id: &'a str,
}

impl AgentRuntimeService {
    pub async fn resolve_chat_commit(
        &self,
        dto: AgentResolveChatCommitDto,
    ) -> Result<(), ApplicationError> {
        let error = dto.error;
        let message_id = dto.message_id;
        self.active_chat_commits
            .resolve_with(&dto.run_id, &dto.commit_id, || {
                Ok(match error.map(|value| value.trim().to_string()) {
                    Some(error) if !error.is_empty() => Err(error),
                    _ => Ok(HostChatCommitResult { message_id }),
                })
            })
            .await
    }

    pub async fn resolve_persistent_state_metadata_update(
        &self,
        dto: AgentResolvePersistentStateMetadataUpdateDto,
    ) -> Result<(), ApplicationError> {
        let error = dto.error;
        self.active_persistent_state_metadata_updates
            .resolve_with(&dto.run_id, &dto.update_id, || {
                Ok(match error.map(|value| value.trim().to_string()) {
                    Some(error) if !error.is_empty() => Err(error),
                    _ => Ok(()),
                })
            })
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "explicit commit boundary keeps tool call, artifact, journal, and ledger inputs explicit"
    )]
    pub(super) async fn perform_explicit_host_chat_commit(
        &self,
        run_id: &str,
        call: &ToolInvocation,
        path: WorkspacePath,
        mode: AgentChatCommitMode,
        reason: Option<String>,
        elapsed_ms: u128,
        round: usize,
        invocation_id: &str,
        commit_ledger: &mut RunCommitLedger,
        cancel: &mut AgentCancelReceiver,
    ) -> Result<AgentToolDispatchOutcome, ApplicationError> {
        let file = match self.workspace_files(run_id).await?.read_text(&path).await {
            Ok(file) => file,
            Err(error) => match classify_workspace_io_error(call, error) {
                Ok(result) => {
                    return Ok(AgentToolDispatchOutcome::new(
                        result,
                        AgentToolEffect::None,
                        elapsed_ms,
                    ));
                }
                Err(error) => return Err(error),
            },
        };
        if self.required_artifact_is_empty(run_id, &file).await? {
            return Ok(AgentToolDispatchOutcome::error(
                call,
                "workspace.required_artifact_empty",
                &format!("{} is empty", path.as_str()),
                elapsed_ms,
            ));
        }

        let file_metrics = TextMetrics::from_text(&file.text);
        let (message_id, message_index) = match self
            .perform_host_chat_commit(
                run_id,
                HostChatCommit {
                    call_id: call.call_id.as_str(),
                    file: &file,
                    is_explicit: true,
                    mode,
                    reason,
                    round,
                    invocation_id,
                },
                commit_ledger,
                cancel,
            )
            .await?
        {
            HostChatCommitOutcome::Committed {
                message_id,
                message_index,
            } => (message_id, message_index),
            HostChatCommitOutcome::Rejected(message) => {
                return Ok(AgentToolDispatchOutcome::error(
                    call,
                    "agent.chat_commit_rejected",
                    &message,
                    elapsed_ms,
                ));
            }
        };

        let mut result = AgentToolResult::ok(
            call,
            format!(
                "Committed {} to the current chat message with mode {:?}. \
                     You may continue editing and commit again if needed. When all intended \
                     commits are complete, call workspace_finish to end the run. Do not use \
                     plain text as the final answer; the run must finish through \
                     workspace_finish.",
                path.as_str(),
                mode
            ),
            json!({
                "path": path.as_str(),
                "mode": mode,
                "messageId": message_id.as_deref(),
                "messageIndex": message_index,
                "chars": file_metrics.chars,
                "words": file_metrics.words,
            }),
        );
        result.resource_refs = vec![path.as_str().to_string()];
        Ok(AgentToolDispatchOutcome::new(
            result,
            AgentToolEffect::None,
            elapsed_ms,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "automatic commit reads the round's current file before the shared host boundary"
    )]
    pub(super) async fn auto_commit_text_file_if_eligible(
        &self,
        run_id: &str,
        call_id: &str,
        path: &WorkspacePath,
        round: usize,
        invocation_id: &str,
        commit_ledger: &mut RunCommitLedger,
        cancel: &mut AgentCancelReceiver,
    ) -> Result<(), ApplicationError> {
        if commit_ledger.has_explicit_commit() || !is_auto_commit_text_path(path) {
            return Ok(());
        }
        let files = &self.active_run_handle(run_id).await?.files;
        let file = match files.read_text(path).await {
            Ok(file) => file,
            // A later operation may have removed the candidate or replaced its kind.
            Err(
                DomainError::NotFound(_)
                | DomainError::WorkspacePathIsDirectory { .. }
                | DomainError::WorkspaceFileNotText { .. },
            ) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if self.required_artifact_is_empty(run_id, &file).await? {
            return Ok(());
        }

        self.perform_host_chat_commit(
            run_id,
            HostChatCommit {
                call_id,
                file: &file,
                is_explicit: false,
                mode: AgentChatCommitMode::Replace,
                reason: None,
                round,
                invocation_id,
            },
            commit_ledger,
            cancel,
        )
        .await?;
        Ok(())
    }

    async fn required_artifact_is_empty(
        &self,
        run_id: &str,
        file: &WorkspaceFile,
    ) -> Result<bool, ApplicationError> {
        let manifest = self.workspace_repository.read_manifest(run_id).await?;
        Ok(file.text.trim().is_empty()
            && manifest.artifacts.iter().any(|artifact| {
                matches!(artifact.target, ArtifactTarget::MessageBody)
                    && artifact.required
                    && artifact.path == file.path.as_str()
            }))
    }

    async fn perform_host_chat_commit(
        &self,
        run_id: &str,
        commit: HostChatCommit<'_>,
        commit_ledger: &mut RunCommitLedger,
        cancel: &mut AgentCancelReceiver,
    ) -> Result<HostChatCommitOutcome, ApplicationError> {
        let HostChatCommit {
            call_id,
            file,
            is_explicit,
            mode,
            reason,
            round,
            invocation_id,
        } = commit;
        let run = self.run_repository.load_run(run_id).await?;
        let commit_id = format!("commit_{}", Uuid::new_v4().simple());

        let receiver = self
            .active_chat_commits
            .register(&commit_id, run_id.to_string())
            .await?;

        self.transition_status(run_id, AgentRunStatus::AwaitingHostCommit)
            .await?;
        let file_metrics = TextMetrics::from_text(&file.text);
        self.event(
            run_id,
            AgentRunEventLevel::Info,
            "chat_commit_requested",
            json!({
                "commitId": commit_id,
                "invocationId": invocation_id,
                "callId": call_id,
                "runId": run.id.as_str(),
                "workspaceId": run.workspace_id.as_str(),
                "stableChatId": run.chat_target()?.stable_chat_id.as_str(),
                "chatRef": &run.chat_target()?.chat_ref,
                "generationType": run.chat_target()?.generation_type.as_str(),
                "profileId": run.profile_id.as_ref(),
                "persistBaseStateId": run.chat_target()?.persist_base_state_id.as_deref(),
                "path": file.path.as_str(),
                "mode": mode,
                "isExplicit": is_explicit,
                "reason": reason.as_deref(),
                "chars": file_metrics.chars,
                "words": file_metrics.words,
                "sha256": file.sha256.as_str(),
            }),
        )
        .await?;

        let host_result = tokio::select! {
            result = receiver => {
                result.map_err(|_| ApplicationError::InternalError(format!(
                    "agent.chat_commit_channel_closed: host commit `{commit_id}` closed before resolution"
                )))?
            }
            changed = cancel.changed() => {
                let _ = changed;
                self.active_chat_commits.remove(&commit_id).await;
                self.ensure_not_cancelled(cancel)?;
                return Err(ApplicationError::Cancelled(
                    "Agent run cancelled while awaiting host chat commit".to_string(),
                ));
            }
        };
        match host_result {
            Ok(result) => {
                let message_index = message_index_from_message_id(result.message_id.as_deref());
                // Record the factual host chat commit before evaluating output side effects so
                // any side-effect failure transitions the run to `PartialSuccess` (not silent
                // success and not falsely claiming zero commits).
                commit_ledger.record(
                    &file.path,
                    mode,
                    result.message_id.clone(),
                    round,
                    is_explicit,
                );
                self.event(
                    run_id,
                    AgentRunEventLevel::Info,
                    "chat_commit_completed",
                    json!({
                        "commitId": commit_id,
                        "invocationId": invocation_id,
                        "callId": call_id,
                        "path": file.path.as_str(),
                        "mode": mode,
                        "isExplicit": is_explicit,
                        "messageId": result.message_id.as_deref(),
                        "messageIndex": message_index,
                    }),
                )
                .await?;
                self.event(
                    run_id,
                    AgentRunEventLevel::Info,
                    "chat_commit_recorded",
                    json!({
                        "invocationId": invocation_id,
                        "commitCount": commit_ledger.len(),
                        "path": file.path.as_str(),
                        "mode": mode,
                        "messageId": result.message_id.as_deref(),
                    }),
                )
                .await?;

                // Execute AI-output template side effects strictly once per (chat, msg, swipe, sha256)
                // when the committed reply carries EJS / `@INJECT` / mutating macro syntax.
                // Fail fast on lookup, template, or storage errors so the run halts in PartialSuccess
                // instead of continuing with stale branch state.
                if let (Ok(chat_target), Some(msg_idx)) = (run.chat_target(), message_index)
                    && (self.prompt_template_service.has_template_syntax(&file.text)
                        || file.text.contains("{{setvar::")
                        || file.text.contains("{{setglobalvar::")
                        || file.text.contains("{{addvar::")
                        || file.text.contains("{{incvar::")
                        || file.text.contains("{{decvar::"))
                {
                    let (character_name, chat_file, group_id) = match &chat_target.chat_ref {
                        tt_domain::models::agent::AgentChatRef::Character {
                            character_id,
                            file_name,
                        } => (Some(character_id.clone()), Some(file_name.clone()), None),
                        tt_domain::models::agent::AgentChatRef::Group { chat_id } => {
                            (None, Some(chat_id.clone()), Some(chat_id.clone()))
                        }
                    };
                    let swipe_id = match self
                        .resolve_committed_message_swipe_id(&chat_target.chat_ref, msg_idx)
                        .await
                    {
                        Ok(id) => id,
                        Err(error) => {
                            return Err(self
                                .fail_output_side_effects(
                                    run_id,
                                    chat_target.stable_chat_id.as_str(),
                                    msg_idx,
                                    None,
                                    &error,
                                )
                                .await);
                        }
                    };
                    let parent_state_id = self
                        .latest_run_state_id(
                            &run.workspace_id,
                            run_id,
                            chat_target.persist_base_state_id.as_deref(),
                        )
                        .await?;
                    let base_message_vars =
                        self.latest_run_message_vars(run_id, Some(msg_idx)).await?;
                    match self
                        .prompt_template_service
                        .apply_output_side_effects(
                            tt_contracts::prompt_template::OutputSideEffectRequestDto {
                                character_name,
                                active_character_id: None,
                                active_character_name: None,
                                chat_file,
                                group_id,
                                stable_chat_id: chat_target.stable_chat_id.clone(),
                                message_index: msg_idx,
                                swipe_id,
                                content: file.text.clone(),
                                parent_state_id,
                                run_id: Some(run.id.clone()),
                                user_name: None,
                                preset_name: chat_target
                                    .skill_scope_refs
                                    .preset
                                    .as_ref()
                                    .map(|p| p.name.clone()),
                                active_world_books: Vec::new(),
                                base_message_vars,
                            },
                        )
                        .await
                    {
                        Ok(outcome) if outcome.applied => {
                            let message_vars_mutated =
                                outcome.mutations.iter().any(|m| m.scope == "message");
                            let mut payload = json!({
                                "messageIndex": msg_idx,
                                "swipeId": swipe_id,
                                "stateId": outcome.state_id,
                                "idempotencyKey": outcome.idempotency_key,
                                "mutationCount": outcome.mutations.len(),
                                "chatRef": &chat_target.chat_ref,
                            });
                            if let Some(chat_revision) = outcome.chat_revision {
                                payload["chatRevision"] = json!(chat_revision);
                            }
                            if message_vars_mutated {
                                payload["messageVars"] =
                                    serde_json::Value::Object(outcome.next_message_vars);
                            }
                            self.event(
                                run_id,
                                AgentRunEventLevel::Info,
                                "output_side_effects_applied",
                                payload,
                            )
                            .await?;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            return Err(self
                                .fail_output_side_effects(
                                    run_id,
                                    chat_target.stable_chat_id.as_str(),
                                    msg_idx,
                                    Some(swipe_id),
                                    &error,
                                )
                                .await);
                        }
                    }
                }

                self.transition_status(run_id, AgentRunStatus::DispatchingTool)
                    .await?;

                Ok(HostChatCommitOutcome::Committed {
                    message_id: result.message_id,
                    message_index,
                })
            }
            Err(message) => {
                self.transition_status(run_id, AgentRunStatus::DispatchingTool)
                    .await?;
                self.event(
                    run_id,
                    AgentRunEventLevel::Warn,
                    "chat_commit_failed",
                    json!({
                        "commitId": commit_id,
                        "invocationId": invocation_id,
                        "callId": call_id,
                        "path": file.path.as_str(),
                        "mode": mode,
                        "message": message.as_str(),
                    }),
                )
                .await?;
                Ok(HostChatCommitOutcome::Rejected(message))
            }
        }
    }

    pub(super) async fn finish_run(
        &self,
        run_id: &str,
        incoming_handoff_task_id: Option<&str>,
        commit_ledger: &RunCommitLedger,
        published_state: &mut Option<WorkspacePersistentChangeSet>,
        previous_published_state_id: Option<&str>,
        cancel: &mut AgentCancelReceiver,
    ) -> Result<(), ApplicationError> {
        self.transition_status(run_id, AgentRunStatus::Finishing)
            .await?;
        let run = self.run_repository.load_run(run_id).await?;

        // Publication is atomic. Once it succeeds, only metadata remains to retry.
        if published_state.is_none() {
            let effective_parent = match previous_published_state_id {
                Some(id) if !id.trim().is_empty() => Some(id.to_string()),
                _ => match run.chat_target() {
                    Ok(target) => {
                        self.latest_run_state_id(
                            &run.workspace_id,
                            run_id,
                            target.persist_base_state_id.as_deref(),
                        )
                        .await?
                    }
                    Err(_) => None,
                },
            };
            let persistent_changes = match self
                .workspace_repository
                .commit_persistent_changes(run_id, effective_parent.as_deref())
                .await
            {
                Ok(changes) => changes,
                Err(error) => {
                    self.event(
                        run_id,
                        AgentRunEventLevel::Error,
                        "persistent_changes_commit_failed",
                        json!({ "message": error.to_string() }),
                    )
                    .await?;
                    return Err(error.into());
                }
            };
            *published_state = Some(persistent_changes);
            let persistent_changes = published_state
                .as_ref()
                .expect("published persistent state");
            self.event(
                run_id,
                AgentRunEventLevel::Info,
                "persistent_changes_committed",
                json!({
                    "stateId": persistent_changes.state_id,
                    "baseStateId": persistent_changes.base_state_id,
                    "changeCount": persistent_changes.changes.len(),
                    "changes": persistent_changes.changes,
                }),
            )
            .await?;
        }
        let persistent_changes = published_state
            .as_ref()
            .expect("published persistent state");

        self.request_persistent_state_metadata_update(
            &run,
            persistent_changes,
            commit_ledger,
            cancel,
        )
        .await?;

        if let Some(task_id) = incoming_handoff_task_id {
            self.transition_child_task(
                run_id,
                task_id,
                tt_domain::models::agent::AgentTaskStatus::Completed,
                None,
                None,
            )
            .await?;
        }
        Ok(())
    }

    async fn request_persistent_state_metadata_update(
        &self,
        run: &AgentRun,
        persistent_changes: &WorkspacePersistentChangeSet,
        commit_ledger: &RunCommitLedger,
        cancel: &mut AgentCancelReceiver,
    ) -> Result<(), ApplicationError> {
        if commit_ledger.is_empty() {
            return Ok(());
        }
        let message_id = commit_ledger.latest_message_id().ok_or_else(|| {
            ApplicationError::ValidationError(
                "agent.persistent_state_message_missing: host chat commit did not return a messageId"
                    .to_string(),
            )
        })?;
        let update_id = format!("persist_update_{}", Uuid::new_v4().simple());
        let receiver = self
            .active_persistent_state_metadata_updates
            .register(&update_id, run.id.clone())
            .await?;

        let latest_message_vars = self
            .latest_run_message_vars(
                run.id.as_str(),
                message_index_from_message_id(Some(message_id)),
            )
            .await?;
        let mut update_payload = json!({
            "updateId": update_id.as_str(),
            "runId": run.id.as_str(),
            "workspaceId": run.workspace_id.as_str(),
            "stableChatId": run.chat_target()?.stable_chat_id.as_str(),
            "chatRef": &run.chat_target()?.chat_ref,
            "generationType": run.chat_target()?.generation_type.as_str(),
            "profileId": run.profile_id.as_ref(),
            "messageId": message_id,
            "stateId": persistent_changes.state_id.as_str(),
            "baseStateId": persistent_changes.base_state_id.as_deref(),
            "changeCount": persistent_changes.changes.len(),
            "changes": persistent_changes.changes,
        });
        if let Some(vars) = latest_message_vars {
            update_payload["messageVars"] = serde_json::Value::Object(vars);
        }

        self.event(
            run.id.as_str(),
            AgentRunEventLevel::Info,
            "persistent_state_metadata_update_requested",
            update_payload,
        )
        .await?;

        let host_result = tokio::select! {
            result = receiver => {
                result.map_err(|_| ApplicationError::InternalError(format!(
                    "agent.persistent_state_metadata_update_channel_closed: host update `{update_id}` closed before resolution"
                )))?
            }
            changed = cancel.changed() => {
                let _ = changed;
                self.active_persistent_state_metadata_updates
                    .remove(&update_id)
                    .await;
                self.ensure_not_cancelled(cancel)?;
                return Err(ApplicationError::Cancelled(
                    "Agent run cancelled while awaiting persistent state metadata update".to_string(),
                ));
            }
        };

        match host_result {
            Ok(()) => {
                self.event(
                    run.id.as_str(),
                    AgentRunEventLevel::Info,
                    "persistent_state_metadata_updated",
                    json!({
                        "updateId": update_id,
                        "messageId": message_id,
                        "stateId": persistent_changes.state_id.as_str(),
                    }),
                )
                .await?;
                Ok(())
            }
            Err(message) => {
                self.event(
                    run.id.as_str(),
                    AgentRunEventLevel::Error,
                    "persistent_state_metadata_update_failed",
                    json!({
                        "updateId": update_id,
                        "messageId": message_id,
                        "stateId": persistent_changes.state_id.as_str(),
                        "message": message,
                    }),
                )
                .await?;
                Err(ApplicationError::ValidationError(format!(
                    "agent.persistent_state_metadata_update_failed: {message}"
                )))
            }
        }
    }

    pub(super) async fn clear_pending_host_requests_for_run(&self, run_id: &str) {
        self.active_chat_commits.clear_for_run(run_id).await;
        self.active_persistent_state_metadata_updates
            .clear_for_run(run_id)
            .await;
    }

    async fn fail_output_side_effects(
        &self,
        run_id: &str,
        stable_chat_id: &str,
        message_index: usize,
        swipe_id: Option<usize>,
        root_error: &ApplicationError,
    ) -> ApplicationError {
        const RETRY_ACTION: &str = "prompt_template_handle:apply_output_side_effects";
        let mut payload = json!({
            "messageIndex": message_index,
            "stableChatId": stable_chat_id,
            "retryAction": RETRY_ACTION,
            "message": root_error.to_string(),
        });
        if let Some(id) = swipe_id {
            payload["swipeId"] = json!(id);
        }
        if let Err(event_error) = self
            .event(
                run_id,
                AgentRunEventLevel::Error,
                "output_side_effects_failed",
                payload,
            )
            .await
        {
            tracing::warn!(
                run_id = %run_id,
                stable_chat_id = %stable_chat_id,
                message_index,
                swipe_id = ?swipe_id,
                retry_action = RETRY_ACTION,
                root_error = %root_error,
                event_error = %event_error,
                "Failed to persist output_side_effects_failed event; preserving original side-effect error"
            );
        }
        let swipe_ctx = swipe_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        ApplicationError::ValidationError(format!(
            "agent.output_side_effects_failed (stableChatId={stable_chat_id}, messageIndex={message_index}, swipeId={swipe_ctx}, retryAction={RETRY_ACTION}): {root_error}"
        ))
    }

    async fn latest_run_state_id(
        &self,
        workspace_id: &str,
        run_id: &str,
        fallback_base_state_id: Option<&str>,
    ) -> Result<Option<String>, ApplicationError> {
        let states = self.chat_state_service.list_states(workspace_id).await?;
        Ok(states
            .into_iter()
            .rfind(|s| s.run_id.as_deref() == Some(run_id))
            .map(|s| s.state_id)
            .or_else(|| fallback_base_state_id.map(ToOwned::to_owned)))
    }

    async fn latest_run_message_vars(
        &self,
        run_id: &str,
        message_index: Option<usize>,
    ) -> Result<Option<serde_json::Map<String, serde_json::Value>>, ApplicationError> {
        let events = self.run_repository.read_all_events(run_id).await?;
        for event in events.into_iter().rev() {
            if event.event_type != "output_side_effects_applied" {
                continue;
            }
            if let Some(expected_idx) = message_index {
                let event_idx = event
                    .payload
                    .get("messageIndex")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok());
                if event_idx != Some(expected_idx) {
                    continue;
                }
            }
            if let Some(vars) = event
                .payload
                .get("messageVars")
                .and_then(serde_json::Value::as_object)
            {
                return Ok(Some(vars.clone()));
            }
        }
        Ok(None)
    }

    async fn resolve_committed_message_swipe_id(
        &self,
        chat_ref: &tt_domain::models::agent::AgentChatRef,
        message_index: usize,
    ) -> Result<usize, ApplicationError> {
        let message = read_raw_message_by_index(
            chat_ref,
            message_index,
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await?
        .ok_or_else(|| {
            ApplicationError::NotFound(format!(
                "Committed message at absolute index {message_index} not found in {chat_ref:?}"
            ))
        })?;
        resolve_swipe_id_from_message(&message, message_index)
    }
}

fn resolve_swipe_id_from_message(
    message: &serde_json::Value,
    message_index: usize,
) -> Result<usize, ApplicationError> {
    let swipe_id = match message.get("swipe_id") {
        None | Some(serde_json::Value::Null) => 0usize,
        Some(val) => {
            let raw = val.as_u64().ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "Committed message at index {message_index} has invalid non-integer swipe_id: {val}"
                ))
            })?;
            usize::try_from(raw).map_err(|_| {
                ApplicationError::ValidationError(format!(
                    "Committed message at index {message_index} has swipe_id {raw} out of platform range"
                ))
            })?
        }
    };

    match message.get("swipes") {
        None | Some(serde_json::Value::Null) => {
            if swipe_id != 0 {
                return Err(ApplicationError::ValidationError(format!(
                    "Committed message at index {message_index} specifies non-zero swipe_id {swipe_id} without a swipes array"
                )));
            }
        }
        Some(serde_json::Value::Array(swipes)) => {
            if swipe_id >= swipes.len() {
                return Err(ApplicationError::ValidationError(format!(
                    "Committed message at index {message_index} has out-of-bounds swipe_id {swipe_id} for swipes length {}",
                    swipes.len()
                )));
            }
        }
        Some(other) => {
            return Err(ApplicationError::ValidationError(format!(
                "Committed message at index {message_index} has invalid non-array swipes field: {other}"
            )));
        }
    }

    Ok(swipe_id)
}

fn message_index_from_message_id(message_id: Option<&str>) -> Option<usize> {
    message_id?.trim().parse::<usize>().ok()
}

#[cfg(test)]
mod swipe_resolution_tests {
    use serde_json::json;

    use super::resolve_swipe_id_from_message;

    #[test]
    fn validates_swipe_id_against_swipes_array_bounds() {
        assert_eq!(
            resolve_swipe_id_from_message(&json!({ "mes": "single" }), 0).unwrap(),
            0
        );
        assert_eq!(
            resolve_swipe_id_from_message(&json!({ "mes": "single", "swipe_id": 0 }), 0).unwrap(),
            0
        );
        assert_eq!(
            resolve_swipe_id_from_message(
                &json!({ "mes": "b", "swipe_id": 1, "swipes": ["a", "b"] }),
                3
            )
            .unwrap(),
            1
        );

        let err_oob = resolve_swipe_id_from_message(
            &json!({ "mes": "b", "swipe_id": 2, "swipes": ["a", "b"] }),
            4,
        )
        .expect_err("swipe_id == swipes.len() must fail fast");
        assert!(
            err_oob.to_string().contains("index 4") && err_oob.to_string().contains("swipe_id 2")
        );

        let err_missing_swipes =
            resolve_swipe_id_from_message(&json!({ "mes": "x", "swipe_id": 1 }), 5)
                .expect_err("non-zero swipe_id without swipes array must fail fast");
        assert!(
            err_missing_swipes.to_string().contains("index 5")
                && err_missing_swipes.to_string().contains("swipe_id 1")
        );

        let err_empty_swipes =
            resolve_swipe_id_from_message(&json!({ "mes": "x", "swipe_id": 0, "swipes": [] }), 6)
                .expect_err("empty swipes array must fail fast");
        assert!(err_empty_swipes.to_string().contains("swipes length 0"));

        let err_bad_swipes = resolve_swipe_id_from_message(
            &json!({ "mes": "x", "swipe_id": 0, "swipes": "oops" }),
            7,
        )
        .expect_err("non-array swipes must fail fast");
        assert!(err_bad_swipes.to_string().contains("non-array swipes"));
    }
}
