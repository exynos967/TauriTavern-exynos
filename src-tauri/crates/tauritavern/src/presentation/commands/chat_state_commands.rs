use std::collections::BTreeSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{
    log_command, map_command_error, run_json_command, to_json_value,
};
use crate::presentation::errors::CommandError;
use tt_domain::models::chat_state::SceneWorkingSet;

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ChatStateRequest {
    GetState {
        workspace_key: String,
        state_id: String,
    },
    ListStates {
        workspace_key: String,
    },
    CommitState {
        workspace_key: String,
        #[serde(default)]
        parent_state_id: Option<String>,
        #[serde(default)]
        run_id: Option<String>,
        #[serde(default)]
        variables: Map<String, Value>,
        #[serde(default)]
        scene_working_set: SceneWorkingSet,
        #[serde(default)]
        persist_manifest_json: Option<String>,
    },
    ForkWorkspaceStates {
        source_workspace_key: String,
        target_workspace_key: String,
        #[serde(default)]
        kept_messages: Vec<Value>,
    },
    PruneUnreachableStates {
        workspace_key: String,
        retained_state_ids: Vec<String>,
    },
    PrunePersistedChatStates {
        chat_ref: tt_domain::models::agent::AgentChatRef,
        stable_chat_id: String,
    },
    GetGlobalVariables,
    SetGlobalVariables {
        variables: Map<String, Value>,
    },
    PatchGlobalVariables {
        #[serde(default)]
        set: Map<String, Value>,
        #[serde(default)]
        delete: Vec<String>,
    },
}

#[tauri::command]
pub async fn chat_state_handle(
    request: ChatStateRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.runtime.chat_state_service;
    match request {
        ChatStateRequest::GetState {
            workspace_key,
            state_id,
        } => {
            run_json_command(
                "chat_state_handle:get_state",
                "Failed to get chat state version",
                service.get_state(&workspace_key, &state_id),
            )
            .await
        }
        ChatStateRequest::ListStates { workspace_key } => {
            run_json_command(
                "chat_state_handle:list_states",
                "Failed to list chat state versions",
                service.list_states(&workspace_key),
            )
            .await
        }
        ChatStateRequest::CommitState {
            workspace_key,
            parent_state_id,
            run_id,
            variables,
            scene_working_set,
            persist_manifest_json,
        } => {
            run_json_command(
                "chat_state_handle:commit_state",
                "Failed to commit chat state version",
                service.commit_next_state(
                    &workspace_key,
                    parent_state_id.as_deref(),
                    run_id.as_deref(),
                    variables,
                    scene_working_set,
                    persist_manifest_json,
                ),
            )
            .await
        }
        ChatStateRequest::ForkWorkspaceStates {
            source_workspace_key,
            target_workspace_key,
            kept_messages,
        } => {
            run_json_command(
                "chat_state_handle:fork_workspace_states",
                "Failed to fork chat workspace states",
                service.fork_chat_states(
                    &source_workspace_key,
                    &target_workspace_key,
                    &kept_messages,
                ),
            )
            .await
        }
        ChatStateRequest::PruneUnreachableStates {
            workspace_key,
            retained_state_ids,
        } => {
            log_command("chat_state_handle:prune_unreachable_states");
            let retained: BTreeSet<String> = retained_state_ids.into_iter().collect();
            let removed = service
                .prune_with_retained_ids(&workspace_key, &retained)
                .await
                .map_err(map_command_error("Failed to prune chat states"))?;
            to_json_value(removed)
        }
        ChatStateRequest::PrunePersistedChatStates {
            chat_ref,
            stable_chat_id,
        } => {
            log_command("chat_state_handle:prune_persisted_chat_states");
            let target =
                tt_application::services::agent_workspace_lifecycle_service::AgentChatWorkspaceTarget {
                    chat_ref: chat_ref.clone(),
                    stable_chat_id: stable_chat_id.clone(),
                };
            let removed = app_state
                .services
                .runtime
                .agent_workspace_lifecycle_service
                .with_inactive_chat_workspace(&target, || {
                    service.prune_persisted_chat_states(&chat_ref, &stable_chat_id)
                })
                .await
                .map_err(map_command_error("Failed to prune persisted chat states"))?;
            to_json_value(removed)
        }
        ChatStateRequest::GetGlobalVariables => {
            run_json_command(
                "chat_state_handle:get_global_variables",
                "Failed to get global variables",
                service.get_global_variables(),
            )
            .await
        }
        ChatStateRequest::SetGlobalVariables { variables } => {
            run_json_command(
                "chat_state_handle:set_global_variables",
                "Failed to set global variables",
                service.set_global_variables(variables),
            )
            .await
        }
        ChatStateRequest::PatchGlobalVariables { set, delete } => {
            run_json_command(
                "chat_state_handle:patch_global_variables",
                "Failed to patch global variables",
                service.patch_global_variables(set, delete),
            )
            .await
        }
    }
}
