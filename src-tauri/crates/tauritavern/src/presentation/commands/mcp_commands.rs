use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::{State, WebviewWindow};

use crate::{
    app::AppState,
    presentation::{
        commands::{
            helpers::{log_command, map_command_error, run_json_command, to_json_value},
            user_endpoint_access::ensure_user_endpoint_access,
        },
        errors::CommandError,
    },
};
use tt_application::dto::mcp_dto::{
    CallLegacyMcpToolDto, CreateMcpServerDto, McpExecutionCallIdDto, McpRegistrationIdDto,
    McpTestCallIdDto, SetMcpServerStateDto, SetMcpToolDescriptionOverrideDto,
    SetMcpToolPermissionDto, TestMcpToolCallDto, UpdateMcpServerDto,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum McpRequest {
    ListServers,
    CreateServer {
        dto: CreateMcpServerDto,
    },
    UpdateServer {
        dto: UpdateMcpServerDto,
    },
    SetServerState {
        dto: SetMcpServerStateDto,
    },
    RemoveServer {
        dto: McpRegistrationIdDto,
    },
    SetToolPermission {
        dto: SetMcpToolPermissionDto,
    },
    SetToolDescriptionOverride {
        dto: SetMcpToolDescriptionOverrideDto,
    },
    StartTestCall {
        dto: McpTestCallIdDto,
    },
    CancelTestCall {
        dto: McpTestCallIdDto,
    },
    ListLegacyTools,
    StartLegacyToolCall {
        dto: McpExecutionCallIdDto,
    },
    CancelLegacyToolCall {
        dto: McpExecutionCallIdDto,
    },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum McpNetworkRequest {
    DiscoverTools {
        dto: McpRegistrationIdDto,
        locale: String,
    },
    RefreshTools {
        dto: McpRegistrationIdDto,
        locale: String,
    },
    TestToolCall {
        dto: TestMcpToolCallDto,
        locale: String,
    },
    CallLegacyTool {
        dto: CallLegacyMcpToolDto,
        locale: String,
    },
}

#[tauri::command]
pub async fn mcp_handle(
    request: McpRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.runtime.mcp_service;
    match request {
        McpRequest::ListServers => {
            run_json_command(
                "mcp_handle:list_servers",
                "Failed to list MCP servers",
                service.list_servers(),
            )
            .await
        }
        McpRequest::CreateServer { dto } => {
            run_json_command(
                "mcp_handle:create_server",
                "Failed to create MCP server",
                service.create_server(
                    dto.display_name,
                    dto.endpoint,
                    dto.headers,
                    dto.protocol_version,
                ),
            )
            .await
        }
        McpRequest::UpdateServer { dto } => {
            run_json_command(
                "mcp_handle:update_server",
                "Failed to update MCP server",
                service.update_server(
                    &dto.registration_id,
                    dto.display_name,
                    dto.endpoint,
                    dto.headers,
                    dto.protocol_version,
                ),
            )
            .await
        }
        McpRequest::SetServerState { dto } => {
            run_json_command(
                "mcp_handle:set_server_state",
                "Failed to update MCP server state",
                service.set_server_state(&dto.registration_id, dto.state),
            )
            .await
        }
        McpRequest::RemoveServer { dto } => {
            run_json_command(
                "mcp_handle:remove_server",
                "Failed to remove MCP server",
                service.remove_server(&dto.registration_id),
            )
            .await
        }
        McpRequest::SetToolPermission { dto } => {
            run_json_command(
                "mcp_handle:set_tool_permission",
                "Failed to update MCP tool permission",
                service.set_tool_permission(&dto.registration_id, dto.native_name, dto.permission),
            )
            .await
        }
        McpRequest::SetToolDescriptionOverride { dto } => {
            run_json_command(
                "mcp_handle:set_tool_description_override",
                "Failed to update MCP tool description override",
                service.set_tool_description_override(
                    &dto.registration_id,
                    dto.native_name,
                    dto.override_,
                ),
            )
            .await
        }
        McpRequest::StartTestCall { dto } => {
            run_json_command(
                "mcp_handle:start_test_call",
                "Failed to prepare MCP test call",
                service.start_call(&dto.call_id),
            )
            .await
        }
        McpRequest::CancelTestCall { dto } => {
            run_json_command(
                "mcp_handle:cancel_test_call",
                "Failed to cancel MCP test call",
                service.cancel_call(&dto.call_id),
            )
            .await
        }
        McpRequest::ListLegacyTools => {
            run_json_command(
                "mcp_handle:list_legacy_tools",
                "Failed to list Legacy MCP tools",
                service.list_legacy_tools_cached(),
            )
            .await
        }
        McpRequest::StartLegacyToolCall { dto } => {
            run_json_command(
                "mcp_handle:start_legacy_tool_call",
                "Failed to prepare Legacy MCP tool call",
                service.start_call(&dto.execution_call_id),
            )
            .await
        }
        McpRequest::CancelLegacyToolCall { dto } => {
            run_json_command(
                "mcp_handle:cancel_legacy_tool_call",
                "Failed to cancel Legacy MCP tool call",
                service.cancel_call(&dto.execution_call_id),
            )
            .await
        }
    }
}

#[tauri::command]
pub async fn mcp_network_handle(
    request: McpNetworkRequest,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let services = &app_state.services;
    match request {
        McpNetworkRequest::DiscoverTools { dto, locale } => {
            log_command("mcp_network_handle:discover_tools");
            ensure_registration_access(&dto.registration_id, &locale, &window, &app_state).await?;
            let result = services
                .runtime
                .mcp_service
                .discover_tools(&dto.registration_id)
                .await
                .map_err(map_command_error("Failed to discover MCP tools"))?;
            to_json_value(result)
        }
        McpNetworkRequest::RefreshTools { dto, locale } => {
            log_command("mcp_network_handle:refresh_tools");
            ensure_registration_access(&dto.registration_id, &locale, &window, &app_state).await?;
            let result = services
                .runtime
                .mcp_service
                .refresh_tools(&dto.registration_id)
                .await
                .map_err(map_command_error("Failed to refresh MCP tools"))?;
            to_json_value(result)
        }
        McpNetworkRequest::TestToolCall { dto, locale } => {
            log_command("mcp_network_handle:test_tool_call");
            ensure_registration_access(&dto.registration_id, &locale, &window, &app_state).await?;
            let outcome = services
                .runtime
                .mcp_service
                .test_call(
                    &dto.call_id,
                    &dto.registration_id,
                    dto.native_name,
                    dto.arguments_json,
                )
                .await
                .map_err(map_command_error("Failed to test MCP tool call"))?;
            to_json_value(outcome)
        }
        McpNetworkRequest::CallLegacyTool { dto, locale } => {
            log_command("mcp_network_handle:call_legacy_tool");
            ensure_user_endpoint_access(
                services
                    .runtime
                    .mcp_service
                    .resolve_tool_user_endpoint(&dto.tool_id)
                    .await
                    .as_ref(),
                &locale,
                &window,
                &services.platform.user_endpoint_access_service,
            )
            .await?;
            let outcome = services
                .runtime
                .mcp_service
                .call_legacy_tool(&dto.execution_call_id, &dto.tool_id, dto.arguments_json)
                .await
                .map_err(map_command_error("Failed to call Legacy MCP tool"))?;
            to_json_value(outcome)
        }
    }
}

async fn ensure_registration_access(
    registration_id: &str,
    locale: &str,
    window: &WebviewWindow,
    app_state: &AppState,
) -> Result<(), CommandError> {
    let services = &app_state.services;
    ensure_user_endpoint_access(
        services
            .runtime
            .mcp_service
            .resolve_user_endpoint(registration_id)
            .await
            .as_ref(),
        locale,
        window,
        &services.platform.user_endpoint_access_service,
    )
    .await
}
