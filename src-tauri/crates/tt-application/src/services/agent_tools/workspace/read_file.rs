use serde::Serialize;
use serde_json::{Map, Value};

use super::args::{
    ToolStepError, ensure_only_args, ensure_visible_workspace_path, optional_usize_arg,
    parse_workspace_path, required_trimmed_string_arg,
};
use super::{MAX_READ_BYTES, MAX_READ_CHARS, MAX_READ_LINES};
use crate::services::agent_workspace_scope::ScopedWorkspaceFs;
use tt_domain::models::agent::AgentToolResult;
use tt_domain::models::tool::ToolInvocation;
use tt_domain::text_lines::TextLineSelection;
use tt_domain::text_metrics::TextMetrics;
use tt_ports::workspace_fs::WorkspaceFs;

use super::super::dispatcher::AgentToolEffect;
use super::super::session::AgentToolSession;
use super::super::structured::{TextLineRangePayload, structured_value};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceReadFileStructured<'a> {
    path: &'a str,
    sha256: &'a str,
    #[serde(flatten)]
    range: TextLineRangePayload,
    full_read: bool,
}

pub(in crate::services::agent_tools) async fn read_file(
    workspace: &ScopedWorkspaceFs,
    call: &ToolInvocation,
    args: &Map<String, Value>,
    session: &mut AgentToolSession,
) -> Result<(AgentToolResult, AgentToolEffect), ToolStepError> {
    let policy = &workspace.policy;
    let workspace_files: &dyn WorkspaceFs = workspace;
    ensure_only_args(args, &["path", "start_line", "line_count"])
        .map_err(ToolStepError::invalid_args)?;
    let path = required_trimmed_string_arg(args, "path")
        .ok_or_else(|| ToolStepError::invalid_args("path is required"))?;
    let path = parse_workspace_path(path)?;
    ensure_visible_workspace_path(policy, &path)?;

    let start_line = optional_usize_arg(args, "start_line")
        .map_err(ToolStepError::invalid_args)?
        .unwrap_or(1);
    let line_count = optional_usize_arg(args, "line_count").map_err(ToolStepError::invalid_args)?;

    let file = workspace_files
        .read_text(&path)
        .await
        .map_err(ToolStepError::from_workspace_io)?;
    let total_metrics = TextMetrics::from_text(&file.text);
    let total_lines = if file.text.is_empty() {
        0
    } else {
        file.text.split('\n').count()
    };
    let full_read_requested = start_line == 1 && line_count.is_none();
    let full_read_fits = file.bytes <= MAX_READ_BYTES
        && total_lines <= MAX_READ_LINES
        && total_metrics.chars <= MAX_READ_CHARS;
    let max_chars = if full_read_requested && full_read_fits {
        usize::MAX
    } else {
        MAX_READ_CHARS
    };
    let selection = TextLineSelection::select(
        &file.text,
        start_line,
        line_count,
        MAX_READ_LINES,
        max_chars,
    )
    .map_err(|error| ToolStepError::model("workspace.invalid_line_range", error.to_string()))?;
    let selected_metrics = TextMetrics::from_text(&selection.content);
    let full_read = !selection.truncated();
    session.remember_file_read(&file, full_read, &selection.content);

    let mut content = format!(
        "{} lines {}-{} of {}, chars {} of {}, words {} of {}{}",
        file.path.as_str(),
        selection.start_line,
        selection.end_line,
        selection.total_lines,
        selected_metrics.chars,
        total_metrics.chars,
        selected_metrics.words,
        total_metrics.words,
        if selection.truncated() {
            " (preview)"
        } else {
            ""
        },
    );
    let numbered = selection.numbered_content();
    if !numbered.is_empty() {
        content.push('\n');
        content.push_str(&numbered);
    }
    if let Some(next_start_line) = selection.next_start_line() {
        content.push_str(&format!(
            "\n\nPreview ended before the file. Continue with start_line={next_start_line} and line_count={}.",
            selection.returned_line_count()
        ));
    }
    if selection.line_truncated {
        content.push_str(&format!(
            "\n\nLine {} is longer than this reader can return safely, so only its beginning is shown. Search this file for specific text if you need a later section.",
            selection.start_line
        ));
    }

    let mut result = AgentToolResult::ok(
        call,
        content,
        structured_value(WorkspaceReadFileStructured {
            path: file.path.as_str(),
            sha256: file.sha256.as_str(),
            range: TextLineRangePayload::new(
                selected_metrics,
                total_metrics,
                selection.total_lines,
                selection.start_line,
                selection.end_line,
                selection.line_truncated,
            ),
            full_read,
        }),
    );
    result.resource_refs = vec![file.path.as_str().to_string()];
    Ok((result, AgentToolEffect::None))
}
