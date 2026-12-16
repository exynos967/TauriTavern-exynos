use serde::Serialize;
use serde_json::{Map, Value};

use super::args::{
    ToolStepError, ensure_visible_workspace_path, optional_list_path_arg, optional_usize_arg,
};
use super::render::render_file_list;
use super::{DEFAULT_LIST_DEPTH, MAX_LIST_DEPTH, MAX_LIST_ENTRIES};
use crate::services::agent_workspace_scope::ScopedWorkspaceFs;
use tt_domain::errors::DomainError;
use tt_domain::models::agent::AgentToolResult;
use tt_domain::models::tool::ToolInvocation;
use tt_ports::workspace_fs::{WorkspaceEntryKind, WorkspaceFs};

use super::super::dispatcher::AgentToolEffect;
use super::super::structured::structured_value;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceListFilesStructured<'a> {
    entries: Vec<WorkspaceListEntryStructured<'a>>,
    truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceListEntryStructured<'a> {
    path: &'a str,
    kind: &'static str,
}

pub(in crate::services::agent_tools) async fn list_files(
    workspace: &ScopedWorkspaceFs,
    call: &ToolInvocation,
    args: &Map<String, Value>,
) -> Result<(AgentToolResult, AgentToolEffect), ToolStepError> {
    let policy = &workspace.policy;
    let workspace_files: &dyn WorkspaceFs = workspace;
    let path = optional_list_path_arg(args, "path").map_err(ToolStepError::invalid_args)?;
    if let Some(path) = &path {
        ensure_visible_workspace_path(policy, path)?;
    }
    let depth = optional_usize_arg(args, "depth")
        .map_err(ToolStepError::invalid_args)?
        .unwrap_or(DEFAULT_LIST_DEPTH);
    if depth > MAX_LIST_DEPTH {
        return Err(ToolStepError::model(
            "workspace.list_depth_too_large",
            format!("depth must be <= {MAX_LIST_DEPTH}"),
        ));
    }

    let list = match workspace_files
        .list_files(path.as_ref(), depth, MAX_LIST_ENTRIES)
        .await
    {
        Ok(list) => list,
        Err(DomainError::NotFound(message)) => {
            return Err(ToolStepError::model("workspace.path_not_found", message));
        }
        Err(error) => return Err(error.into()),
    };

    let entries = list
        .entries
        .iter()
        .map(|entry| WorkspaceListEntryStructured {
            path: entry.path.as_str(),
            kind: match entry.kind {
                WorkspaceEntryKind::File => "file",
                WorkspaceEntryKind::Directory => "directory",
            },
        })
        .collect::<Vec<_>>();
    let content = render_file_list(&list);

    let mut result = AgentToolResult::ok(
        call,
        content,
        structured_value(WorkspaceListFilesStructured {
            entries,
            truncated: list.truncated,
        }),
    );
    result.resource_refs = list
        .entries
        .iter()
        .map(|entry| entry.path.as_str().to_string())
        .collect();
    Ok((result, AgentToolEffect::None))
}
