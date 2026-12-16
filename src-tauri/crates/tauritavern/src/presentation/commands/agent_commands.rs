use std::collections::BTreeSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{
    log_command, map_command_error, run_command, run_json_command, to_json_value,
};
use crate::presentation::errors::CommandError;
use tt_application::dto::agent_dto::{
    AgentApplyCurrentModelConnectionSnapshotDto, AgentApplyCurrentModelConnectionSnapshotResultDto,
    AgentApplyRunPruneDto, AgentBuildCurrentModelConnectionSnapshotDto,
    AgentBuildCurrentModelConnectionSnapshotResultDto, AgentCancelRunDto,
    AgentCopyChatPersistentStatesDto, AgentFinishRunPresentationDto, AgentListProfilesResultDto,
    AgentListRunsDto, AgentListToolsDto, AgentLoadProfileResultDto, AgentPlanRunPruneDto,
    AgentPreparePromptAssemblyDto, AgentProfileIdDto, AgentPruneChatPersistentStatesDto,
    AgentPruneChatPersistentStatesResultDto, AgentReadEventsDto, AgentReadModelTurnDto,
    AgentReadPromptAssemblyRequestDto, AgentReadRunCheckpointDto, AgentReadTaskDetailDto,
    AgentReadWorkspaceFileDto, AgentRepairProfileFileDto, AgentResolveChatCommitDto,
    AgentResolvePersistentStateMetadataUpdateDto, AgentResolvePromptAssemblyDto,
    AgentResolveSystemPromptDto, AgentResolveSystemPromptResultDto, AgentResumeRunDto,
    AgentRetargetPresetRefsDto, AgentRetargetPresetRefsResultDto, AgentSaveProfileDto,
    AgentStartRunDto, AgentSubmitGuidanceDto,
};
use tt_application::errors::ApplicationError;
use tt_application::services::agent_workspace_lifecycle_service::AgentChatWorkspaceTarget;
use tt_domain::models::agent::AgentChatRef;
use tt_ports::repositories::agent_workspace_lifecycle_repository::AgentPersistentStatePruneRequest;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentProfileRequest {
    ListProfiles,
    ListTools {
        dto: Option<AgentListToolsDto>,
    },
    ResolveSystemPrompt {
        dto: AgentResolveSystemPromptDto,
    },
    LoadProfile {
        dto: AgentProfileIdDto,
    },
    DiagnoseProfile {
        dto: AgentProfileIdDto,
    },
    SaveProfile {
        dto: Box<AgentSaveProfileDto>,
    },
    DeleteProfile {
        dto: AgentProfileIdDto,
    },
    RepairProfileFile {
        dto: AgentRepairProfileFileDto,
    },
    RetargetPresetRefs {
        dto: AgentRetargetPresetRefsDto,
    },
    PreparePromptAssembly {
        dto: Box<AgentPreparePromptAssemblyDto>,
    },
    BuildCurrentModelConnectionSnapshot {
        dto: Box<AgentBuildCurrentModelConnectionSnapshotDto>,
    },
    ApplyCurrentModelConnectionSnapshot {
        dto: Box<AgentApplyCurrentModelConnectionSnapshotDto>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentRunRequest {
    StartRun {
        dto: Box<AgentStartRunDto>,
    },
    ReadRunCheckpoint {
        dto: AgentReadRunCheckpointDto,
    },
    ResumeRun {
        dto: Box<AgentResumeRunDto>,
    },
    FinishRunPresentation {
        dto: Box<AgentFinishRunPresentationDto>,
    },
    CancelRun {
        dto: AgentCancelRunDto,
    },
    SubmitGuidance {
        dto: AgentSubmitGuidanceDto,
    },
    ListActiveRuns,
    ListRuns {
        dto: Box<AgentListRunsDto>,
    },
    PlanRunPrune {
        dto: AgentPlanRunPruneDto,
    },
    ApplyRunPrune {
        dto: AgentApplyRunPruneDto,
    },
    ReadEvents {
        dto: AgentReadEventsDto,
    },
    ReadWorkspaceFile {
        dto: AgentReadWorkspaceFileDto,
    },
    ReadTaskDetail {
        dto: AgentReadTaskDetailDto,
    },
    ReadModelTurn {
        dto: AgentReadModelTurnDto,
    },
    ReadPromptAssemblyRequest {
        dto: AgentReadPromptAssemblyRequestDto,
    },
    ResolveChatCommit {
        dto: AgentResolveChatCommitDto,
    },
    ResolvePromptAssembly {
        dto: Box<AgentResolvePromptAssemblyDto>,
    },
    ResolvePersistentStateMetadataUpdate {
        dto: AgentResolvePersistentStateMetadataUpdateDto,
    },
    PruneChatPersistentStates {
        dto: AgentPruneChatPersistentStatesDto,
    },
    CopyChatPersistentStates {
        dto: AgentCopyChatPersistentStatesDto,
    },
}

#[tauri::command]
pub async fn agent_profile_handle(
    request: AgentProfileRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let services = &app_state.services;
    match request {
        AgentProfileRequest::ListProfiles => {
            let list = run_command(
                "agent_profile_handle:list_profiles",
                "Failed to list agent profiles",
                services.agent_profile_service.list_profiles(),
            )
            .await?;
            to_json_value(AgentListProfilesResultDto {
                profiles: list.profiles,
                issues: list.issues,
            })
        }
        AgentProfileRequest::ListTools { dto } => {
            run_json_command(
                "agent_profile_handle:list_tools",
                "Failed to list agent tools",
                services
                    .agent_runtime_service
                    .tool_catalog_items(dto.unwrap_or_default().context),
            )
            .await
        }
        AgentProfileRequest::ResolveSystemPrompt { dto } => {
            let agent_system_prompt = run_command(
                "agent_profile_handle:resolve_system_prompt",
                "Failed to resolve agent system prompt",
                services
                    .agent_runtime_service
                    .resolve_agent_system_prompt(dto.profile_id.as_deref()),
            )
            .await?;
            to_json_value(AgentResolveSystemPromptResultDto {
                agent_system_prompt,
            })
        }
        AgentProfileRequest::LoadProfile { dto } => {
            let profile = run_command(
                "agent_profile_handle:load_profile",
                "Failed to load agent profile",
                services.agent_profile_service.load_profile(&dto.profile_id),
            )
            .await?;
            to_json_value(AgentLoadProfileResultDto { profile })
        }
        AgentProfileRequest::DiagnoseProfile { dto } => {
            run_json_command(
                "agent_profile_handle:diagnose_profile",
                "Failed to diagnose agent profile",
                services.agent_profile_diagnostic_service.diagnose_profile(
                    &dto.profile_id,
                    services.agent_runtime_service.tool_catalog(),
                ),
            )
            .await
        }
        AgentProfileRequest::SaveProfile { dto } => {
            run_json_command(
                "agent_profile_handle:save_profile",
                "Failed to save agent profile",
                services.agent_runtime_service.save_profile(dto.profile),
            )
            .await
        }
        AgentProfileRequest::DeleteProfile { dto } => {
            run_json_command(
                "agent_profile_handle:delete_profile",
                "Failed to delete agent profile",
                services
                    .agent_profile_service
                    .delete_profile(&dto.profile_id),
            )
            .await
        }
        AgentProfileRequest::RepairProfileFile { dto } => {
            run_json_command(
                "agent_profile_handle:repair_profile_file",
                "Failed to repair agent profile file",
                services
                    .agent_profile_service
                    .repair_profile_file(&dto.profile_id, dto.action),
            )
            .await
        }
        AgentProfileRequest::RetargetPresetRefs { dto } => {
            let result = run_command(
                format!(
                    "agent_profile_handle:retarget_preset_refs {}/{} -> {}/{}",
                    dto.from.api_id, dto.from.name, dto.to.api_id, dto.to.name
                ),
                "Failed to retarget agent profile preset refs",
                services
                    .agent_profile_service
                    .retarget_preset_refs(dto.from, dto.to),
            )
            .await?;
            to_json_value(AgentRetargetPresetRefsResultDto {
                updated: result.profile_ids.len() + usize::from(result.session_profile_updated),
                profile_ids: result
                    .profile_ids
                    .iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
                session_profile_updated: result.session_profile_updated,
            })
        }
        AgentProfileRequest::PreparePromptAssembly { dto } => {
            log_command("agent_profile_handle:prepare_prompt_assembly");
            let profile = services
                .prompt_assembly_service
                .resolve_profile(
                    dto.profile_id.as_deref(),
                    services.agent_runtime_service.tool_catalog(),
                )
                .await
                .map_err(map_command_error(
                    "Failed to resolve agent profile for prompt assembly",
                ))?;
            let visible_tools = services
                .agent_runtime_service
                .visible_model_tools(&profile)
                .await
                .map_err(map_command_error(
                    "Failed to resolve agent prompt assembly tool surface",
                ))?;
            let result = services
                .prompt_assembly_service
                .prepare_frontend_prompt_assembly(
                    *dto,
                    profile,
                    &visible_tools,
                    tt_domain::models::agent::AgentInvocationExitPolicy::RunFinishAllowed,
                )
                .await
                .map_err(map_command_error("Failed to prepare agent prompt assembly"))?;
            to_json_value(result)
        }
        AgentProfileRequest::BuildCurrentModelConnectionSnapshot { dto } => {
            log_command("agent_profile_handle:build_current_model_connection_snapshot");
            let current_model_connection = services
                .prompt_assembly_service
                .build_current_model_connection_snapshot(
                    &dto.settings,
                    &dto.model,
                    dto.secret_id.as_deref(),
                )
                .map_err(map_command_error(
                    "Failed to build current model connection snapshot",
                ))?;
            to_json_value(AgentBuildCurrentModelConnectionSnapshotResultDto {
                current_model_connection,
            })
        }
        AgentProfileRequest::ApplyCurrentModelConnectionSnapshot { dto } => {
            log_command("agent_profile_handle:apply_current_model_connection_snapshot");
            let settings = services
                .prompt_assembly_service
                .apply_current_model_connection_snapshot(
                    dto.settings,
                    &dto.current_model_connection,
                )
                .map_err(map_command_error(
                    "Failed to apply current model connection snapshot",
                ))?;
            to_json_value(AgentApplyCurrentModelConnectionSnapshotResultDto { settings })
        }
    }
}

#[tauri::command]
pub async fn agent_run_handle(
    request: AgentRunRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let services = &app_state.services;
    match request {
        AgentRunRequest::StartRun { dto } => {
            run_json_command(
                "agent_run_handle:start_run",
                "Failed to start agent run",
                services.agent_runtime_service.start_run(*dto),
            )
            .await
        }
        AgentRunRequest::ReadRunCheckpoint { dto } => {
            run_json_command(
                "agent_run_handle:read_run_checkpoint",
                "Failed to read agent run checkpoint",
                services.agent_runtime_service.read_run_checkpoint(dto),
            )
            .await
        }
        AgentRunRequest::ResumeRun { dto } => {
            run_json_command(
                "agent_run_handle:resume_run",
                "Failed to resume agent run",
                services.agent_runtime_service.resume_run(*dto),
            )
            .await
        }
        AgentRunRequest::FinishRunPresentation { dto } => {
            run_json_command(
                "agent_run_handle:finish_run_presentation",
                "Failed to finish agent run presentation",
                services.agent_runtime_service.finish_run_presentation(*dto),
            )
            .await
        }
        AgentRunRequest::CancelRun { dto } => {
            run_json_command(
                "agent_run_handle:cancel_run",
                "Failed to cancel agent run",
                services.agent_runtime_service.cancel_run(dto),
            )
            .await
        }
        AgentRunRequest::SubmitGuidance { dto } => {
            run_json_command(
                "agent_run_handle:submit_guidance",
                "Failed to submit agent run guidance",
                services.agent_runtime_service.submit_guidance(dto),
            )
            .await
        }
        AgentRunRequest::ListActiveRuns => {
            log_command("agent_run_handle:list_active_runs");
            to_json_value(services.agent_runtime_service.list_active_runs().await)
        }
        AgentRunRequest::ListRuns { dto } => {
            run_json_command(
                "agent_run_handle:list_runs",
                "Failed to list agent runs",
                services.agent_run_history_service.list_runs(*dto),
            )
            .await
        }
        AgentRunRequest::PlanRunPrune { dto } => {
            run_json_command(
                "agent_run_handle:plan_run_prune",
                "Failed to plan agent run prune",
                services.agent_run_history_service.plan_run_prune(dto),
            )
            .await
        }
        AgentRunRequest::ApplyRunPrune { dto } => {
            run_json_command(
                "agent_run_handle:apply_run_prune",
                "Failed to apply agent run prune",
                services.agent_run_history_service.apply_run_prune(dto),
            )
            .await
        }
        AgentRunRequest::ReadEvents { dto } => {
            run_json_command(
                "agent_run_handle:read_events",
                "Failed to read agent run events",
                services.agent_runtime_service.read_events(dto),
            )
            .await
        }
        AgentRunRequest::ReadWorkspaceFile { dto } => {
            run_json_command(
                "agent_run_handle:read_workspace_file",
                "Failed to read agent workspace file",
                services.agent_runtime_service.read_workspace_file(dto),
            )
            .await
        }
        AgentRunRequest::ReadTaskDetail { dto } => {
            run_json_command(
                "agent_run_handle:read_task_detail",
                "Failed to read agent task detail",
                services.agent_runtime_service.read_task_detail(dto),
            )
            .await
        }
        AgentRunRequest::ReadModelTurn { dto } => {
            run_json_command(
                "agent_run_handle:read_model_turn",
                "Failed to read agent model turn",
                services.agent_runtime_service.read_model_turn(dto),
            )
            .await
        }
        AgentRunRequest::ReadPromptAssemblyRequest { dto } => {
            run_json_command(
                "agent_run_handle:read_prompt_assembly_request",
                "Failed to read agent prompt assembly request",
                services
                    .agent_runtime_service
                    .read_prompt_assembly_request(dto),
            )
            .await
        }
        AgentRunRequest::ResolveChatCommit { dto } => {
            run_json_command(
                "agent_run_handle:resolve_chat_commit",
                "Failed to resolve agent chat commit",
                services.agent_runtime_service.resolve_chat_commit(dto),
            )
            .await
        }
        AgentRunRequest::ResolvePromptAssembly { dto } => {
            run_json_command(
                "agent_run_handle:resolve_prompt_assembly",
                "Failed to resolve agent prompt assembly",
                services.agent_runtime_service.resolve_prompt_assembly(*dto),
            )
            .await
        }
        AgentRunRequest::ResolvePersistentStateMetadataUpdate { dto } => {
            run_json_command(
                "agent_run_handle:resolve_persistent_state_metadata_update",
                "Failed to resolve agent persistent state metadata update",
                services
                    .agent_runtime_service
                    .resolve_persistent_state_metadata_update(dto),
            )
            .await
        }
        AgentRunRequest::PruneChatPersistentStates { dto } => {
            log_command("agent_run_handle:prune_chat_persistent_states");
            let result = prune_chat_persistent_states(dto, &app_state).await?;
            to_json_value(result)
        }
        AgentRunRequest::CopyChatPersistentStates { dto } => {
            run_json_command(
                "agent_run_handle:copy_chat_persistent_states",
                "Failed to copy agent chat persistent states",
                services.chat_service.copy_agent_persistent_states(
                    &AgentChatWorkspaceTarget {
                        chat_ref: dto.source_chat_ref,
                        stable_chat_id: dto.source_stable_chat_id,
                    },
                    &AgentChatWorkspaceTarget {
                        chat_ref: dto.target_chat_ref,
                        stable_chat_id: dto.target_stable_chat_id,
                    },
                ),
            )
            .await
        }
    }
}

#[tauri::command]
pub async fn read_agent_workspace_bytes(
    dto: AgentReadWorkspaceFileDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    log_command("read_agent_workspace_bytes");
    let bytes = app_state
        .services
        .agent_runtime_service
        .read_workspace_bytes(dto)
        .await
        .map_err(map_command_error("Failed to read agent workspace bytes"))?;
    Ok(tauri::ipc::Response::new(bytes))
}

async fn prune_chat_persistent_states(
    dto: AgentPruneChatPersistentStatesDto,
    app_state: &AppState,
) -> Result<AgentPruneChatPersistentStatesResultDto, CommandError> {
    let (character_id, file_name) = match &dto.chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => (character_id.as_str(), file_name.as_str()),
        AgentChatRef::Group { .. } => {
            return Err(
                map_command_error("Failed to prune agent persistent states")(
                    ApplicationError::ValidationError(
                        "agent.group_persistent_state_prune_unsupported".to_string(),
                    ),
                ),
            );
        }
    };

    let candidate_state_ids = dto.candidate_state_ids.ok_or_else(|| {
        map_command_error("Failed to prune agent persistent states")(
            ApplicationError::ValidationError(
                "agent.persistent_state_prune_candidates_required".to_string(),
            ),
        )
    })?;
    let payload = app_state
        .services
        .chat_service
        .get_chat_payload(character_id, file_name)
        .await
        .map_err(map_command_error(
            "Failed to read chat payload for agent prune",
        ))?;
    let retained_state_ids = collect_agent_persistent_state_ids(&payload);
    let target = AgentChatWorkspaceTarget {
        chat_ref: dto.chat_ref,
        stable_chat_id: dto.stable_chat_id,
    };

    app_state
        .services
        .chat_service
        .prune_agent_persistent_states(
            &target,
            AgentPersistentStatePruneRequest {
                retained_state_ids,
                candidate_state_ids,
            },
        )
        .await
        .map(|prune| AgentPruneChatPersistentStatesResultDto {
            workspace_id: prune.workspace_id,
            removed_state_ids: prune.removed_state_ids,
        })
        .map_err(map_command_error("Failed to prune agent persistent states"))
}

fn collect_agent_persistent_state_ids(payload: &[Value]) -> Vec<String> {
    let mut retained = BTreeSet::new();
    for item in payload {
        collect_agent_persistent_state_id_from_extra(item.get("extra"), &mut retained);
        if let Some(swipe_info) = item.get("swipe_info").and_then(Value::as_array) {
            for swipe in swipe_info {
                collect_agent_persistent_state_id_from_extra(swipe.get("extra"), &mut retained);
            }
        }
    }
    retained.into_iter().collect()
}

fn collect_agent_persistent_state_id_from_extra(
    extra: Option<&Value>,
    retained: &mut BTreeSet<String>,
) {
    let Some(state_id) = extra
        .and_then(|value| value.get("tauritavern"))
        .and_then(|value| value.get("agent"))
        .and_then(|value| value.get("persistStateId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return;
    };
    retained.insert(state_id.to_string());
}
