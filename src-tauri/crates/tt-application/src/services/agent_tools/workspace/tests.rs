use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::{MAX_READ_CHARS, MAX_READ_LINES, apply_patch, read_file, write_file};
use crate::services::agent_tools::common::ToolStepError;
use crate::services::agent_tools::{AgentToolEffect, AgentToolSession};
use crate::services::agent_workspace_scope::{ScopedWorkspaceFs, WorkspaceAccessPolicy};
use tt_domain::errors::{DomainError, WorkspaceWriteConflictKind};
use tt_domain::models::agent::{AgentToolResult, WorkspaceFileWriteMode, WorkspacePath};
use tt_domain::models::tool::{ToolArguments, ToolId, ToolInvocation};
use tt_ports::workspace_fs::{
    WorkspaceAppendResult, WorkspaceDirectoryEntry, WorkspaceEntryKind, WorkspaceFs,
    WorkspaceMetadata, WorkspaceWriteGuard, sha256_hex,
};

#[tokio::test]
async fn workspace_read_invalid_path_returns_canonical_tool_error() {
    let repository = TestWorkspaceFs::with_file("output/main.md", "existing");
    let mut session = AgentToolSession::default();
    let call = workspace_call("workspace.read_file", json!({ "path": "../secrets.json" }));

    let (result, effect) = into_recoverable(
        &call,
        read_file(&repository, &call, call_args(&call), &mut session).await,
        "invalid model path must remain recoverable",
    );

    assert!(matches!(effect, AgentToolEffect::None));
    assert!(result.is_error);
    assert_eq!(result.error_code.as_deref(), Some("workspace.invalid_path"));
    assert!(result.resource_refs.is_empty());
}

#[tokio::test]
async fn workspace_read_hidden_path_returns_recoverable_tool_error() {
    let repository = TestWorkspaceFs::with_file("output/main.md", "existing");
    let mut session = AgentToolSession::default();
    let call = workspace_call(
        "workspace.read_file",
        json!({ "path": "input/prompt_snapshot.json" }),
    );

    let (result, effect) = into_recoverable(
        &call,
        read_file(&repository, &call, call_args(&call), &mut session).await,
        "hidden model path must remain recoverable",
    );

    assert!(matches!(effect, AgentToolEffect::None));
    assert!(result.is_error);
    assert_eq!(
        result.error_code.as_deref(),
        Some("workspace.path_not_visible")
    );
}

#[tokio::test]
async fn workspace_read_defaults_to_a_preview_for_oversized_files() {
    let text = (1..=MAX_READ_LINES + 1)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let repository = TestWorkspaceFs::with_file("output/large.md", &text);
    let mut session = AgentToolSession::default();
    let call = workspace_call("workspace.read_file", json!({ "path": "output/large.md" }));

    let (result, _) = read_file(&repository, &call, call_args(&call), &mut session)
        .await
        .expect("large read should return a preview");

    assert!(!result.is_error);
    assert_eq!(result.structured["startLine"], 1);
    assert_eq!(result.structured["endLine"], MAX_READ_LINES);
    assert_eq!(result.structured["nextStartLine"], MAX_READ_LINES + 1);
    assert_eq!(result.structured["truncated"], true);
    assert!(result.content.contains("Continue with start_line="));
}

#[tokio::test]
async fn workspace_read_keeps_a_large_single_line_out_of_the_next_model_request() {
    let text = "x".repeat(MAX_READ_CHARS + 1);
    let repository = TestWorkspaceFs::with_file("output/large.txt", &text);
    let mut session = AgentToolSession::default();
    let call = workspace_call("workspace.read_file", json!({ "path": "output/large.txt" }));

    let (result, _) = read_file(&repository, &call, call_args(&call), &mut session)
        .await
        .expect("large read should return a preview");

    assert!(!result.is_error);
    assert_eq!(result.structured["lineTruncated"], true);
    assert_eq!(result.structured["fullRead"], false);
    assert!(result.content.contains("only its beginning is shown"));
}

