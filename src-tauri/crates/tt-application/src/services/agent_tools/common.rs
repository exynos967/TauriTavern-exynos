use serde_json::{Map, Value};

use crate::errors::ApplicationError;
use tt_domain::errors::DomainError;

#[derive(Debug)]
pub(crate) enum ToolStepError {
    Model { code: &'static str, message: String },
    Fatal(ApplicationError),
}

impl ToolStepError {
    pub(crate) fn model(code: &'static str, message: impl Into<String>) -> Self {
        Self::Model {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn invalid_args(message: impl Into<String>) -> Self {
        Self::model("tool.invalid_arguments", message)
    }

    /// Maps recoverable workspace filesystem errors raised by the repository
    /// into model-facing tool errors instead of bubbling up as fatal errors.
    pub(crate) fn from_workspace_io(error: DomainError) -> Self {
        match error {
            error @ DomainError::WorkspaceAccessDenied { .. } => {
                Self::model("workspace.access_denied", error.to_string())
            }
            DomainError::NotFound(message) => Self::model("workspace.file_not_found", message),
            DomainError::WorkspacePathIsDirectory { path } => Self::model(
                WORKSPACE_PATH_IS_DIRECTORY_CODE,
                workspace_path_is_directory_message(&path),
            ),
            DomainError::WorkspaceFileNotText { path } => Self::model(
                "workspace.file_not_text",
                format!("`{path}` is not UTF-8 text."),
            ),
            other => Self::Fatal(other.into()),
        }
    }
}

impl From<ApplicationError> for ToolStepError {
    fn from(error: ApplicationError) -> Self {
        Self::Fatal(error)
    }
}

impl From<DomainError> for ToolStepError {
    fn from(error: DomainError) -> Self {
        Self::Fatal(error.into())
    }
}

pub(super) fn required_trimmed_string_arg<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(super) fn required_raw_string_arg<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub(super) fn optional_usize_arg(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<usize>, String> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let Some(value) = value.as_u64() else {
        return Err(format!("{key} must be a non-negative integer"));
    };
    usize::try_from(value)
        .map(Some)
        .map_err(|_| format!("{key} is too large"))
}

pub(super) fn optional_bool_arg(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, String> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    value
        .as_bool()
        .map(Some)
        .ok_or_else(|| format!("{key} must be a boolean"))
}

pub(super) fn ensure_only_args(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    match args.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(format!("{key} is not supported")),
        None => Ok(()),
    }
}

pub(crate) const WORKSPACE_PATH_IS_DIRECTORY_CODE: &str = "workspace.path_is_directory";

/// Shared model-facing wording for the typed workspace-directory domain
/// error. The repository only reports the fact; this layer knows which Agent
/// tool can help the model recover.
pub(crate) fn workspace_path_is_directory_message(path: &str) -> String {
    format!(
        "workspace path `{path}` is a directory; call workspace_list_files to list its contents and re-target a specific file."
    )
}
