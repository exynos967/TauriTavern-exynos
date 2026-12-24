use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use bashkit::{Bash, ExecutionLimits, FileSystem, PythonLimits};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tt_domain::errors::DomainError;
use tt_ports::workspace_shell::{
    WorkspaceShell, WorkspaceShellExit, WorkspaceShellRequest, WorkspaceShellResult,
};

use crate::filesystem::WorkspaceFileSystem;
use crate::javascript::Javascript;

const EXECUTION_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const MAX_COMMAND_BYTES: usize = 128 * 1024;
pub(crate) const MAX_OUTPUT_BYTES: usize = 128 * 1024;

pub struct WorkspaceShellEngine;

#[async_trait]
impl WorkspaceShell for WorkspaceShellEngine {
    async fn execute(
        &self,
        request: WorkspaceShellRequest,
    ) -> Result<WorkspaceShellResult, DomainError> {
        let WorkspaceShellRequest {
            command,
            workdir,
            files,
            context,
            mut cancel,
        } = request;
        if *cancel.borrow() {
            return Ok(stopped(WorkspaceShellExit::Cancelled));
        }
        let files = Arc::new(WorkspaceFileSystem::new(files));
        let javascript = Arc::new(Javascript::new(context));
        let workdir = bashkit::normalize_path(Path::new(&workdir));
        let mut bash = Bash::builder()
            .fs(files.clone())
            .builtin("js", javascript.builtin("js"))
            .builtin("node", javascript.builtin("node"))
            .builtin("deno", javascript.builtin("deno"))
            .cwd(workdir.clone())
            .env("HOME", "/")
            .env("BASHKIT_ALLOW_INPROCESS_PYTHON", "1")
            .python_with_limits(PythonLimits::default().max_duration(EXECUTION_TIMEOUT))
            .limits(
                ExecutionLimits::new()
                    .timeout(EXECUTION_TIMEOUT)
                    .max_input_bytes(MAX_COMMAND_BYTES)
                    .max_stdout_bytes(MAX_OUTPUT_BYTES)
                    .max_stderr_bytes(MAX_OUTPUT_BYTES),
            )
            .build();
        let cancellation = bash.cancellation_token();
        let mut worker_cancel = cancel.clone();
        let runtime = Handle::current();
        let mut worker = tokio::task::spawn_blocking(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = cancelled(&mut worker_cancel) => Err(bashkit::Error::Cancelled),
                        result = async {
                            if !files.stat(&workdir).await?.file_type.is_dir() {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::NotADirectory,
                                    "workdir is not a directory",
                                ).into());
                            }
                            bash.exec(&command).await
                        } => result,
                    }
                })
            }));
            // This runs even when polling the interpreter panics or its internal
            // timeout drops an awaited write.
            let js_finished = runtime.block_on(javascript.finish());
            let files_finished = runtime.block_on(files.finish());
            js_finished?;
            files_finished?;
            let result = result.map_err(|_| {
                DomainError::InternalError("Workspace shell worker panicked".into())
            })?;
            map_result(result)
        });

        let result = tokio::select! {
            result = &mut worker => result,
            _ = cancelled(&mut cancel) => {
                // This observer runs outside the blocking worker so CPU-bound
                // interpreter polls can see cancellation at their checkpoints.
                cancellation.store(true, Ordering::Relaxed);
                worker.await
            }
        };
        result.map_err(|error| {
            DomainError::InternalError(format!("Workspace shell worker failed: {error}"))
        })?
    }
}

async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn stopped(exit: WorkspaceShellExit) -> WorkspaceShellResult {
    WorkspaceShellResult {
        stdout: String::new(),
        stderr: String::new(),
        exit,
        output_truncated: false,
    }
}

fn map_result(
    result: bashkit::Result<bashkit::ExecResult>,
) -> Result<WorkspaceShellResult, DomainError> {
    use bashkit::{Error, ExecutionBudgetExceeded, LimitExceeded};

    if let Err(Error::Io(error)) = &result
        && let Some(DomainError::InternalError(message)) = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<DomainError>())
    {
        return Err(DomainError::InternalError(message.clone()));
    }
    Ok(match result {
        Ok(result) => WorkspaceShellResult {
            stdout: result.stdout.text_lossy().into_owned(),
            stderr: result.stderr.text_lossy().into_owned(),
            exit: WorkspaceShellExit::Exited(result.exit_code),
            output_truncated: result.stdout_truncated || result.stderr_truncated,
        },
        Err(
            Error::Cancelled
            | Error::ResourceLimit(LimitExceeded::ExecutionBudget(
                ExecutionBudgetExceeded::Cancelled,
            )),
        ) => stopped(WorkspaceShellExit::Cancelled),
        Err(Error::ResourceLimit(
            LimitExceeded::Timeout(_)
            | LimitExceeded::ParserTimeout(_)
            | LimitExceeded::ExecutionBudget(ExecutionBudgetExceeded::Deadline { .. }),
        )) => stopped(WorkspaceShellExit::TimedOut),
        Err(error) => WorkspaceShellResult {
            stderr: error.to_string(),
            ..stopped(WorkspaceShellExit::Failed)
        },
    })
}