#[tokio::test]
async fn workspace_write_root_returns_recoverable_tool_error() {
    let repository = TestWorkspaceFs::with_file("output/main.md", "existing");
    let mut session = AgentToolSession::default();
    let call = workspace_call(
        "workspace.write_file",
        json!({
            "path": "output",
            "content": "replacement",
        }),
    );

    let (result, effect) = into_recoverable(
        &call,
        write_file(&repository, &call, call_args(&call), &mut session).await,
        "non-writable model path must remain recoverable",
    );

    assert!(matches!(effect, AgentToolEffect::None));
    assert!(result.is_error);
    assert_eq!(
        result.error_code.as_deref(),
        Some("workspace.path_not_writable")
    );
}

#[tokio::test]
async fn workspace_write_existing_file_requires_prior_read() {
    let repository = TestWorkspaceFs::with_file("output/main.md", "old text");
    let mut session = AgentToolSession::default();

    let write_call = workspace_call(
        "workspace.write_file",
        json!({
            "path": "output/main.md",
            "content": "new text",
        }),
    );
    let (result, _) = into_recoverable(
        &write_call,
        write_file(
            &repository,
            &write_call,
            call_args(&write_call),
            &mut session,
        )
        .await,
        "write existing file",
    );

    assert!(result.is_error);
    assert_eq!(
        result.error_code.as_deref(),
        Some("workspace.write_requires_read")
    );
    assert_eq!(
        (&repository as &dyn WorkspaceFs)
            .read_text(&WorkspacePath::parse("output/main.md").unwrap())
            .await
            .expect("read file")
            .text,
        "old text"
    );

    let read_call = workspace_call("workspace.read_file", json!({ "path": "output/main.md" }));
    read_file(&repository, &read_call, call_args(&read_call), &mut session)
        .await
        .expect("read file");
    let (result, effect) = write_file(
        &repository,
        &write_call,
        call_args(&write_call),
        &mut session,
    )
    .await
    .expect("write after read");

    assert!(!result.is_error);
    assert!(matches!(
        effect,
        crate::services::agent_tools::AgentToolEffect::WorkspaceFileWritten {
            mode: WorkspaceFileWriteMode::Replace,
            ..
        }
    ));
}

#[tokio::test]
async fn workspace_patch_partial_failure_requires_full_read_before_retry() {
    let repository = TestWorkspaceFs::with_file("output/main.md", "alpha beta\ngamma");
    let mut session = AgentToolSession::default();

    let partial_read = workspace_call(
        "workspace.read_file",
        json!({
            "path": "output/main.md",
            "start_line": 1,
            "line_count": 1
        }),
    );
    let full_read = workspace_call("workspace.read_file", json!({ "path": "output/main.md" }));
    let missing_patch = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "delta",
            "new_string": "omega"
        }),
    );
    let patch = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "alpha",
            "new_string": "omega"
        }),
    );

    read_file(
        &repository,
        &partial_read,
        call_args(&partial_read),
        &mut session,
    )
    .await
    .expect("partial read");

    let (result, _) = into_recoverable(
        &missing_patch,
        apply_patch(
            &repository,
            &missing_patch,
            call_args(&missing_patch),
            &mut session,
        )
        .await,
        "patch miss",
    );
    assert_eq!(
        result.error_code.as_deref(),
        Some("workspace.patch_requires_full_read")
    );

    let (result, _) = into_recoverable(
        &patch,
        apply_patch(&repository, &patch, call_args(&patch), &mut session).await,
        "patch blocked after partial failure",
    );
    assert_eq!(
        result.error_code.as_deref(),
        Some("workspace.patch_requires_full_read")
    );

    read_file(&repository, &full_read, call_args(&full_read), &mut session)
        .await
        .expect("full read");
    let (result, _) = apply_patch(&repository, &patch, call_args(&patch), &mut session)
        .await
        .expect("patch after full read");

    assert!(!result.is_error);
    assert_eq!(
        (&repository as &dyn WorkspaceFs)
            .read_text(&WorkspacePath::parse("output/main.md").unwrap())
            .await
            .expect("read patched file")
            .text,
        "omega beta\ngamma"
    );
}

fn workspace_call(name: &str, arguments: serde_json::Value) -> ToolInvocation {
    ToolInvocation {
        call_id: format!("call_{}", name.replace('.', "_")),
        tool_id: ToolId::builtin(name).unwrap(),
        arguments: ToolArguments::decode(Some(&arguments)),
        provider_metadata: serde_json::Value::Null,
    }
}

