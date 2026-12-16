use serde::Serialize;
use serde_json::{Map, Value};

use super::args::{
    ToolStepError, ensure_writable_workspace_path, parse_workspace_path, required_raw_string_arg,
    required_trimmed_string_arg,
};
use crate::services::agent_workspace_scope::ScopedWorkspaceFs;
use tt_domain::errors::{DomainError, WorkspaceWriteConflictKind};
use tt_domain::models::agent::{AgentToolResult, WorkspaceFileWriteMode};
use tt_domain::models::tool::ToolInvocation;
use tt_domain::text_metrics::TextMetrics;
use tt_ports::workspace_fs::{WorkspaceAppendResult, WorkspaceFs, WorkspaceWriteGuard};

use super::super::dispatcher::AgentToolEffect;
use super::super::session::AgentToolSession;
use super::super::structured::{TextMetricsPayload, structured_value};

const WRITE_MODE_INVALID_MESSAGE: &str = "mode must be `replace` or `append`";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceWriteFileStructured<'a> {
    path: &'a str,
    mode: WorkspaceFileWriteMode,
    #[serde(flatten)]
    metrics: TextMetricsPayload,
    sha256: &'a str,
}

pub(in crate::services::agent_tools) async fn write_file(
    workspace: &ScopedWorkspaceFs,
    call: &ToolInvocation,
    args: &Map<String, Value>,
    session: &mut AgentToolSession,
) -> Result<(AgentToolResult, AgentToolEffect), ToolStepError> {
    let policy = &workspace.policy;
    let workspace_files: &dyn WorkspaceFs = workspace;
    let path = required_trimmed_string_arg(args, "path")
        .ok_or_else(|| ToolStepError::invalid_args("path is required"))?;
    let content = required_raw_string_arg(args, "content")
        .ok_or_else(|| ToolStepError::invalid_args("content is required"))?;
    let mode = parse_write_mode(args)
        .map_err(|message| ToolStepError::model("workspace.write_mode_invalid", message))?;

    let path = parse_workspace_path(path)?;
    ensure_writable_workspace_path(policy, &path)?;
    let (file, file_is_fully_known) = match mode {
        WorkspaceFileWriteMode::Replace => {
            let write_guard = match workspace_files.metadata(Some(&path)).await {
                Ok(_) => match session.read_state(path.as_str()) {
                    Some(read) => WorkspaceWriteGuard::MustMatchSha256(read.sha256.clone()),
                    None => WorkspaceWriteGuard::MustNotExist,
                },
                // A removed or moved file can be recreated despite an old read state.
                Err(DomainError::NotFound(_)) => WorkspaceWriteGuard::MustNotExist,
                Err(error) => return Err(ToolStepError::from_workspace_io(error)),
            };
            match workspace_files
                .write_text(&path, content, write_guard)
                .await
            {
                Ok(file) => (file, true),
                Err(DomainError::WorkspaceWriteConflict { kind, .. }) => {
                    return Err(write_conflict_error(kind));
                }
                Err(error) => return Err(ToolStepError::from_workspace_io(error)),
            }
        }
        WorkspaceFileWriteMode::Append => {
            workspace_files.create_parent(&path).await?;
            let result = workspace_files
                .append_text(&path, content)
                .await
                .map_err(ToolStepError::from_workspace_io)?;
            let file_is_fully_known = appended_file_is_fully_known(session, path.as_str(), &result);
            (result.file, file_is_fully_known)
        }
    };
    if file_is_fully_known {
        session.remember_file(&file, true);
    }
    let metrics = TextMetrics::from_text(&file.text);

    let mut result = AgentToolResult::ok(
        call,
        format!(
            "{} {} chars / {} words to {}.",
            write_mode_past_tense(mode),
            metrics.chars,
            metrics.words,
            file.path.as_str()
        ),
        structured_value(WorkspaceWriteFileStructured {
            path: file.path.as_str(),
            mode,
            metrics: metrics.into(),
            sha256: file.sha256.as_str(),
        }),
    );
    result.resource_refs = vec![file.path.as_str().to_string()];

    Ok((result, AgentToolEffect::WorkspaceFileWritten { file, mode }))
}

fn parse_write_mode(args: &Map<String, Value>) -> Result<WorkspaceFileWriteMode, &'static str> {
    let Some(value) = args.get("mode") else {
        return Ok(WorkspaceFileWriteMode::Replace);
    };
    let Some(raw) = value.as_str() else {
        return Err(WRITE_MODE_INVALID_MESSAGE);
    };
    match raw.trim() {
        "replace" => Ok(WorkspaceFileWriteMode::Replace),
        "append" => Ok(WorkspaceFileWriteMode::Append),
        _ => Err(WRITE_MODE_INVALID_MESSAGE),
    }
}

fn appended_file_is_fully_known(
    session: &AgentToolSession,
    path: &str,
    result: &WorkspaceAppendResult,
) -> bool {
    match result.previous_sha256.as_deref() {
        None => true,
        Some(previous_sha256) => session
            .read_state(path)
            .is_some_and(|state| state.full_read && state.sha256 == previous_sha256),
    }
}

fn write_mode_past_tense(mode: WorkspaceFileWriteMode) -> &'static str {
    match mode {
        WorkspaceFileWriteMode::Replace => "Wrote",
        WorkspaceFileWriteMode::Append => "Appended",
    }
}

fn write_conflict_error(kind: WorkspaceWriteConflictKind) -> ToolStepError {
    match kind {
        WorkspaceWriteConflictKind::AlreadyExists { .. } => ToolStepError::model(
            "workspace.write_requires_read",
            "file already exists; read it with workspace_read_file before rewriting it",
        ),
        WorkspaceWriteConflictKind::Stale {
            actual_sha256: Some(_),
            ..
        } => ToolStepError::model(
            "workspace.write_stale_file",
            "file changed since you last read or wrote it. Read the file again before rewriting it.",
        ),
        WorkspaceWriteConflictKind::Stale {
            actual_sha256: None,
            ..
        } => ToolStepError::model(
            "workspace.write_stale_file",
            "file changed since you last read or wrote it and is no longer present. Read the parent directory before writing again.",
        ),
    }
}