#[cfg(test)]
mod tests {
    use tt_ports::workspace_fs::{
        WorkspaceAppendResult, WorkspaceDirectoryEntry, WorkspaceEntryKind, WorkspaceFs,
        WorkspaceMetadata, WorkspaceWriteGuard,
    };

    use super::*;

    struct UntouchedWorkspace;

    #[async_trait]
    impl WorkspaceFs for UntouchedWorkspace {
        async fn metadata(
            &self,
            _: Option<&tt_domain::models::agent::WorkspacePath>,
        ) -> Result<WorkspaceMetadata, DomainError> {
            panic!("pre-cancelled shell must not inspect workspace metadata")
        }
        async fn read_file(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: usize,
        ) -> Result<Vec<u8>, DomainError> {
            panic!("pre-cancelled shell must not read files")
        }
        async fn write_file(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &[u8],
            _: WorkspaceWriteGuard,
        ) -> Result<(), DomainError> {
            panic!("pre-cancelled shell must not write files")
        }
        async fn append_file(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &[u8],
        ) -> Result<(), DomainError> {
            panic!("pre-cancelled shell must not append files")
        }
        async fn append_text(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &str,
        ) -> Result<WorkspaceAppendResult, DomainError> {
            panic!("pre-cancelled shell must not append text")
        }
        async fn read_dir(
            &self,
            _: Option<&tt_domain::models::agent::WorkspacePath>,
            _: usize,
        ) -> Result<Vec<WorkspaceDirectoryEntry>, DomainError> {
            panic!("pre-cancelled shell must not list directories")
        }
        async fn create_dir(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: bool,
        ) -> Result<(), DomainError> {
            panic!("pre-cancelled shell must not create directories")
        }
        async fn remove(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: bool,
        ) -> Result<(), DomainError> {
            panic!("pre-cancelled shell must not remove files")
        }
        async fn rename(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &tt_domain::models::agent::WorkspacePath,
        ) -> Result<(), DomainError> {
            panic!("pre-cancelled shell must not rename files")
        }
        async fn copy_file(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &tt_domain::models::agent::WorkspacePath,
        ) -> Result<(), DomainError> {
            panic!("pre-cancelled shell must not copy files")
        }
    }

    struct SingleFileWorkspace;