fn into_recoverable(
    call: &ToolInvocation,
    outcome: Result<(AgentToolResult, AgentToolEffect), ToolStepError>,
    expect_msg: &str,
) -> (AgentToolResult, AgentToolEffect) {
    match outcome {
        Ok(pair) => pair,
        Err(ToolStepError::Model { code, message }) => (
            AgentToolResult::error(call, code, &message),
            AgentToolEffect::None,
        ),
        Err(ToolStepError::Fatal(error)) => panic!("{expect_msg}: {error}"),
    }
}

fn call_args(call: &ToolInvocation) -> &Map<String, Value> {
    call.arguments.as_map().expect("test arguments are objects")
}

struct TestWorkspaceFs {
    files: Mutex<HashMap<String, String>>,
}

impl TestWorkspaceFs {
    fn with_file(path: &str, text: &str) -> ScopedWorkspaceFs {
        let inner = Self {
            files: Mutex::new(HashMap::from([(path.to_string(), text.to_string())])),
        };
        ScopedWorkspaceFs::new(
            Arc::new(inner),
            WorkspaceAccessPolicy {
                visible_roots: vec!["output".to_string()],
                writable_roots: vec!["output".to_string()],
            },
        )
    }
}

#[async_trait]
impl WorkspaceFs for TestWorkspaceFs {
    async fn write_file(
        &self,
        path: &WorkspacePath,
        bytes: &[u8],
        guard: WorkspaceWriteGuard,
    ) -> Result<(), DomainError> {
        let text = std::str::from_utf8(bytes).unwrap();
        let mut files = self.files.lock().expect("workspace files lock");
        let current = files.get(path.as_str()).cloned();
        match guard {
            WorkspaceWriteGuard::Unchecked => {}
            WorkspaceWriteGuard::MustNotExist => {
                if let Some(current) = current {
                    return Err(DomainError::workspace_write_conflict(
                        path.as_str(),
                        WorkspaceWriteConflictKind::AlreadyExists {
                            actual_sha256: sha256_hex(current.as_bytes()),
                        },
                    ));
                }
            }
            WorkspaceWriteGuard::MustMatchSha256(expected_sha256) => {
                let actual_sha256 = current.as_deref().map(|text| sha256_hex(text.as_bytes()));
                if actual_sha256.as_deref() != Some(expected_sha256.as_str()) {
                    return Err(DomainError::workspace_write_conflict(
                        path.as_str(),
                        WorkspaceWriteConflictKind::Stale {
                            expected_sha256,
                            actual_sha256,
                        },
                    ));
                }
            }
        }
        files.insert(path.as_str().to_string(), text.to_string());
        Ok(())
    }

    async fn append_text(
        &self,
        _path: &WorkspacePath,
        _text: &str,
    ) -> Result<WorkspaceAppendResult, DomainError> {
        unreachable!("append is covered by real repository and runtime tests")
    }

    async fn read_file(
        &self,
        path: &WorkspacePath,
        _maximum_bytes: usize,
    ) -> Result<Vec<u8>, DomainError> {
        self.files
            .lock()
            .unwrap()
            .get(path.as_str())
            .map(|text| text.as_bytes().to_vec())
            .ok_or_else(|| DomainError::NotFound(path.as_str().to_owned()))
    }
    async fn metadata(
        &self,
        path: Option<&WorkspacePath>,
    ) -> Result<WorkspaceMetadata, DomainError> {
        let files = self.files.lock().unwrap();
        let text = path.and_then(|path| files.get(path.as_str()));
        if let Some(path) = path
            && text.is_none()
            && path.as_str().contains('/')
            && !files
                .keys()
                .any(|name| name.starts_with(&format!("{}/", path.as_str())))
        {
            return Err(DomainError::NotFound(path.as_str().to_owned()));
        }
        Ok(WorkspaceMetadata {
            kind: if text.is_some() {
                WorkspaceEntryKind::File
            } else {
                WorkspaceEntryKind::Directory
            },
            bytes: text.map_or(0, |t| t.len() as u64),
            modified: None,
            created: None,
        })
    }
    async fn create_dir(&self, _path: &WorkspacePath, _recursive: bool) -> Result<(), DomainError> {
        unreachable!("these fixtures have existing parent directories")
    }
    async fn read_dir(
        &self,
        _path: Option<&WorkspacePath>,
        _maximum_entries: usize,
    ) -> Result<Vec<WorkspaceDirectoryEntry>, DomainError> {
        unreachable!("these tests read named files")
    }
    async fn append_file(&self, _path: &WorkspacePath, _bytes: &[u8]) -> Result<(), DomainError> {
        unreachable!("these tests edit text")
    }
    async fn remove(&self, path: &WorkspacePath, recursive: bool) -> Result<(), DomainError> {
        assert!(!recursive);
        self.files.lock().unwrap().remove(path.as_str()).unwrap();
        Ok(())
    }
    async fn rename(
        &self,
        _source: &WorkspacePath,
        _target: &WorkspacePath,
    ) -> Result<(), DomainError> {
        unreachable!()
    }
    async fn copy_file(
        &self,
        _source: &WorkspacePath,
        _target: &WorkspacePath,
    ) -> Result<(), DomainError> {
        unreachable!()
    }
}

