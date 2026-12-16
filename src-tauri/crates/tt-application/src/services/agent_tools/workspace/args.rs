use serde_json::{Map, Value};

use crate::errors::ApplicationError;
use crate::services::agent_workspace_scope::WorkspaceAccessPolicy;
use tt_domain::errors::DomainError;
use tt_domain::models::agent::{AgentToolResult, WorkspacePath};
use tt_domain::models::tool::ToolInvocation;

pub(super) use crate::services::agent_tools::common::{
    ToolStepError, ensure_only_args, optional_bool_arg, optional_usize_arg,
    required_raw_string_arg, required_trimmed_string_arg,
};

pub(crate) fn classify_workspace_io_error(
    call: &ToolInvocation,
    error: DomainError,
) -> Result<AgentToolResult, ApplicationError> {
    match ToolStepError::from_workspace_io(error) {
        ToolStepError::Model { code, message } => Ok(AgentToolResult::error(call, code, &message)),
        ToolStepError::Fatal(error) => Err(error),
    }
}

pub(super) fn optional_list_path_arg(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<WorkspacePath>, String> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }

    let Some(raw) = value.as_str() else {
        return Err(format!("{key} must be a string"));
    };
    let value = raw.trim();
    if value.is_empty() || value == "." || value == "./" {
        return Ok(None);
    }

    WorkspacePath::parse(value)
        .map(Some)
        .map_err(|error| error.to_string())
}

pub(super) fn parse_workspace_path(raw: &str) -> Result<WorkspacePath, ToolStepError> {
    WorkspacePath::parse(raw)
        .map_err(|error| ToolStepError::model("workspace.invalid_path", error.to_string()))
}

pub(super) fn ensure_visible_workspace_path(
    policy: &WorkspaceAccessPolicy,
    path: &WorkspacePath,
) -> Result<(), ToolStepError> {
    policy
        .ensure_visible(path)
        .map_err(|error| ToolStepError::model("workspace.path_not_visible", error.to_string()))
}

pub(super) fn ensure_writable_workspace_path(
    policy: &WorkspaceAccessPolicy,
    path: &WorkspacePath,
) -> Result<(), ToolStepError> {
    policy
        .ensure_writable(path)
        .map_err(|error| ToolStepError::model("workspace.path_not_writable", error.to_string()))
}
