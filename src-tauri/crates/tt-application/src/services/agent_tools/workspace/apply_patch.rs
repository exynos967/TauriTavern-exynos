use serde::Serialize;
use serde_json::{Map, Value};

use super::args::{
    ToolStepError, ensure_writable_workspace_path, optional_bool_arg, parse_workspace_path,
    required_raw_string_arg, required_trimmed_string_arg,
};
use crate::services::agent_workspace_scope::ScopedWorkspaceFs;
use tt_domain::errors::{DomainError, WorkspaceWriteConflictKind};
use tt_domain::models::agent::AgentToolResult;
use tt_domain::models::tool::ToolInvocation;
use tt_domain::text_metrics::TextMetrics;
use tt_ports::workspace_fs::{WorkspaceFs, WorkspaceWriteGuard};

use super::super::dispatcher::AgentToolEffect;
use super::super::session::AgentToolSession;
use super::super::structured::{TextMetricsPayload, structured_value};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceApplyPatchStructured<'a> {
    path: &'a str,
    #[serde(flatten)]
    metrics: TextMetricsPayload,
    old_sha256: &'a str,
    sha256: &'a str,
    replacements: usize,
}

pub(in crate::services::agent_tools) async fn apply_patch(
    workspace: &ScopedWorkspaceFs,
    call: &ToolInvocation,
    args: &Map<String, Value>,
    session: &mut AgentToolSession,
) -> Result<(AgentToolResult, AgentToolEffect), ToolStepError> {
    let policy = &workspace.policy;
    let workspace_files: &dyn WorkspaceFs = workspace;
    let path = required_trimmed_string_arg(args, "path")
        .ok_or_else(|| ToolStepError::invalid_args("path is required"))?;
    let old_string = required_raw_string_arg(args, "old_string")
        .ok_or_else(|| ToolStepError::invalid_args("old_string is required"))?;
    let new_string = required_raw_string_arg(args, "new_string")
        .ok_or_else(|| ToolStepError::invalid_args("new_string is required"))?;
    let replace_all = optional_bool_arg(args, "replace_all")
        .map_err(ToolStepError::invalid_args)?
        .unwrap_or(false);

    if old_string.is_empty() {
        return Err(ToolStepError::model(
            "workspace.patch_empty_old_string",
            "old_string cannot be empty",
        ));
    }
    if old_string == new_string {
        return Err(ToolStepError::model(
            "workspace.patch_no_change",
            "old_string and new_string are identical",
        ));
    }

    let path = parse_workspace_path(path)?;
    ensure_writable_workspace_path(policy, &path)?;
    let path_key = path.as_str().to_string();
    let read_state = session.read_state(&path_key).cloned().ok_or_else(|| {
        ToolStepError::model(
            "workspace.patch_requires_read",
            "file must be read with workspace_read_file before applying a patch",
        )
    })?;
    if read_state.patch_requires_full_read() {
        return Err(ToolStepError::model(
            "workspace.patch_requires_full_read",
            "a previous patch attempt for this file failed. Fully read the file with workspace_read_file before applying another patch.",
        ));
    }
    let patch_uses_partial_read = !read_state.full_read;
    if patch_uses_partial_read && replace_all {
        session.require_full_read_before_patch(&path_key);
        return Err(ToolStepError::model(
            "workspace.patch_requires_full_read",
            "replace_all can modify text outside the range you read. Fully read the file with workspace_read_file before using replace_all.",
        ));
    }
    if patch_uses_partial_read && !read_state.old_string_was_observed(old_string) {
        session.require_full_read_before_patch(&path_key);
        return Err(ToolStepError::model(
            "workspace.patch_requires_full_read",
            "old_string was not in the text you have read for this file. Fully read the file with workspace_read_file before retrying the patch.",
        ));
    }

    let file = workspace_files
        .read_text(&path)
        .await
        .map_err(ToolStepError::from_workspace_io)?;
    if file.sha256 != read_state.sha256 {
        if patch_uses_partial_read {
            session.require_full_read_before_patch(&path_key);
        }
        return Err(ToolStepError::model(
            "workspace.patch_stale_file",
            if patch_uses_partial_read {
                "file changed since your last read. Fully read the file with workspace_read_file before patching it."
            } else {
                "file changed since your last full read. Read the file again before patching it."
            },
        ));
    }

    let matches = file.text.matches(old_string).count();
    if matches == 0 {
        if patch_uses_partial_read {
            session.require_full_read_before_patch(&path_key);
        }
        return Err(ToolStepError::model(
            "workspace.patch_old_string_not_found",
            if patch_uses_partial_read {
                "old_string was not found in the file. Fully read the file with workspace_read_file before retrying the patch."
            } else {
                "old_string was not found in the file"
            },
        ));
    }
    if matches > 1 && !replace_all {
        if patch_uses_partial_read {
            session.require_full_read_before_patch(&path_key);
        }
        return Err(ToolStepError::model(
            "workspace.patch_old_string_not_unique",
            patch_not_unique_message(matches, patch_uses_partial_read),
        ));
    }

    let updated = if replace_all {
        file.text.replace(old_string, new_string)
    } else {
        file.text.replacen(old_string, new_string, 1)
    };
    let old_sha256 = file.sha256.clone();
    let file = match workspace_files
        .write_text(
            &path,
            &updated,
            WorkspaceWriteGuard::MustMatchSha256(old_sha256.clone()),
        )
        .await
    {
        Ok(file) => file,
        Err(DomainError::WorkspaceWriteConflict { kind, .. }) => {
            if patch_uses_partial_read {
                session.require_full_read_before_patch(&path_key);
            }
            return Err(patch_conflict_error(kind, patch_uses_partial_read));
        }
        Err(error) => return Err(ToolStepError::from_workspace_io(error)),
    };
    if patch_uses_partial_read {
        session.remember_partial_patch(&file, old_string, new_string);
    } else {
        session.remember_file(&file, true);
    }
    let metrics = TextMetrics::from_text(&file.text);

    let mut result = AgentToolResult::ok(
        call,
        format!(
            "Patched {} with {} replacement(s); file now has {} chars / {} words.",
            file.path.as_str(),
            matches,
            metrics.chars,
            metrics.words
        ),
        structured_value(WorkspaceApplyPatchStructured {
            path: file.path.as_str(),
            metrics: metrics.into(),
            old_sha256: old_sha256.as_str(),
            sha256: file.sha256.as_str(),
            replacements: matches,
        }),
    );
    result.resource_refs = vec![file.path.as_str().to_string()];

    Ok((
        result,
        AgentToolEffect::WorkspaceFilePatched {
            file,
            replacements: matches,
            old_sha256,
        },
    ))
}

fn patch_not_unique_message(matches: usize, require_full_read: bool) -> String {
    if require_full_read {
        format!(
            "old_string matched {matches} times in the file. Fully read the file with workspace_read_file before retrying with more context, or use replace_all after a full read."
        )
    } else {
        format!("old_string matched {matches} times; provide more context or set replace_all=true")
    }
}

fn patch_conflict_error(
    kind: WorkspaceWriteConflictKind,
    require_full_read: bool,
) -> ToolStepError {
    let changed_message = if require_full_read {
        "file changed before the patch could be written. Fully read the file with workspace_read_file before patching it."
    } else {
        "file changed before the patch could be written. Read the file again before patching it."
    };
    let message = match kind {
        WorkspaceWriteConflictKind::AlreadyExists { .. }
        | WorkspaceWriteConflictKind::Stale {
            actual_sha256: Some(_),
            ..
        } => changed_message,
        WorkspaceWriteConflictKind::Stale {
            actual_sha256: None,
            ..
        } => {
            "file changed before the patch could be written and is no longer present. Read the parent directory before patching again."
        }
    };
    ToolStepError::model("workspace.patch_stale_file", message)
}