#[tokio::test]
async fn workspace_write_recreates_a_removed_file_despite_old_read_state() {
    let workspace = TestWorkspaceFs::with_file("output/main.md", "old");
    let path = WorkspacePath::parse("output/main.md").unwrap();
    let mut session = AgentToolSession::default();
    let read = workspace_call("workspace.read_file", json!({"path": path.as_str()}));
    read_file(&workspace, &read, call_args(&read), &mut session)
        .await
        .unwrap();
    workspace.remove(&path, false).await.unwrap();
    let write = workspace_call(
        "workspace.write_file",
        json!({"path": path.as_str(), "content": "new"}),
    );
    let (result, _) = write_file(&workspace, &write, call_args(&write), &mut session)
        .await
        .unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        (&workspace as &dyn WorkspaceFs)
            .read_text(&path)
            .await
            .unwrap()
            .text,
        "new"
    );
}

#[tokio::test]
async fn workspace_patch_chained_second_partial_patch_updates_observed_texts() {
    let repository =
        TestWorkspaceFs::with_file("output/main.md", "alpha one\nbeta two\ngamma three");
    let mut session = AgentToolSession::default();

    // Partial read covering only lines 1..=2 ("alpha one\nbeta two"), leaving line 3 unread.
    let partial_read = workspace_call(
        "workspace.read_file",
        json!({
            "path": "output/main.md",
            "start_line": 1,
            "line_count": 2
        }),
    );
    read_file(
        &repository,
        &partial_read,
        call_args(&partial_read),
        &mut session,
    )
    .await
    .expect("partial read");
    assert!(!session.read_state("output/main.md").unwrap().full_read);

    // First partial patch replaces "alpha one" -> "ALPHA_ONE".
    let patch_1 = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "alpha one",
            "new_string": "ALPHA_ONE"
        }),
    );
    let (res_1, _) = apply_patch(&repository, &patch_1, call_args(&patch_1), &mut session)
        .await
        .expect("first partial patch succeeds");
    assert!(!res_1.is_error);
    assert!(!session.read_state("output/main.md").unwrap().full_read);

    // Second partial patch WITHOUT re-reading targets "ALPHA_ONE" produced by patch #1.
    // Succeeds only because `remember_partial_patch` updated `observed_texts` and `sha256`.
    let patch_2 = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "ALPHA_ONE",
            "new_string": "FINAL_ONE"
        }),
    );
    let (res_2, _) = apply_patch(&repository, &patch_2, call_args(&patch_2), &mut session)
        .await
        .expect("second chained partial patch succeeds without re-read");
    assert!(!res_2.is_error);

    // Third partial patch still sees the other observed line ("beta two").
    let patch_3 = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "beta two",
            "new_string": "BETA_TWO"
        }),
    );
    apply_patch(&repository, &patch_3, call_args(&patch_3), &mut session)
        .await
        .expect("third chained partial patch on sibling observed line succeeds");

    assert_eq!(
        (&repository as &dyn WorkspaceFs)
            .read_text(&WorkspacePath::parse("output/main.md").unwrap())
            .await
            .unwrap()
            .text,
        "FINAL_ONE\nBETA_TWO\ngamma three"
    );

    // Unread line 3 ("gamma three") is still rejected under partial read.
    let unread_line_patch = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "gamma three",
            "new_string": "GAMMA_THREE"
        }),
    );
    let (res_unread, _) = into_recoverable(
        &unread_line_patch,
        apply_patch(
            &repository,
            &unread_line_patch,
            call_args(&unread_line_patch),
            &mut session,
        )
        .await,
        "unread range must require full read",
    );
    assert_eq!(
        res_unread.error_code.as_deref(),
        Some("workspace.patch_requires_full_read")
    );
}