    #[async_trait]
    impl WorkspaceFs for SingleFileWorkspace {
        async fn metadata(
            &self,
            path: Option<&tt_domain::models::agent::WorkspacePath>,
        ) -> Result<WorkspaceMetadata, DomainError> {
            match path.map(|p| p.as_str()) {
                None => Ok(WorkspaceMetadata {
                    kind: WorkspaceEntryKind::Directory,
                    bytes: 0,
                    modified: None,
                    created: None,
                }),
                Some("notes.txt") => Ok(WorkspaceMetadata {
                    kind: WorkspaceEntryKind::File,
                    bytes: 5,
                    modified: None,
                    created: None,
                }),
                Some(missing) => Err(DomainError::NotFound(missing.to_owned())),
            }
        }
        async fn read_file(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: usize,
        ) -> Result<Vec<u8>, DomainError> {
            Ok(b"hello".to_vec())
        }
        async fn write_file(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &[u8],
            _: WorkspaceWriteGuard,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn append_file(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &[u8],
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn append_text(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &str,
        ) -> Result<WorkspaceAppendResult, DomainError> {
            unreachable!()
        }
        async fn read_dir(
            &self,
            _: Option<&tt_domain::models::agent::WorkspacePath>,
            _: usize,
        ) -> Result<Vec<WorkspaceDirectoryEntry>, DomainError> {
            Ok(Vec::new())
        }
        async fn create_dir(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: bool,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn remove(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: bool,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn rename(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &tt_domain::models::agent::WorkspacePath,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn copy_file(
            &self,
            _: &tt_domain::models::agent::WorkspacePath,
            _: &tt_domain::models::agent::WorkspacePath,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    #[test]
    fn map_result_maps_timeouts_cancellations_internal_errors_and_failures() {
        use bashkit::{Error, ExecutionBudgetExceeded, LimitExceeded};

        for timeout_err in [
            Error::ResourceLimit(LimitExceeded::Timeout(Duration::from_secs(30))),
            Error::ResourceLimit(LimitExceeded::ParserTimeout(Duration::from_secs(5))),
            Error::ResourceLimit(LimitExceeded::ExecutionBudget(
                ExecutionBudgetExceeded::Deadline {
                    limit: Duration::from_secs(30),
                },
            )),
        ] {
            let mapped = map_result(Err(timeout_err)).unwrap();
            assert_eq!(mapped.exit, WorkspaceShellExit::TimedOut);
            assert!(mapped.stdout.is_empty());
            assert!(mapped.stderr.is_empty());
            assert!(!mapped.output_truncated);
        }

        for cancel_err in [
            Error::Cancelled,
            Error::ResourceLimit(LimitExceeded::ExecutionBudget(
                ExecutionBudgetExceeded::Cancelled,
            )),
        ] {
            let mapped = map_result(Err(cancel_err)).unwrap();
            assert_eq!(mapped.exit, WorkspaceShellExit::Cancelled);
        }

        let internal = map_result(Err(Error::Io(std::io::Error::other(
            DomainError::InternalError("storage failure".into()),
        ))))
        .unwrap_err();
        assert!(matches!(
            internal,
            DomainError::InternalError(ref msg) if msg == "storage failure"
        ));

        let too_large = map_result(Err(Error::ResourceLimit(LimitExceeded::InputTooLarge(
            MAX_COMMAND_BYTES + 1,
            MAX_COMMAND_BYTES,
        ))))
        .unwrap();
        assert_eq!(too_large.exit, WorkspaceShellExit::Failed);
        assert!(!too_large.stderr.is_empty());

        let mut ok_exec = bashkit::ExecResult::err("warn", 7);
        ok_exec.stdout = "out".into();
        ok_exec.stdout_truncated = true;
        let mapped_ok = map_result(Ok(ok_exec)).unwrap();
        assert_eq!(mapped_ok.exit, WorkspaceShellExit::Exited(7));
        assert_eq!(mapped_ok.stdout, "out");
        assert_eq!(mapped_ok.stderr, "warn");
        assert!(mapped_ok.output_truncated);
    }

    #[tokio::test]
    async fn pre_cancelled_token_returns_cancelled_without_touching_workspace() {
        let (_tx, rx) = watch::channel(true);
        let result = WorkspaceShellEngine
            .execute(WorkspaceShellRequest {
                command: "echo should-not-run".to_owned(),
                workdir: "/".to_owned(),
                files: Arc::new(UntouchedWorkspace),
                context: Arc::default(),
                cancel: rx,
            })
            .await
            .unwrap();
        assert_eq!(result.exit, WorkspaceShellExit::Cancelled);
        assert!(result.stdout.is_empty());
        assert!(result.stderr.is_empty());
    }

    #[tokio::test]
    async fn non_directory_and_missing_workdir_fail_before_executing_command() {
        let (_tx, rx) = watch::channel(false);

        let file_workdir = WorkspaceShellEngine
            .execute(WorkspaceShellRequest {
                command: "echo should-not-run".to_owned(),
                workdir: "/notes.txt".to_owned(),
                files: Arc::new(SingleFileWorkspace),
                context: Arc::default(),
                cancel: rx.clone(),
            })
            .await
            .unwrap();
        assert_eq!(file_workdir.exit, WorkspaceShellExit::Failed);
        assert!(file_workdir.stdout.is_empty());
        assert!(
            file_workdir.stderr.contains("workdir is not a directory"),
            "stderr: {}",
            file_workdir.stderr
        );

        let missing_workdir = WorkspaceShellEngine
            .execute(WorkspaceShellRequest {
                command: "echo should-not-run".to_owned(),
                workdir: "/does-not-exist".to_owned(),
                files: Arc::new(SingleFileWorkspace),
                context: Arc::default(),
                cancel: rx,
            })
            .await
            .unwrap();
        assert_eq!(missing_workdir.exit, WorkspaceShellExit::Failed);
        assert!(missing_workdir.stdout.is_empty());
        assert!(!missing_workdir.stderr.is_empty());
    }

    #[tokio::test]
    async fn rejects_commands_exceeding_128_kib_and_accepts_exact_limit() {
        let (_tx, rx) = watch::channel(false);

        let exact_command = format!("#{}", "a".repeat(MAX_COMMAND_BYTES - 1));
        assert_eq!(exact_command.len(), MAX_COMMAND_BYTES);
        let ok = WorkspaceShellEngine
            .execute(WorkspaceShellRequest {
                command: exact_command,
                workdir: "/".to_owned(),
                files: Arc::new(SingleFileWorkspace),
                context: Arc::default(),
                cancel: rx.clone(),
            })
            .await
            .unwrap();
        assert_eq!(ok.exit, WorkspaceShellExit::Exited(0), "{ok:?}");

        let oversized_command = format!("#{}", "a".repeat(MAX_COMMAND_BYTES));
        assert_eq!(oversized_command.len(), MAX_COMMAND_BYTES + 1);
        let rejected = WorkspaceShellEngine
            .execute(WorkspaceShellRequest {
                command: oversized_command,
                workdir: "/".to_owned(),
                files: Arc::new(SingleFileWorkspace),
                context: Arc::default(),
                cancel: rx,
            })
            .await
            .unwrap();
        assert_eq!(rejected.exit, WorkspaceShellExit::Failed);
        assert!(rejected.stdout.is_empty());
        assert!(
            rejected.stderr.contains(&MAX_COMMAND_BYTES.to_string())
                || rejected.stderr.to_ascii_lowercase().contains("input"),
            "stderr: {}",
            rejected.stderr
        );
    }
}
