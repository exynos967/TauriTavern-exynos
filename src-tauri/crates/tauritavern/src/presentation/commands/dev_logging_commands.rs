use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::{State, WebviewWindow};

use crate::app::dev_observability::DevObservabilityHub;
use crate::platform::file_transfer;
use crate::presentation::commands::bridge::{VersionInfo, get_client_version};
use crate::presentation::commands::file_transfer_commands::DeliveryResult;
use crate::presentation::commands::helpers::{log_command, to_json_value};
use crate::presentation::errors::CommandError;
use tt_application::dto::dev_observability_dto::{
    DevBundleVersionDto, FrontendLogEntryDto, FrontendLogEntrySnapshotDto,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DevlogRequest {
    AppendFrontendLogs {
        entries: Vec<FrontendLogEntryDto>,
    },
    SetBackendLogStreamEnabled {
        enabled: bool,
    },
    GetBackendLogTail {
        limit: Option<u32>,
    },
    SetLlmApiLogStreamEnabled {
        enabled: bool,
    },
    GetLlmApiLogIndex {
        limit: Option<u32>,
    },
    GetLlmApiLogPreview {
        id: u64,
    },
    GetLlmApiLogView {
        id: u64,
    },
    GetLlmApiLogRaw {
        id: u64,
    },
    #[serde(rename_all = "camelCase")]
    ExportBundle {
        frontend_entries: Vec<FrontendLogEntrySnapshotDto>,
    },
}

#[tauri::command]
pub async fn devlog_handle(
    request: DevlogRequest,
    window: WebviewWindow,
    observability: State<'_, Arc<DevObservabilityHub>>,
) -> Result<Value, CommandError> {
    match request {
        DevlogRequest::AppendFrontendLogs { entries } => {
            log_command("devlog_handle:append_frontend_logs");
            for entry in entries {
                let normalized_level = entry.level.trim().to_ascii_lowercase();
                let message = match entry.target.as_deref() {
                    Some(target) => format!("[{target}] {}", entry.message),
                    None => entry.message,
                };
                match normalized_level.as_str() {
                    "debug" => tracing::debug!(target: "frontend", "{message}"),
                    "warn" | "warning" => tracing::warn!(target: "frontend", "{message}"),
                    "error" => tracing::error!(target: "frontend", "{message}"),
                    _ => tracing::info!(target: "frontend", "{message}"),
                }
            }
            Ok(Value::Null)
        }
        DevlogRequest::SetBackendLogStreamEnabled { enabled } => {
            log_command("devlog_handle:set_backend_log_stream_enabled");
            observability.set_backend_stream_enabled(enabled);
            Ok(Value::Null)
        }
        DevlogRequest::GetBackendLogTail { limit } => {
            log_command("devlog_handle:get_backend_log_tail");
            let limit = limit.unwrap_or(800) as usize;
            to_json_value(observability.tail_backend_logs(limit))
        }
        DevlogRequest::SetLlmApiLogStreamEnabled { enabled } => {
            log_command("devlog_handle:set_llm_api_log_stream_enabled");
            observability.set_llm_api_stream_enabled(enabled);
            Ok(Value::Null)
        }
        DevlogRequest::GetLlmApiLogIndex { limit } => {
            log_command("devlog_handle:get_llm_api_log_index");
            let limit = limit.unwrap_or(50).max(1) as usize;
            to_json_value(observability.tail_llm_api_index(limit))
        }
        DevlogRequest::GetLlmApiLogPreview { id } => {
            log_command(format!("devlog_handle:get_llm_api_log_preview {id}"));
            to_json_value(
                observability
                    .get_llm_api_preview(id)
                    .await
                    .map_err(CommandError::from)?,
            )
        }
        DevlogRequest::GetLlmApiLogView { id } => {
            log_command(format!("devlog_handle:get_llm_api_log_view {id}"));
            to_json_value(
                observability
                    .get_llm_api_view(id)
                    .await
                    .map_err(CommandError::from)?,
            )
        }
        DevlogRequest::GetLlmApiLogRaw { id } => {
            log_command(format!("devlog_handle:get_llm_api_log_raw {id}"));
            to_json_value(
                observability
                    .get_llm_api_raw(id)
                    .await
                    .map_err(CommandError::from)?,
            )
        }
        DevlogRequest::ExportBundle { frontend_entries } => {
            log_command("devlog_handle:export_bundle");
            let output_path = observability
                .export_bundle(
                    frontend_entries,
                    dev_bundle_version_dto(get_client_version()?),
                )
                .await?;
            let file_name = format!(
                "tauritavern-dev-bundle-{}.zip",
                chrono::Utc::now().format("%Y%m%d-%H%M%S")
            );
            let delivered: DeliveryResult =
                file_transfer::deliver(&window, output_path, &file_name)
                    .await?
                    .into();
            to_json_value(delivered)
        }
    }
}

fn dev_bundle_version_dto(version: VersionInfo) -> DevBundleVersionDto {
    DevBundleVersionDto {
        agent: version.agent,
        pkg_version: version.pkg_version,
        tauri_version: version.tauri_version,
        git_revision: version.git_revision,
        git_branch: version.git_branch,
    }
}