#[tokio::test]
async fn workspace_patch_rejects_multiple_matches_and_forbids_replace_all_after_partial_read() {
    // 1. Full read: multiple matches rejected when replace_all=false, allowed when replace_all=true.
    let repository = TestWorkspaceFs::with_file("output/main.md", "dup line\ndup line\nend");
    let mut session = AgentToolSession::default();
    let full_read = workspace_call("workspace.read_file", json!({ "path": "output/main.md" }));
    read_file(&repository, &full_read, call_args(&full_read), &mut session)
        .await
        .unwrap();

    let non_unique = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "dup",
            "new_string": "unique"
        }),
    );
    let (res, _) = into_recoverable(
        &non_unique,
        apply_patch(
            &repository,
            &non_unique,
            call_args(&non_unique),
            &mut session,
        )
        .await,
        "non-unique match",
    );
    assert_eq!(
        res.error_code.as_deref(),
        Some("workspace.patch_old_string_not_unique")
    );

    let replace_all_call = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "dup",
            "new_string": "unique",
            "replace_all": true
        }),
    );
    let (res, _) = apply_patch(
        &repository,
        &replace_all_call,
        call_args(&replace_all_call),
        &mut session,
    )
    .await
    .expect("replace_all succeeds after full read");
    assert_eq!(res.structured["replacements"], 2);
    assert_eq!(
        (&repository as &dyn WorkspaceFs)
            .read_text(&WorkspacePath::parse("output/main.md").unwrap())
            .await
            .unwrap()
            .text,
        "unique line\nunique line\nend"
    );

    // 2. Partial read: replace_all is forbidden AND latches full-read requirement.
    let partial_repo = TestWorkspaceFs::with_file("output/main.md", "alpha\nbeta\ngamma");
    let mut partial_session = AgentToolSession::default();
    let partial_read = workspace_call(
        "workspace.read_file",
        json!({
            "path": "output/main.md",
            "start_line": 1,
            "line_count": 1
        }),
    );
    read_file(
        &partial_repo,
        &partial_read,
        call_args(&partial_read),
        &mut partial_session,
    )
    .await
    .unwrap();

    let partial_replace_all = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "alpha",
            "new_string": "ALPHA",
            "replace_all": true
        }),
    );
    let (res, _) = into_recoverable(
        &partial_replace_all,
        apply_patch(
            &partial_repo,
            &partial_replace_all,
            call_args(&partial_replace_all),
            &mut partial_session,
        )
        .await,
        "replace_all after partial read",
    );
    assert_eq!(
        res.error_code.as_deref(),
        Some("workspace.patch_requires_full_read")
    );
    assert!(
        partial_session
            .read_state("output/main.md")
            .unwrap()
            .patch_requires_full_read()
    );

    // Even a normal single-replacement patch on observed text is now blocked until a full read.
    let single_patch = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "alpha",
            "new_string": "ALPHA"
        }),
    );
    let (res, _) = into_recoverable(
        &single_patch,
        apply_patch(
            &partial_repo,
            &single_patch,
            call_args(&single_patch),
            &mut partial_session,
        )
        .await,
        "latched full-read requirement blocks subsequent partial patch",
    );
    assert_eq!(
        res.error_code.as_deref(),
        Some("workspace.patch_requires_full_read")
    );
}

enum BeforeWriteMutation {
    Modify(String),
    Delete,
}

struct RacingWorkspaceFs {
    files: Mutex<HashMap<String, String>>,
    before_write: Mutex<Option<BeforeWriteMutation>>,
}

impl RacingWorkspaceFs {
    fn scoped(path: &str, text: &str, before_write: BeforeWriteMutation) -> ScopedWorkspaceFs {
        let inner = Self {
            files: Mutex::new(HashMap::from([(path.to_string(), text.to_string())])),
            before_write: Mutex::new(Some(before_write)),
        };
        ScopedWorkspaceFs::new(
            Arc::new(inner),
            WorkspaceAccessPolicy {
                visible_roots: vec!["output".to_string()],
                writable_roots: vec!["output".to_string()],
            },
        )
    }
}

#[async_trait]
impl WorkspaceFs for RacingWorkspaceFs {
    async fn write_file(
        &self,
        path: &WorkspacePath,
        bytes: &[u8],
        guard: WorkspaceWriteGuard,
    ) -> Result<(), DomainError> {
        let text = std::str::from_utf8(bytes).unwrap();
        let mut files = self.files.lock().unwrap();
        if let Some(action) = self.before_write.lock().unwrap().take() {
            match action {
                BeforeWriteMutation::Modify(external) => {
                    files.insert(path.as_str().to_string(), external);
                }
                BeforeWriteMutation::Delete => {
                    files.remove(path.as_str());
                }
            }
        }
        let current = files.get(path.as_str()).cloned();
        if let WorkspaceWriteGuard::MustMatchSha256(expected_sha256) = guard {
            let actual_sha256 = current.as_deref().map(|t| sha256_hex(t.as_bytes()));
            if actual_sha256.as_deref() != Some(expected_sha256.as_str()) {
                return Err(DomainError::workspace_write_conflict(
                    path.as_str(),
                    WorkspaceWriteConflictKind::Stale {
                        expected_sha256,
                        actual_sha256,
                    },
                ));
            }
        }
        files.insert(path.as_str().to_string(), text.to_string());
        Ok(())
    }

    async fn append_text(
        &self,
        _path: &WorkspacePath,
        _text: &str,
    ) -> Result<WorkspaceAppendResult, DomainError> {
        unreachable!()
    }

    async fn read_file(
        &self,
        path: &WorkspacePath,
        _maximum_bytes: usize,
    ) -> Result<Vec<u8>, DomainError> {
        self.files
            .lock()
            .unwrap()
            .get(path.as_str())
            .map(|text| text.as_bytes().to_vec())
            .ok_or_else(|| DomainError::NotFound(path.as_str().to_owned()))
    }

    async fn metadata(
        &self,
        path: Option<&WorkspacePath>,
    ) -> Result<WorkspaceMetadata, DomainError> {
        let files = self.files.lock().unwrap();
        let text = path.and_then(|p| files.get(p.as_str()));
        Ok(WorkspaceMetadata {
            kind: if text.is_some() {
                WorkspaceEntryKind::File
            } else {
                WorkspaceEntryKind::Directory
            },
            bytes: text.map_or(0, |t| t.len() as u64),
            modified: None,
            created: None,
        })
    }

    async fn create_dir(&self, _path: &WorkspacePath, _recursive: bool) -> Result<(), DomainError> {
        unreachable!()
    }

    async fn read_dir(
        &self,
        _path: Option<&WorkspacePath>,
        _maximum_entries: usize,
    ) -> Result<Vec<WorkspaceDirectoryEntry>, DomainError> {
        unreachable!()
    }

    async fn append_file(&self, _path: &WorkspacePath, _bytes: &[u8]) -> Result<(), DomainError> {
        unreachable!()
    }

    async fn remove(&self, _path: &WorkspacePath, _recursive: bool) -> Result<(), DomainError> {
        unreachable!()
    }

    async fn rename(
        &self,
        _source: &WorkspacePath,
        _target: &WorkspacePath,
    ) -> Result<(), DomainError> {
        unreachable!()
    }

    async fn copy_file(
        &self,
        _source: &WorkspacePath,
        _target: &WorkspacePath,
    ) -> Result<(), DomainError> {
        unreachable!()
    }
}

#[tokio::test]
async fn workspace_patch_stale_external_modification_and_deletion_return_patch_stale_file() {
    let full_read = workspace_call("workspace.read_file", json!({ "path": "output/main.md" }));
    let patch = workspace_call(
        "workspace.apply_patch",
        json!({
            "path": "output/main.md",
            "old_string": "before",
            "new_string": "after"
        }),
    );

    // 1. External modification between read_text and write_text -> WorkspaceWriteConflict::Stale { Some }.
    let mod_repo = RacingWorkspaceFs::scoped(
        "output/main.md",
        "before",
        BeforeWriteMutation::Modify("external edit".to_string()),
    );
    let mut mod_session = AgentToolSession::default();
    read_file(
        &mod_repo,
        &full_read,
        call_args(&full_read),
        &mut mod_session,
    )
    .await
    .unwrap();
    let (res, _) = into_recoverable(
        &patch,
        apply_patch(&mod_repo, &patch, call_args(&patch), &mut mod_session).await,
        "stale modify conflict",
    );
    assert_eq!(
        res.error_code.as_deref(),
        Some("workspace.patch_stale_file")
    );
    assert!(
        res.content
            .contains("changed before the patch could be written"),
        "unexpected message: {}",
        res.content
    );
    assert_eq!(
        (&mod_repo as &dyn WorkspaceFs)
            .read_text(&WorkspacePath::parse("output/main.md").unwrap())
            .await
            .unwrap()
            .text,
        "external edit"
    );

    // 2. External deletion between read_text and write_text -> WorkspaceWriteConflict::Stale { None }.
    let del_repo =
        RacingWorkspaceFs::scoped("output/main.md", "before", BeforeWriteMutation::Delete);
    let mut del_session = AgentToolSession::default();
    read_file(
        &del_repo,
        &full_read,
        call_args(&full_read),
        &mut del_session,
    )
    .await
    .unwrap();
    let (res, _) = into_recoverable(
        &patch,
        apply_patch(&del_repo, &patch, call_args(&patch), &mut del_session).await,
        "stale delete conflict",
    );
    assert_eq!(
        res.error_code.as_deref(),
        Some("workspace.patch_stale_file")
    );
    assert!(
        res.content.contains("no longer present"),
        "unexpected message: {}",
        res.content
    );

    // 3. External modification between workspace_read_file and apply_patch read -> sha mismatch.
    let pre_repo = TestWorkspaceFs::with_file("output/main.md", "before");
    let mut pre_session = AgentToolSession::default();
    read_file(
        &pre_repo,
        &full_read,
        call_args(&full_read),
        &mut pre_session,
    )
    .await
    .unwrap();
    (&pre_repo as &dyn WorkspaceFs)
        .write_file(
            &WorkspacePath::parse("output/main.md").unwrap(),
            b"changed externally",
            WorkspaceWriteGuard::Unchecked,
        )
        .await
        .unwrap();
    let (res, _) = into_recoverable(
        &patch,
        apply_patch(&pre_repo, &patch, call_args(&patch), &mut pre_session).await,
        "pre-write sha mismatch",
    );
    assert_eq!(
        res.error_code.as_deref(),
        Some("workspace.patch_stale_file")
    );
}

#[tokio::test]
async fn workspace_patch_returns_canonical_error_codes_for_invalid_inputs_and_guards() {
    let repository = TestWorkspaceFs::with_file("output/main.md", "alpha");
    let mut session = AgentToolSession::default();

    for (args, expected_code) in [
        (
            json!({ "path": "output/main.md", "old_string": "", "new_string": "beta" }),
            "workspace.patch_empty_old_string",
        ),
        (
            json!({ "path": "output/main.md", "old_string": "alpha", "new_string": "alpha" }),
            "workspace.patch_no_change",
        ),
        (
            json!({ "path": "output/main.md", "old_string": "alpha", "new_string": "beta" }),
            "workspace.patch_requires_read",
        ),
        (
            json!({ "path": "../escape.md", "old_string": "alpha", "new_string": "beta" }),
            "workspace.invalid_path",
        ),
        (
            json!({ "path": "input/readonly.md", "old_string": "alpha", "new_string": "beta" }),
            "workspace.path_not_writable",
        ),
    ] {
        let call = workspace_call("workspace.apply_patch", args);
        let (res, effect) = into_recoverable(
            &call,
            apply_patch(&repository, &call, call_args(&call), &mut session).await,
            expected_code,
        );
        assert!(matches!(effect, AgentToolEffect::None));
        assert!(res.is_error);
        assert_eq!(res.error_code.as_deref(), Some(expected_code));
    }
}
