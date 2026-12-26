use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::dto::data_archive_dto::{
    DATA_ARCHIVE_ARTIFACT_AVAILABLE, DATA_ARCHIVE_ARTIFACT_DISPOSED, DATA_ARCHIVE_KIND_EXPORT,
    DATA_ARCHIVE_KIND_IMPORT, DATA_ARCHIVE_STATE_CANCELLED, DATA_ARCHIVE_STATE_COMPLETED,
    DATA_ARCHIVE_STATE_FAILED, DATA_ARCHIVE_STATE_RUNNING,
};
use crate::services::data_change_reconciler::DataChangeReconciler;
use tt_domain::errors::DomainError;
use tt_domain::models::data_archive::{DataArchiveImportFailure, DataArchiveLocalMutationSummary};

use super::*;

use crate::test_support::TestReconciler;

#[derive(Default)]
struct RecordingExecutor {
    import_result: Mutex<Option<Result<ArchiveImportExecutionReport, DataArchiveImportFailure>>>,
    export_error: Mutex<Option<DomainError>>,
}

impl RecordingExecutor {
    fn import_ok(source_users: Vec<String>, target_user: &str) -> Self {
        Self {
            import_result: Mutex::new(Some(Ok(ArchiveImportExecutionReport {
                source_users,
                target_user: target_user.to_string(),
                local_applied: import_local_applied(),
            }))),
            ..Self::default()
        }
    }

    fn import_ok_without_local_mutation(source_users: Vec<String>, target_user: &str) -> Self {
        Self {
            import_result: Mutex::new(Some(Ok(ArchiveImportExecutionReport {
                source_users,
                target_user: target_user.to_string(),
                local_applied: DataArchiveLocalMutationSummary::default(),
            }))),
            ..Self::default()
        }
    }

    fn import_error(error: DomainError, local_applied: DataArchiveLocalMutationSummary) -> Self {
        Self {
            import_result: Mutex::new(Some(Err(DataArchiveImportFailure::new(
                error,
                local_applied,
            )))),
            ..Self::default()
        }
    }

    fn export_error(error: DomainError) -> Self {
        Self {
            export_error: Mutex::new(Some(error)),
            ..Self::default()
        }
    }
}

impl DataArchiveExecutor for RecordingExecutor {
    fn import_full_data(
        &self,
        _request: ImportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
        self.import_result
            .lock()
            .expect("lock import result")
            .take()
            .unwrap_or_else(|| {
                Err(DataArchiveImportFailure::new(
                    DomainError::InternalError("missing import result".to_string()),
                    DataArchiveLocalMutationSummary::default(),
                ))
            })
    }

    fn export_full_data(
        &self,
        _request: ExportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError> {
        Err(self
            .export_error
            .lock()
            .expect("lock export error")
            .take()
            .expect("unexpected export execution"))
    }

    fn export_user_backup(
        &self,
        _request: UserBackupArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError> {
        unreachable!()
    }
}

#[derive(Default)]
struct RecordingFiles {
    import_request: Mutex<Option<ImportArchiveExecutionRequest>>,
    export_request: Mutex<Option<ExportArchiveExecutionRequest>>,
    data_roots: Mutex<Vec<PathBuf>>,
    cleaned_directories: Mutex<Vec<PathBuf>>,
    cleaned_exports: Mutex<Vec<PathBuf>>,
    cleanup_finished: tokio::sync::Notify,
}

impl RecordingFiles {
    fn with_import(request: ImportArchiveExecutionRequest) -> Self {
        Self {
            import_request: Mutex::new(Some(request)),
            ..Self::default()
        }
    }

    fn with_export(request: ExportArchiveExecutionRequest) -> Self {
        Self {
            export_request: Mutex::new(Some(request)),
            ..Self::default()
        }
    }
}

#[async_trait]
impl DataArchiveFileGateway for RecordingFiles {
    fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
        unreachable!()
    }

    fn prepare_import_archive(
        &self,
        _archive_path: &Path,
        _archive_is_temporary: bool,
        _job_id: &str,
    ) -> Result<ImportArchiveExecutionRequest, DomainError> {
        self.import_request
            .lock()
            .expect("lock import request")
            .take()
            .ok_or_else(|| DomainError::InternalError("missing import request".to_string()))
    }

    fn prepare_export_archive(
        &self,
        _job_id: &str,
        _protected_paths: &[PathBuf],
    ) -> Result<ExportArchiveExecutionRequest, DomainError> {
        self.export_request
            .lock()
            .expect("lock export request")
            .take()
            .ok_or_else(|| DomainError::InternalError("missing export request".to_string()))
    }

    fn prepare_user_backup_archive(
        &self,
        _handle: &str,
        _include_secrets: bool,
        _protected_paths: &[PathBuf],
    ) -> Result<UserBackupArchiveTarget, DomainError> {
        unreachable!()
    }

    fn cleanup_directory(&self, path: &Path) {
        self.cleaned_directories
            .lock()
            .expect("lock cleaned directories")
            .push(path.to_path_buf());
        self.cleanup_finished.notify_one();
    }

    fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
        self.cleaned_exports
            .lock()
            .expect("lock cleaned exports")
            .push(archive_path.to_path_buf());
        self.cleanup_finished.notify_one();
        Ok(())
    }

    async fn initialize_data_root(&self, data_root: &Path) -> Result<(), DomainError> {
        self.data_roots
            .lock()
            .expect("lock initialized data roots")
            .push(data_root.to_path_buf());
        Ok(())
    }
}

#[derive(Default)]
struct RecordingReconciler {
    reasons: Mutex<Vec<String>>,
}

#[async_trait]
impl DataChangeReconciler for RecordingReconciler {
    async fn reconcile(&self, reason: &str) -> Result<(), DomainError> {
        self.reasons
            .lock()
            .expect("lock reconcile reasons")
            .push(reason.to_string());
        Ok(())
    }
}

fn import_local_applied() -> DataArchiveLocalMutationSummary {
    DataArchiveLocalMutationSummary {
        files_written: 1,
        bytes_written: 7,
        target_changed: true,
    }
}

async fn wait_for_job_cleanup(
    service: &DataArchiveService,
    files: &RecordingFiles,
    job_id: &str,
    expected_state: &str,
) -> DataArchiveJobStatus {
    tokio::time::timeout(Duration::from_secs(5), files.cleanup_finished.notified())
        .await
        .expect("job did not finish cleanup");
    let status = service.get_status(job_id).expect("job status");
    assert_eq!(status.state, expected_state);
    status
}

async fn wait_for_job_state(
    service: &DataArchiveService,
    job_id: &str,
    expected_state: &str,
) -> DataArchiveJobStatus {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = service.get_status(job_id).expect("job status");
            if matches!(
                status.state.as_str(),
                DATA_ARCHIVE_STATE_COMPLETED
                    | DATA_ARCHIVE_STATE_FAILED
                    | DATA_ARCHIVE_STATE_CANCELLED
            ) {
                assert_eq!(
                    status.state, expected_state,
                    "unexpected status: {status:?}"
                );
                return status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let status = service.get_status(job_id);
        panic!(
            "job {job_id} did not reach terminal state {expected_state}, last status: {status:?}"
        )
    })
}

#[tokio::test]
async fn start_import_runs_executor_initializer_reconciler_and_cleanup() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let data_root = PathBuf::from("/tmp/tauritavern-data-root");
    let workspace_root = PathBuf::from("/tmp/tauritavern-import-workspace");
    let files = Arc::new(RecordingFiles::with_import(ImportArchiveExecutionRequest {
        data_root: data_root.clone(),
        archive_path: PathBuf::from("/tmp/import.archive"),
        workspace_root: workspace_root.clone(),
    }));
    let reconciler = Arc::new(RecordingReconciler::default());
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs,
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::import_ok(
            vec!["alice".to_string()],
            "alice",
        )),
        files.clone(),
        reconciler.clone(),
    );

    let job_id = service
        .start_import(Path::new("/tmp/source.archive"), true)
        .expect("start import");

    let status =
        wait_for_job_cleanup(&service, &files, &job_id, DATA_ARCHIVE_STATE_COMPLETED).await;
    let result = status.result.expect("completed import result");
    assert_eq!(result.source_users, vec!["alice"]);
    assert_eq!(result.target_user.as_deref(), Some("alice"));

    assert_eq!(
        *files
            .cleaned_directories
            .lock()
            .expect("cleaned directories"),
        vec![workspace_root]
    );
    assert_eq!(
        *files
            .data_roots
            .lock()
            .expect("lock initialized data roots"),
        vec![data_root]
    );
    assert_eq!(
        *reconciler.reasons.lock().expect("lock reconcile reasons"),
        vec!["import".to_string()]
    );
}

#[tokio::test]
async fn start_import_with_no_local_mutation_skips_initializer_and_reconciler() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let data_root = PathBuf::from("/tmp/tauritavern-noop-data-root");
    let workspace_root = PathBuf::from("/tmp/tauritavern-noop-import-workspace");
    let files = Arc::new(RecordingFiles::with_import(ImportArchiveExecutionRequest {
        data_root,
        archive_path: PathBuf::from("/tmp/import.archive"),
        workspace_root,
    }));
    let reconciler = Arc::new(RecordingReconciler::default());
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs,
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::import_ok_without_local_mutation(
            vec!["alice".to_string()],
            "alice",
        )),
        files.clone(),
        reconciler.clone(),
    );

    let job_id = service
        .start_import(Path::new("/tmp/source.archive"), true)
        .expect("start import");

    let status =
        wait_for_job_cleanup(&service, &files, &job_id, DATA_ARCHIVE_STATE_COMPLETED).await;
    assert_eq!(status.local_applied, None);
    assert!(
        files
            .data_roots
            .lock()
            .expect("lock initialized data roots")
            .is_empty()
    );
    assert!(
        reconciler
            .reasons
            .lock()
            .expect("lock reconcile reasons")
            .is_empty()
    );
}

#[tokio::test]
async fn partial_import_failure_initializes_reconciles_and_reports_local_mutation() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let data_root = PathBuf::from("/tmp/tauritavern-partial-data-root");
    let workspace_root = PathBuf::from("/tmp/tauritavern-partial-import-workspace");
    let files = Arc::new(RecordingFiles::with_import(ImportArchiveExecutionRequest {
        data_root: data_root.clone(),
        archive_path: PathBuf::from("/tmp/import.archive"),
        workspace_root,
    }));
    let reconciler = Arc::new(RecordingReconciler::default());
    let local_applied = import_local_applied();
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs,
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::import_error(
            DomainError::InternalError("boom".to_string()),
            local_applied,
        )),
        files.clone(),
        reconciler.clone(),
    );

    let job_id = service
        .start_import(Path::new("/tmp/source.archive"), true)
        .expect("start import");

    let status = wait_for_job_cleanup(&service, &files, &job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert_eq!(status.error.as_deref(), Some("Internal error: boom"));
    assert_eq!(status.local_applied, Some(local_applied.into()));
    assert_eq!(status.reconcile_error, None);
    let json = serde_json::to_value(&status).expect("serialize partial import failure status");
    let obj = json.as_object().expect("status JSON object");
    assert_eq!(obj.get("kind").and_then(|v| v.as_str()), Some("import"));
    assert_eq!(obj.get("state").and_then(|v| v.as_str()), Some("failed"));
    assert_eq!(obj.get("result"), Some(&serde_json::Value::Null));
    assert_eq!(
        obj.get("error").and_then(|v| v.as_str()),
        Some("Internal error: boom")
    );
    assert_eq!(
        obj.get("local_applied"),
        Some(&serde_json::json!({
            "files_written": local_applied.files_written,
            "bytes_written": local_applied.bytes_written,
            "target_changed": true
        }))
    );
    assert!(
        !obj.contains_key("reconcile_error"),
        "absent reconcile_error must be omitted from status JSON"
    );
    assert_eq!(
        *files
            .data_roots
            .lock()
            .expect("lock initialized data roots"),
        vec![data_root]
    );
    assert_eq!(
        *reconciler.reasons.lock().expect("lock reconcile reasons"),
        vec!["import".to_string()]
    );
}

#[tokio::test]
async fn partial_import_cancel_initializes_reconciles_and_reports_local_mutation() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let data_root = PathBuf::from("/tmp/tauritavern-partial-cancel-data-root");
    let files = Arc::new(RecordingFiles::with_import(ImportArchiveExecutionRequest {
        data_root: data_root.clone(),
        archive_path: PathBuf::from("/tmp/import.archive"),
        workspace_root: PathBuf::from("/tmp/tauritavern-partial-cancel-workspace"),
    }));
    let reconciler = Arc::new(RecordingReconciler::default());
    let local_applied = import_local_applied();
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs,
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::import_error(
            DomainError::Cancelled("cancelled".to_string()),
            local_applied,
        )),
        files.clone(),
        reconciler.clone(),
    );

    let job_id = service
        .start_import(Path::new("/tmp/source.archive"), true)
        .expect("start import");

    let status =
        wait_for_job_cleanup(&service, &files, &job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert_eq!(status.local_applied, Some(local_applied.into()));
    assert_eq!(
        *files
            .data_roots
            .lock()
            .expect("lock initialized data roots"),
        vec![data_root]
    );
    assert_eq!(
        *reconciler.reasons.lock().expect("lock reconcile reasons"),
        vec!["import".to_string()]
    );
}

#[tokio::test]
async fn partial_import_failure_reports_reconcile_error() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let data_root = PathBuf::from("/tmp/tauritavern-partial-reconcile-data-root");
    let files = Arc::new(RecordingFiles::with_import(ImportArchiveExecutionRequest {
        data_root,
        archive_path: PathBuf::from("/tmp/import.archive"),
        workspace_root: PathBuf::from("/tmp/tauritavern-partial-reconcile-workspace"),
    }));
    let local_applied = import_local_applied();
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs,
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::import_error(
            DomainError::InternalError("boom".to_string()),
            local_applied,
        )),
        files.clone(),
        TestReconciler::failing("cache stale"),
    );

    let job_id = service
        .start_import(Path::new("/tmp/source.archive"), true)
        .expect("start import");

    let status = wait_for_job_cleanup(&service, &files, &job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert_eq!(status.local_applied, Some(local_applied.into()));
    assert_eq!(
        status.reconcile_error.as_deref(),
        Some("failed to refresh runtime caches: Internal error: cache stale")
    );
    let json = serde_json::to_value(&status).expect("serialize partial import reconcile failure");
    let obj = json.as_object().expect("status JSON object");
    assert_eq!(obj.get("kind").and_then(|v| v.as_str()), Some("import"));
    assert_eq!(obj.get("state").and_then(|v| v.as_str()), Some("failed"));
    assert_eq!(obj.get("result"), Some(&serde_json::Value::Null));
    assert_eq!(
        obj.get("error").and_then(|v| v.as_str()),
        Some("Internal error: boom")
    );
    assert_eq!(
        obj.get("local_applied"),
        Some(&serde_json::json!({
            "files_written": local_applied.files_written,
            "bytes_written": local_applied.bytes_written,
            "target_changed": true
        }))
    );
    assert_eq!(
        obj.get("reconcile_error").and_then(|v| v.as_str()),
        Some("failed to refresh runtime caches: Internal error: cache stale")
    );
    assert!(obj.get("finished_at").is_some_and(|v| v.is_string()));
}

#[tokio::test]
async fn start_export_failure_releases_protected_path_without_calling_gateway_cleanup() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let output_path = PathBuf::from("/tmp/partial-tauritavern-data.zip");
    let files = Arc::new(RecordingFiles::with_export(ExportArchiveExecutionRequest {
        data_root: PathBuf::from("/tmp/data-root"),
        output_path: output_path.clone(),
        file_name: "tauritavern-data.zip".to_string(),
    }));
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::export_error(DomainError::InternalError(
            "boom".to_string(),
        ))),
        files.clone(),
        TestReconciler::unused(),
    );

    let job_id = service.start_export().expect("start export");

    let status = wait_for_job_state(&service, &job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert_eq!(status.error.as_deref(), Some("Internal error: boom"));
    assert!(
        files
            .cleaned_exports
            .lock()
            .expect("cleaned exports")
            .is_empty(),
        "service must not unconditionally call cleanup_export on failed export"
    );
    assert!(
        jobs.protected_export_artifact_paths().unwrap().is_empty(),
        "failed export must release its protected artifact path"
    );
}

#[tokio::test]
async fn export_artifact_is_claimed_once_and_disposed_when_delivery_ends() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let job = Arc::new(DataArchiveJobHandle::new("job-1", DATA_ARCHIVE_KIND_EXPORT));
    let archive_path = PathBuf::from("/tmp/staged-export.zip");
    assert_eq!(
        job.try_complete_export("tauritavern-data.zip".to_string(), archive_path.clone())
            .expect("complete export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("job-1", job).expect("insert job");
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::default()),
        Arc::new(RecordingFiles::default()),
        TestReconciler::unused(),
    );
    let completed_status = service.get_status("job-1").expect("completed status");
    let completed_json =
        serde_json::to_value(&completed_status).expect("serialize completed export status");
    let completed_obj = completed_json.as_object().expect("status JSON object");
    assert_eq!(
        completed_obj.get("job_id").and_then(|v| v.as_str()),
        Some("job-1")
    );
    assert_eq!(
        completed_obj.get("kind").and_then(|v| v.as_str()),
        Some("export")
    );
    assert_eq!(
        completed_obj.get("state").and_then(|v| v.as_str()),
        Some("completed")
    );
    assert_eq!(completed_obj.get("error"), Some(&serde_json::Value::Null));
    assert_eq!(
        completed_obj.get("result"),
        Some(&serde_json::json!({
            "source_users": [],
            "target_user": null,
            "file_name": "tauritavern-data.zip",
            "archive_path": "/tmp/staged-export.zip",
            "artifact_state": "available"
        }))
    );
    assert!(!completed_obj.contains_key("local_applied"));
    assert!(!completed_obj.contains_key("reconcile_error"));
    assert!(
        completed_obj
            .get("started_at")
            .is_some_and(|v| v.is_string())
    );
    assert!(
        completed_obj
            .get("finished_at")
            .is_some_and(|v| v.is_string())
    );

    let artifact = service
        .claim_export_artifact("job-1")
        .expect("claim artifact");
    assert_eq!(artifact.archive_path, archive_path);
    assert!(service.claim_export_artifact("job-1").is_err());
    assert_eq!(
        jobs.protected_export_artifact_paths()
            .expect("protected paths"),
        vec![archive_path]
    );

    service
        .finish_export_delivery("job-1")
        .expect("finish delivery");
    assert!(service.claim_export_artifact("job-1").is_err());
    assert!(
        jobs.protected_export_artifact_paths()
            .expect("protected paths")
            .is_empty()
    );
    assert_eq!(
        service
            .get_status("job-1")
            .expect("status")
            .result
            .expect("result")
            .artifact_state
            .as_deref(),
        Some(DATA_ARCHIVE_ARTIFACT_DISPOSED)
    );
}

fn test_storage_maintenance()
-> Arc<crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator> {
    Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::new(
            Vec::new(),
        ),
    )
}

struct BlockingCancelExecutor {
    import_started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    import_release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    export_started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    export_release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    observed_cancelled: std::sync::atomic::AtomicBool,
}

impl BlockingCancelExecutor {
    fn for_import() -> (
        Self,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        (
            Self {
                import_started: Mutex::new(Some(started_tx)),
                import_release: Mutex::new(Some(release_rx)),
                export_started: Mutex::new(None),
                export_release: Mutex::new(None),
                observed_cancelled: std::sync::atomic::AtomicBool::new(false),
            },
            started_rx,
            release_tx,
        )
    }

    fn for_export() -> (
        Self,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        (
            Self {
                import_started: Mutex::new(None),
                import_release: Mutex::new(None),
                export_started: Mutex::new(Some(started_tx)),
                export_release: Mutex::new(Some(release_rx)),
                observed_cancelled: std::sync::atomic::AtomicBool::new(false),
            },
            started_rx,
            release_tx,
        )
    }
}

impl DataArchiveExecutor for BlockingCancelExecutor {
    fn import_full_data(
        &self,
        _request: ImportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
        if let Some(tx) = self.import_started.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.import_release.lock().unwrap().take() {
            let _ = rx.recv();
        }
        let cancelled = is_cancelled();
        self.observed_cancelled
            .store(cancelled, std::sync::atomic::Ordering::Release);
        Err(DataArchiveImportFailure::new(
            DomainError::Cancelled("cancelled by user".to_string()),
            DataArchiveLocalMutationSummary::default(),
        ))
    }

    fn export_full_data(
        &self,
        _request: ExportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError> {
        if let Some(tx) = self.export_started.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.export_release.lock().unwrap().take() {
            let _ = rx.recv();
        }
        let cancelled = is_cancelled();
        self.observed_cancelled
            .store(cancelled, std::sync::atomic::Ordering::Release);
        Err(DomainError::Cancelled("cancelled by user".to_string()))
    }

    fn export_user_backup(
        &self,
        _request: UserBackupArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError> {
        unreachable!()
    }
}

struct RecordingMaintenanceHook {
    lock: Arc<tokio::sync::RwLock<()>>,
    calls: Mutex<Vec<(bool, bool)>>,
    fail: bool,
}

impl RecordingMaintenanceHook {
    fn new(fail: bool) -> Self {
        Self {
            lock: Arc::new(tokio::sync::RwLock::new(())),
            calls: Mutex::new(Vec::new()),
            fail,
        }
    }
}

#[async_trait]
impl tt_ports::database::PrimaryStorageMaintenance for RecordingMaintenanceHook {
    async fn prepare_maintenance(
        &self,
        close_connections: bool,
        non_blocking: bool,
    ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
        self.calls
            .lock()
            .unwrap()
            .push((close_connections, non_blocking));
        if self.fail {
            return Err(DomainError::InternalError(
                "maintenance prepare failed".to_string(),
            ));
        }
        Ok(self.lock.clone().write_owned().await)
    }

    async fn prepare_sync_maintenance(
        &self,
        _receiving: bool,
    ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
        unreachable!()
    }
}

struct UserBackupExecutor {
    maintenance_lock: Arc<tokio::sync::RwLock<()>>,
    lock_held_during_export: std::sync::atomic::AtomicBool,
    fail: bool,
}

impl DataArchiveExecutor for UserBackupExecutor {
    fn import_full_data(
        &self,
        _request: ImportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
        unreachable!()
    }

    fn export_full_data(
        &self,
        _request: ExportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError> {
        unreachable!()
    }

    fn export_user_backup(
        &self,
        _request: UserBackupArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError> {
        let held = self.maintenance_lock.try_read().is_err();
        self.lock_held_during_export
            .store(held, std::sync::atomic::Ordering::Release);
        if self.fail {
            Err(DomainError::InternalError(
                "user backup write failed".to_string(),
            ))
        } else {
            Ok(())
        }
    }
}

struct UserBackupFiles {
    target_output_path: PathBuf,
    file_name: String,
    observed_protected_paths: Mutex<Vec<PathBuf>>,
    cleaned_exports: Mutex<Vec<PathBuf>>,
}

#[async_trait]
impl DataArchiveFileGateway for UserBackupFiles {
    fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
        unreachable!()
    }

    fn prepare_import_archive(
        &self,
        _archive_path: &Path,
        _archive_is_temporary: bool,
        _job_id: &str,
    ) -> Result<ImportArchiveExecutionRequest, DomainError> {
        unreachable!()
    }

    fn prepare_export_archive(
        &self,
        _job_id: &str,
        _protected_paths: &[PathBuf],
    ) -> Result<ExportArchiveExecutionRequest, DomainError> {
        unreachable!()
    }

    fn prepare_user_backup_archive(
        &self,
        _handle: &str,
        include_secrets: bool,
        protected_paths: &[PathBuf],
    ) -> Result<UserBackupArchiveTarget, DomainError> {
        *self.observed_protected_paths.lock().unwrap() = protected_paths.to_vec();
        Ok(UserBackupArchiveTarget {
            file_name: self.file_name.clone(),
            request: UserBackupArchiveExecutionRequest {
                user_root: PathBuf::from("/tmp/user-root"),
                output_path: self.target_output_path.clone(),
                include_secrets,
            },
        })
    }

    fn cleanup_directory(&self, _path: &Path) {}

    fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
        self.cleaned_exports
            .lock()
            .unwrap()
            .push(archive_path.to_path_buf());
        Ok(())
    }

    async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
        Ok(())
    }
}

#[tokio::test]
async fn cancel_active_import_cleans_up_workspace_and_marks_cancelled() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let workspace_root = PathBuf::from("/tmp/tauritavern-cancel-import-workspace");
    let files = Arc::new(RecordingFiles::with_import(ImportArchiveExecutionRequest {
        data_root: PathBuf::from("/tmp/tauritavern-cancel-data-root"),
        archive_path: PathBuf::from("/tmp/import.archive"),
        workspace_root: workspace_root.clone(),
    }));
    let (executor, started_rx, release_tx) = BlockingCancelExecutor::for_import();
    let executor = Arc::new(executor);
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs,
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    );

    let job_id = service
        .start_import(Path::new("/tmp/source.archive"), true)
        .expect("start import");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("import should start")
        .expect("started sender");

    service.cancel(&job_id).expect("request import cancel");
    release_tx.send(()).expect("release import executor");

    let status =
        wait_for_job_cleanup(&service, &files, &job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert_eq!(status.local_applied, None);
    assert!(
        executor
            .observed_cancelled
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert_eq!(
        *files.cleaned_directories.lock().unwrap(),
        vec![workspace_root]
    );
}

#[tokio::test]
async fn cancel_active_export_cleans_up_export_and_releases_protected_paths() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let output_path = PathBuf::from("/tmp/tauritavern-cancel-export.zip");
    let files = Arc::new(RecordingFiles::with_export(ExportArchiveExecutionRequest {
        data_root: PathBuf::from("/tmp/tauritavern-cancel-data-root"),
        output_path: output_path.clone(),
        file_name: "tauritavern-data.zip".to_string(),
    }));
    let (executor, started_rx, release_tx) = BlockingCancelExecutor::for_export();
    let executor = Arc::new(executor);
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    );

    let job_id = service.start_export().expect("start export");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("export should start")
        .expect("started sender");

    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![output_path.clone()],
        "in-flight export path must stay protected while running"
    );

    service.cancel(&job_id).expect("request export cancel");
    release_tx.send(()).expect("release export executor");

    let status = wait_for_job_state(&service, &job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(status.result.is_none());
    assert!(
        executor
            .observed_cancelled
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert!(
        files.cleaned_exports.lock().unwrap().is_empty(),
        "archive writer owns partial output cleanup on cancellation"
    );
    assert!(
        jobs.protected_export_artifact_paths().unwrap().is_empty(),
        "cancelled export must release its protected artifact path"
    );
}

#[tokio::test]
async fn start_import_cleans_up_workspace_when_prepare_archive_fails() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let workspace_root = PathBuf::from("/tmp/tauritavern-prepare-fail-workspace");
    let files = Arc::new(RecordingFiles::with_import(ImportArchiveExecutionRequest {
        data_root: PathBuf::from("/tmp/tauritavern-prepare-fail-data-root"),
        archive_path: PathBuf::from("/tmp/import.archive"),
        workspace_root: workspace_root.clone(),
    }));
    let failing_hook = Arc::new(RecordingMaintenanceHook::new(true));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            failing_hook,
        ),
    );
    let service = DataArchiveService::new(
        maintenance,
        jobs,
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::default()),
        files.clone(),
        TestReconciler::unused(),
    );

    let job_id = service
        .start_import(Path::new("/tmp/source.archive"), true)
        .expect("start import");
    let status = wait_for_job_cleanup(&service, &files, &job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert!(
        status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("maintenance prepare failed"))
    );
    assert_eq!(
        *files.cleaned_directories.lock().unwrap(),
        vec![workspace_root]
    );
}

#[tokio::test]
async fn export_user_backup_acquires_maintenance_lock_and_does_not_call_gateway_cleanup_on_failure()
{
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let existing_export = PathBuf::from("/tmp/protected-export.zip");
    let existing_job = Arc::new(DataArchiveJobHandle::new_export(
        "existing-export",
        existing_export.clone(),
    ));
    jobs.insert("existing-export", existing_job).unwrap();

    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let backup_path = PathBuf::from("/tmp/.user-backup-alice-12345.zip");
    let files = Arc::new(UserBackupFiles {
        target_output_path: backup_path.clone(),
        file_name: "alice-backup.zip".to_string(),
        observed_protected_paths: Mutex::new(Vec::new()),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let executor = Arc::new(UserBackupExecutor {
        maintenance_lock: hook.lock.clone(),
        lock_held_during_export: std::sync::atomic::AtomicBool::new(false),
        fail: true,
    });
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    );

    let err = service
        .export_user_backup("alice".to_string(), false)
        .await
        .expect_err("failing user backup should return error");
    assert!(err.to_string().contains("user backup write failed"));
    assert!(
        executor
            .lock_held_during_export
            .load(std::sync::atomic::Ordering::Acquire),
        "maintenance lock must be held while export_user_backup executes"
    );
    assert_eq!(*hook.calls.lock().unwrap(), vec![(false, false)]);
    assert!(
        hook.lock.try_read().is_ok(),
        "maintenance lock must be released after export_user_backup fails"
    );
    assert_eq!(
        *files.observed_protected_paths.lock().unwrap(),
        vec![existing_export.clone()]
    );
    assert!(
        files.cleaned_exports.lock().unwrap().is_empty(),
        "service must not call cleanup_export on executor failure (writer owns partial cleanup)"
    );
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![existing_export],
        "failed user backup must clear its own protected path without disturbing other exports"
    );
}

#[tokio::test]
async fn start_export_prepare_archive_failure_does_not_call_gateway_cleanup() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let output_path = PathBuf::from("/tmp/preexisting-export.zip");
    let files = Arc::new(RecordingFiles::with_export(ExportArchiveExecutionRequest {
        data_root: PathBuf::from("/tmp/data-root"),
        output_path,
        file_name: "tauritavern-data.zip".to_string(),
    }));
    let failing_hook = Arc::new(RecordingMaintenanceHook::new(true));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            failing_hook,
        ),
    );
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::default()),
        files.clone(),
        TestReconciler::unused(),
    );

    let job_id = service.start_export().expect("start export");
    let status = wait_for_job_state(&service, &job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert!(
        status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("maintenance prepare failed"))
    );
    assert!(
        files.cleaned_exports.lock().unwrap().is_empty(),
        "prepare_archive failure must never call cleanup_export"
    );
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
}

struct CancellableUserBackupExecutor {
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    observed_cancelled: std::sync::atomic::AtomicBool,
    maintenance_lock: Arc<tokio::sync::RwLock<()>>,
    lock_held_during_export: std::sync::atomic::AtomicBool,
}

impl CancellableUserBackupExecutor {
    fn new(
        maintenance_lock: Arc<tokio::sync::RwLock<()>>,
    ) -> (
        Self,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        (
            Self {
                started: Mutex::new(Some(started_tx)),
                release: Mutex::new(Some(release_rx)),
                observed_cancelled: std::sync::atomic::AtomicBool::new(false),
                maintenance_lock,
                lock_held_during_export: std::sync::atomic::AtomicBool::new(false),
            },
            started_rx,
            release_tx,
        )
    }
}

impl DataArchiveExecutor for CancellableUserBackupExecutor {
    fn import_full_data(
        &self,
        _request: ImportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
        unreachable!()
    }

    fn export_full_data(
        &self,
        _request: ExportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError> {
        unreachable!()
    }

    fn export_user_backup(
        &self,
        _request: UserBackupArchiveExecutionRequest,
        report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError> {
        self.lock_held_during_export.store(
            self.maintenance_lock.try_read().is_err(),
            std::sync::atomic::Ordering::Release,
        );
        report_progress("zipping", 42.0, "Writing user backup");
        if let Some(tx) = self.started.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release.lock().unwrap().take() {
            rx.recv_timeout(Duration::from_secs(5))
                .expect("test must release executor after requesting cancellation");
        }
        let cancelled = is_cancelled();
        self.observed_cancelled
            .store(cancelled, std::sync::atomic::Ordering::Release);
        if cancelled {
            Err(DomainError::cancelled("Job cancelled"))
        } else {
            Err(DomainError::InternalError(
                "executor resumed without cancellation".to_string(),
            ))
        }
    }
}

#[tokio::test]
async fn start_user_backup_export_reports_progress_cancels_mid_flight_and_releases_lock() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let backup_path = PathBuf::from("/tmp/.user-backup-cancel-job.zip");
    let files = Arc::new(UserBackupFiles {
        target_output_path: backup_path.clone(),
        file_name: "alice-backup.zip".to_string(),
        observed_protected_paths: Mutex::new(Vec::new()),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (executor, started_rx, release_tx) = CancellableUserBackupExecutor::new(hook.lock.clone());
    let executor = Arc::new(executor);
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    );

    let job_id = service
        .start_user_backup_export("alice".to_string(), false)
        .expect("start user backup export");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("user backup executor should start")
        .expect("started signal");

    let running_status = service.get_status(&job_id).expect("running status");
    assert_eq!(running_status.kind, DATA_ARCHIVE_KIND_EXPORT);
    assert_eq!(running_status.state, DATA_ARCHIVE_STATE_RUNNING);
    assert_eq!(running_status.stage, "zipping");
    assert_eq!(running_status.progress_percent, 42.0);
    assert!(hook.lock.try_read().is_err());
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![backup_path]
    );

    service.cancel(&job_id).expect("cancel user backup job");
    release_tx.send(()).expect("release user backup executor");

    let status = wait_for_job_state(&service, &job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(status.result.is_none());
    assert!(
        executor
            .observed_cancelled
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert!(
        executor
            .lock_held_during_export
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert!(
        hook.lock.try_read().is_ok(),
        "maintenance lock must be released after user backup cancel"
    );
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
    assert!(files.cleaned_exports.lock().unwrap().is_empty());
}

#[tokio::test]
async fn start_user_backup_export_completes_and_supports_artifact_delivery_lifecycle() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let backup_path = PathBuf::from("/tmp/.user-backup-complete.zip");
    let files = Arc::new(UserBackupFiles {
        target_output_path: backup_path.clone(),
        file_name: "alice-2026.zip".to_string(),
        observed_protected_paths: Mutex::new(Vec::new()),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let executor = Arc::new(UserBackupExecutor {
        maintenance_lock: hook.lock.clone(),
        lock_held_during_export: std::sync::atomic::AtomicBool::new(false),
        fail: false,
    });
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor,
        files,
        TestReconciler::unused(),
    );

    let job_id = service
        .start_user_backup_export("alice".to_string(), true)
        .expect("start user backup export");
    let status = wait_for_job_state(&service, &job_id, DATA_ARCHIVE_STATE_COMPLETED).await;
    let result = status.result.expect("completed user backup result");
    assert_eq!(result.file_name.as_deref(), Some("alice-2026.zip"));
    assert_eq!(
        result.archive_path.as_deref(),
        Some(backup_path.to_string_lossy().as_ref())
    );

    let artifact = service
        .claim_export_artifact(&job_id)
        .expect("claim user backup artifact");
    assert_eq!(artifact.file_name, "alice-2026.zip");
    assert_eq!(artifact.archive_path, backup_path);
    assert!(service.claim_export_artifact(&job_id).is_err());

    service
        .finish_export_delivery(&job_id)
        .expect("finish user backup delivery");
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
}

#[tokio::test]
async fn export_user_backup_cancels_executor_and_releases_lock_when_future_is_dropped() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let backup_path = PathBuf::from("/tmp/.user-backup-drop-cancel.zip");
    let files = Arc::new(UserBackupFiles {
        target_output_path: backup_path.clone(),
        file_name: "alice-drop.zip".to_string(),
        observed_protected_paths: Mutex::new(Vec::new()),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (executor, started_rx, release_tx) = CancellableUserBackupExecutor::new(hook.lock.clone());
    let executor = Arc::new(executor);
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    );

    {
        let export_fut = service.export_user_backup("alice".to_string(), false);
        tokio::pin!(export_fut);
        tokio::select! {
            res = &mut export_fut => panic!("export unexpectedly finished before drop: {res:?}"),
            started = tokio::time::timeout(Duration::from_secs(5), started_rx) => {
                started
                    .expect("user backup executor should start")
                    .expect("started signal");
            }
        }
        assert!(hook.lock.try_read().is_err());
        assert_eq!(
            jobs.protected_export_artifact_paths().unwrap(),
            vec![backup_path]
        );
        // `export_fut` drops here, firing `CancelJobOnDrop`.
    }

    release_tx
        .send(())
        .expect("release dropped user backup executor");

    let _lock = tokio::time::timeout(Duration::from_secs(5), hook.lock.read())
        .await
        .expect("dropped export_user_backup did not release lock promptly");
    drop(_lock);

    tokio::time::timeout(Duration::from_secs(5), async {
        while !jobs.protected_export_artifact_paths().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropped export_user_backup did not clear protected path promptly");

    assert!(
        executor
            .observed_cancelled
            .load(std::sync::atomic::Ordering::Acquire),
        "dropping export_user_backup future must flip is_cancelled() to true in executor"
    );
    assert!(files.cleaned_exports.lock().unwrap().is_empty());
}

#[tokio::test]
async fn export_user_backup_success_returns_result_and_clears_protected_path() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let backup_path = PathBuf::from("/tmp/.user-backup-ok.zip");
    let files = Arc::new(UserBackupFiles {
        target_output_path: backup_path.clone(),
        file_name: "alice-ok.zip".to_string(),
        observed_protected_paths: Mutex::new(Vec::new()),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let executor = Arc::new(UserBackupExecutor {
        maintenance_lock: hook.lock.clone(),
        lock_held_during_export: std::sync::atomic::AtomicBool::new(false),
        fail: false,
    });
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor,
        files,
        TestReconciler::unused(),
    );

    let result = service
        .export_user_backup("alice".to_string(), true)
        .await
        .expect("user backup succeeds");
    assert_eq!(result.file_name, "alice-ok.zip");
    assert_eq!(result.archive_path, backup_path.to_string_lossy());
    assert!(hook.lock.try_read().is_ok());
    assert!(
        jobs.protected_export_artifact_paths().unwrap().is_empty(),
        "completed export_user_backup must not leak a stale protected artifact path"
    );
    assert_eq!(
        jobs.len(),
        0,
        "completed compat export_user_backup must unregister from job registry"
    );
}

#[tokio::test]
async fn try_complete_export_arbitrates_cancel_before_and_after_completion_atomically() {
    let cancel_before_path = PathBuf::from("/tmp/cancel-before-complete.zip");
    let cancel_before = Arc::new(DataArchiveJobHandle::new_export(
        "job-cancel-before",
        cancel_before_path.clone(),
    ));
    cancel_before
        .mark_running("zipping", "Writing archive")
        .expect("mark running");
    cancel_before.request_cancel();
    assert!(cancel_before.is_cancel_requested());
    assert_eq!(
        cancel_before.snapshot().expect("snapshot").message,
        "Cancellation requested"
    );

    let decision = cancel_before
        .try_complete_export("export.zip".to_string(), cancel_before_path.clone())
        .expect("try_complete_export");
    assert_eq!(
        decision,
        ExportCompletionDecision::CancelledNeedsCleanup,
        "cancel requested before completion must defer terminal publication until cleanup finishes"
    );
    let cleaning_status = cancel_before.snapshot().expect("cleaning snapshot");
    assert_eq!(cleaning_status.state, DATA_ARCHIVE_STATE_RUNNING);
    assert_eq!(cleaning_status.stage, "cancelling");
    assert_eq!(cleaning_status.message, "Cleaning up cancelled export");
    assert!(cleaning_status.result.is_none());
    assert!(cleaning_status.finished_at.is_none());
    assert_eq!(
        cancel_before
            .protected_export_artifact_path()
            .expect("protected path during cleanup"),
        Some(cancel_before_path.clone())
    );

    cancel_before.mark_cancelled().expect("mark cancelled");
    let status = cancel_before.snapshot().expect("cancelled snapshot");
    assert_eq!(status.state, DATA_ARCHIVE_STATE_CANCELLED);
    assert_eq!(status.stage, "cancelled");
    assert_eq!(status.message, "Job cancelled");
    assert!(status.result.is_none());
    assert!(status.error.is_none());
    assert!(status.finished_at.is_some());
    assert!(
        cancel_before
            .protected_export_artifact_path()
            .expect("protected path")
            .is_none()
    );
    assert_eq!(
        cancel_before
            .try_complete_export("export.zip".to_string(), cancel_before_path)
            .expect("already terminal"),
        ExportCompletionDecision::AlreadyTerminal
    );

    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let cancel_after_path = PathBuf::from("/tmp/cancel-after-complete.zip");
    let cancel_after = Arc::new(DataArchiveJobHandle::new_export(
        "job-cancel-after",
        cancel_after_path.clone(),
    ));
    jobs.insert("job-cancel-after", cancel_after.clone())
        .expect("insert completed job");
    assert_eq!(
        cancel_after
            .try_complete_export("export.zip".to_string(), cancel_after_path.clone())
            .expect("complete export"),
        ExportCompletionDecision::Completed
    );

    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::default()),
        Arc::new(RecordingFiles::default()),
        TestReconciler::unused(),
    );
    service
        .cancel("job-cancel-after")
        .expect("cancel after complete returns ok");
    assert!(
        !cancel_after.is_cancel_requested(),
        "cancel after terminal completion must not mutate cancel_requested"
    );
    let status = service.get_status("job-cancel-after").expect("status");
    assert_eq!(status.state, DATA_ARCHIVE_STATE_COMPLETED);
    assert_eq!(status.message, "Export completed");
    assert_eq!(
        status
            .result
            .as_ref()
            .and_then(|r| r.artifact_state.as_deref()),
        Some(DATA_ARCHIVE_ARTIFACT_AVAILABLE)
    );
    let claimed = service
        .claim_export_artifact("job-cancel-after")
        .expect("claim after late cancel must still succeed");
    assert_eq!(claimed.archive_path, cancel_after_path);
    assert_eq!(claimed.file_name, "export.zip");

    // Verify atomic `discard_export_or_cancel` arbitration for `CancelJobOnDrop` and `discard_export_job`.
    let running_drop = DataArchiveJobHandle::new_export(
        "job-drop-running",
        PathBuf::from("/tmp/drop-running.zip"),
    );
    running_drop
        .mark_running("zipping", "Writing archive")
        .expect("mark running");
    assert_eq!(
        running_drop
            .discard_export_or_cancel("job-drop-running")
            .expect("discard running export"),
        None
    );
    assert!(running_drop.is_cancel_requested());
    assert_eq!(
        running_drop
            .try_complete_export(
                "drop-running.zip".to_string(),
                PathBuf::from("/tmp/drop-running.zip"),
            )
            .expect("try_complete_export after drop cancel"),
        ExportCompletionDecision::CancelledNeedsCleanup
    );
    assert_eq!(
        running_drop.snapshot().expect("snapshot").state,
        DATA_ARCHIVE_STATE_RUNNING
    );
    running_drop.mark_cancelled().expect("mark cancelled");
    assert_eq!(
        running_drop.snapshot().expect("snapshot").state,
        DATA_ARCHIVE_STATE_CANCELLED
    );

    let completed_drop_path = PathBuf::from("/tmp/drop-completed.zip");
    let completed_drop =
        DataArchiveJobHandle::new_export("job-drop-completed", completed_drop_path.clone());
    assert_eq!(
        completed_drop
            .try_complete_export(
                "drop-completed.zip".to_string(),
                completed_drop_path.clone()
            )
            .expect("complete before drop"),
        ExportCompletionDecision::Completed
    );
    assert_eq!(
        completed_drop
            .discard_export_or_cancel("job-drop-completed")
            .expect("discard completed export"),
        Some(completed_drop_path)
    );
    assert_eq!(
        completed_drop
            .discard_export_or_cancel("job-drop-completed")
            .expect("idempotent discard"),
        None
    );
    assert_eq!(
        completed_drop
            .snapshot()
            .expect("snapshot")
            .result
            .and_then(|r| r.artifact_state),
        Some(DATA_ARCHIVE_ARTIFACT_DISPOSED.to_string())
    );
    assert!(
        completed_drop
            .protected_export_artifact_path()
            .expect("protected path")
            .is_none()
    );
}

struct LateCancelExportExecutor {
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl DataArchiveExecutor for LateCancelExportExecutor {
    fn import_full_data(
        &self,
        _request: ImportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
        unreachable!()
    }

    fn export_full_data(
        &self,
        request: ExportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError> {
        if let Some(tx) = self.started.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release.lock().unwrap().take() {
            let _ = rx.recv();
        }
        // Intentionally ignore `is_cancelled()` and succeed so `try_complete_export` arbitrates.
        Ok(ArchiveExportExecutionReport {
            file_name: request.file_name,
            archive_path: request.output_path,
        })
    }

    fn export_user_backup(
        &self,
        _request: UserBackupArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError> {
        unreachable!()
    }
}

#[tokio::test]
async fn start_export_cancelled_before_completion_cleans_up_file_without_publishing_available() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let output_path = PathBuf::from("/tmp/late-cancel-export.zip");
    let files = Arc::new(RecordingFiles::with_export(ExportArchiveExecutionRequest {
        data_root: PathBuf::from("/tmp/data-root"),
        output_path: output_path.clone(),
        file_name: "late-cancel.zip".to_string(),
    }));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let executor = Arc::new(LateCancelExportExecutor {
        started: Mutex::new(Some(started_tx)),
        release: Mutex::new(Some(release_rx)),
    });
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor,
        files.clone(),
        TestReconciler::unused(),
    );

    let job_id = service.start_export().expect("start export");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("export should start")
        .expect("started signal");

    service.cancel(&job_id).expect("cancel running export");
    release_tx.send(()).expect("release export executor");

    let status = wait_for_job_state(&service, &job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(status.result.is_none());
    assert!(service.claim_export_artifact(&job_id).is_err());
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
    assert_eq!(
        *files.cleaned_exports.lock().unwrap(),
        vec![output_path],
        "service must clean up newly created export when try_complete_export sees cancel"
    );
}

struct PostCompleteDropExecutor {
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl DataArchiveExecutor for PostCompleteDropExecutor {
    fn import_full_data(
        &self,
        _request: ImportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
        unreachable!()
    }

    fn export_full_data(
        &self,
        _request: ExportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError> {
        unreachable!()
    }

    fn export_user_backup(
        &self,
        _request: UserBackupArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError> {
        if let Some(tx) = self.started.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release.lock().unwrap().take() {
            let _ = rx.recv();
        }
        Ok(())
    }
}

#[tokio::test]
async fn export_user_backup_unregisters_on_repeated_success_failure_and_future_drop() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let backup_path = PathBuf::from("/tmp/.user-backup-retention.zip");
    let files = Arc::new(UserBackupFiles {
        target_output_path: backup_path.clone(),
        file_name: "alice-retention.zip".to_string(),
        observed_protected_paths: Mutex::new(Vec::new()),
        cleaned_exports: Mutex::new(Vec::new()),
    });

    // 1. Repeated successes leave registry empty.
    let ok_service = DataArchiveService::new(
        maintenance.clone(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(UserBackupExecutor {
            maintenance_lock: hook.lock.clone(),
            lock_held_during_export: std::sync::atomic::AtomicBool::new(false),
            fail: false,
        }),
        files.clone(),
        TestReconciler::unused(),
    );
    for _ in 0..5 {
        ok_service
            .export_user_backup("alice".to_string(), false)
            .await
            .expect("user backup succeeds");
        assert_eq!(jobs.len(), 0);
        assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
    }

    // 2. Repeated failures leave registry empty.
    let fail_service = DataArchiveService::new(
        maintenance.clone(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(UserBackupExecutor {
            maintenance_lock: hook.lock.clone(),
            lock_held_during_export: std::sync::atomic::AtomicBool::new(false),
            fail: true,
        }),
        files.clone(),
        TestReconciler::unused(),
    );
    for _ in 0..5 {
        assert!(
            fail_service
                .export_user_backup("alice".to_string(), false)
                .await
                .is_err()
        );
        assert_eq!(jobs.len(), 0);
        assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
    }

    // 3. Mid-flight future drop unregisters once cancelled task exits.
    let (cancel_executor, started_rx, cancel_release_tx) =
        CancellableUserBackupExecutor::new(hook.lock.clone());
    let drop_service = DataArchiveService::new(
        maintenance.clone(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(cancel_executor),
        files.clone(),
        TestReconciler::unused(),
    );
    {
        let export_fut = drop_service.export_user_backup("alice".to_string(), false);
        tokio::pin!(export_fut);
        tokio::select! {
            res = &mut export_fut => panic!("export unexpectedly finished before drop: {res:?}"),
            started = tokio::time::timeout(Duration::from_secs(5), started_rx) => {
                started
                    .expect("user backup executor should start")
                    .expect("started signal");
            }
        }
        assert_eq!(jobs.len(), 1);
    }
    cancel_release_tx
        .send(())
        .expect("release dropped user backup executor");
    let _lock = tokio::time::timeout(Duration::from_secs(5), hook.lock.read())
        .await
        .expect("dropped export_user_backup did not release lock promptly");
    drop(_lock);
    tokio::time::timeout(Duration::from_secs(5), async {
        while jobs.len() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropped export_user_backup did not unregister promptly");
    assert_eq!(jobs.len(), 0);
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());

    // 4. Future dropped right after task completes cleans up the artifact and leaves registry empty.
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let post_complete_service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(PostCompleteDropExecutor {
            started: Mutex::new(Some(done_tx)),
            release: Mutex::new(Some(release_rx)),
        }),
        files.clone(),
        TestReconciler::unused(),
    );
    {
        let export_fut = post_complete_service.export_user_backup("alice".to_string(), false);
        tokio::pin!(export_fut);
        tokio::select! {
            res = &mut export_fut => panic!("export unexpectedly polled to completion: {res:?}"),
            started = tokio::time::timeout(Duration::from_secs(5), done_rx) => {
                started
                    .expect("post-complete executor should start")
                    .expect("started signal");
            }
        }
        // Release the executor now that `export_fut` is no longer polled, wait for the spawned
        // task to finish `try_complete_export` and unregister, then drop `export_fut` to exercise
        // `CancelJobOnDrop` post-completion cleanup deterministically.
        release_tx.send(()).expect("release post-complete executor");
        tokio::time::timeout(Duration::from_secs(5), async {
            while jobs.len() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completed compat export task did not unregister");
    }
    assert_eq!(jobs.len(), 0);
    assert_eq!(*files.cleaned_exports.lock().unwrap(), vec![backup_path]);
}

#[tokio::test]
async fn public_polling_jobs_bound_terminal_retention_without_evicting_active_or_undelivered() {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let active_export_path = PathBuf::from("/tmp/active-running-export.zip");
    let undelivered_export_path = PathBuf::from("/tmp/undelivered-export.zip");

    let active_export = Arc::new(DataArchiveJobHandle::new_export(
        "active-export",
        active_export_path.clone(),
    ));
    active_export
        .mark_running("zipping", "Still running")
        .expect("mark active export running");
    jobs.insert("active-export", active_export)
        .expect("insert active export");

    let active_import = Arc::new(DataArchiveJobHandle::new(
        "active-import",
        DATA_ARCHIVE_KIND_IMPORT,
    ));
    active_import
        .mark_running("extracting", "Still importing")
        .expect("mark active import running");
    jobs.insert("active-import", active_import)
        .expect("insert active import");

    let undelivered_export = Arc::new(DataArchiveJobHandle::new_export(
        "undelivered-export",
        undelivered_export_path.clone(),
    ));
    assert_eq!(
        undelivered_export
            .try_complete_export(
                "undelivered.zip".to_string(),
                undelivered_export_path.clone(),
            )
            .expect("complete undelivered export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("undelivered-export", undelivered_export)
        .expect("insert undelivered export");

    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::default()),
        Arc::new(RecordingFiles::default()),
        TestReconciler::unused(),
    );

    let total_evictable = MAX_RETAINED_TERMINAL_JOBS + 12;
    for idx in 0..total_evictable {
        let id = format!("terminal-{idx:03}");
        match idx % 4 {
            0 => {
                let job = Arc::new(DataArchiveJobHandle::new(&id, DATA_ARCHIVE_KIND_IMPORT));
                job.mark_completed_import(vec!["alice".to_string()], "alice".to_string())
                    .expect("complete import");
                jobs.insert(&id, job).expect("insert completed import");
            }
            1 => {
                let job = Arc::new(DataArchiveJobHandle::new_export(
                    &id,
                    PathBuf::from(format!("/tmp/failed-{idx}.zip")),
                ));
                job.mark_failed("boom").expect("mark failed");
                jobs.insert(&id, job).expect("insert failed export");
            }
            2 => {
                let job = Arc::new(DataArchiveJobHandle::new_export(
                    &id,
                    PathBuf::from(format!("/tmp/cancelled-{idx}.zip")),
                ));
                job.mark_cancelled().expect("mark cancelled");
                jobs.insert(&id, job).expect("insert cancelled export");
            }
            _ => {
                let path = PathBuf::from(format!("/tmp/disposed-{idx}.zip"));
                let job = Arc::new(DataArchiveJobHandle::new_export(&id, path.clone()));
                assert_eq!(
                    job.try_complete_export(format!("disposed-{idx}.zip"), path)
                        .expect("complete export"),
                    ExportCompletionDecision::Completed
                );
                jobs.insert(&id, job).expect("insert export");
                service
                    .claim_export_artifact(&id)
                    .expect("claim before dispose");
                service
                    .finish_export_delivery(&id)
                    .expect("dispose export artifact");
            }
        }
    }

    assert_eq!(
        jobs.len(),
        MAX_RETAINED_TERMINAL_JOBS + 3,
        "registry must retain at most MAX_RETAINED_TERMINAL_JOBS evictable jobs plus active/undelivered jobs"
    );

    // Oldest 12 evictable terminal jobs must have been evicted; newest 32 must remain.
    for idx in 0..12 {
        let id = format!("terminal-{idx:03}");
        assert!(
            matches!(service.get_status(&id), Err(DomainError::NotFound(_))),
            "expected oldest evictable job {id} to be evicted"
        );
    }
    for idx in 12..total_evictable {
        let id = format!("terminal-{idx:03}");
        assert!(
            service.get_status(&id).is_ok(),
            "expected recent evictable job {id} to be retained"
        );
    }

    // Active and undelivered jobs must NEVER be evicted.
    assert_eq!(
        service
            .get_status("active-export")
            .expect("active export retained")
            .state,
        DATA_ARCHIVE_STATE_RUNNING
    );
    assert_eq!(
        service
            .get_status("active-import")
            .expect("active import retained")
            .state,
        DATA_ARCHIVE_STATE_RUNNING
    );
    assert_eq!(
        service
            .get_status("undelivered-export")
            .expect("undelivered export retained")
            .state,
        DATA_ARCHIVE_STATE_COMPLETED
    );
    let protected = jobs
        .protected_export_artifact_paths()
        .expect("protected paths");
    assert!(protected.contains(&active_export_path));
    assert!(protected.contains(&undelivered_export_path));

    // Delivering the undelivered export makes it evictable with the newest sequence and prunes
    // the oldest surviving evictable job (`terminal-012`), keeping evictable count bounded.
    let artifact = service
        .claim_export_artifact("undelivered-export")
        .expect("claim undelivered export");
    assert_eq!(artifact.archive_path, undelivered_export_path);
    service
        .finish_export_delivery("undelivered-export")
        .expect("finish delivery");
    assert_eq!(jobs.len(), MAX_RETAINED_TERMINAL_JOBS + 2);
    assert!(matches!(
        service.get_status("terminal-012"),
        Err(DomainError::NotFound(_))
    ));
    assert_eq!(
        service
            .get_status("undelivered-export")
            .expect("just-disposed export stays retained")
            .result
            .and_then(|r| r.artifact_state),
        Some(DATA_ARCHIVE_ARTIFACT_DISPOSED.to_string())
    );

    // End-to-end bounded check through `start_user_backup_export` + `finish_export_delivery`.
    let e2e_jobs = Arc::new(DataArchiveJobRegistry::new());
    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let e2e_service = DataArchiveService::new(
        Arc::new(
            crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
                hook.clone(),
            ),
        ),
        e2e_jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(UserBackupExecutor {
            maintenance_lock: hook.lock.clone(),
            lock_held_during_export: std::sync::atomic::AtomicBool::new(false),
            fail: false,
        }),
        Arc::new(UserBackupFiles {
            target_output_path: PathBuf::from("/tmp/.bounded-user-backup.zip"),
            file_name: "bounded.zip".to_string(),
            observed_protected_paths: Mutex::new(Vec::new()),
            cleaned_exports: Mutex::new(Vec::new()),
        }),
        TestReconciler::unused(),
    );
    let mut ids = Vec::new();
    for _ in 0..(MAX_RETAINED_TERMINAL_JOBS + 5) {
        let id = e2e_service
            .start_user_backup_export("alice".to_string(), false)
            .expect("start user backup export");
        wait_for_job_state(&e2e_service, &id, DATA_ARCHIVE_STATE_COMPLETED).await;
        e2e_service.claim_export_artifact(&id).expect("claim");
        e2e_service.finish_export_delivery(&id).expect("finish");
        ids.push(id);
    }
    assert_eq!(e2e_jobs.len(), MAX_RETAINED_TERMINAL_JOBS);
    for old_id in &ids[..5] {
        assert!(matches!(
            e2e_service.get_status(old_id),
            Err(DomainError::NotFound(_))
        ));
    }
    for recent_id in &ids[5..] {
        assert!(e2e_service.get_status(recent_id).is_ok());
    }
}

struct DeterministicCancelWaitExecutor {
    maintenance_lock: Arc<tokio::sync::RwLock<()>>,
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    finished: Mutex<Option<tokio::sync::oneshot::Sender<bool>>>,
    lock_held_on_entry: std::sync::atomic::AtomicBool,
}

impl DeterministicCancelWaitExecutor {
    fn new(
        maintenance_lock: Arc<tokio::sync::RwLock<()>>,
    ) -> (
        Self,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        tokio::sync::oneshot::Receiver<bool>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        (
            Self {
                maintenance_lock,
                started: Mutex::new(Some(started_tx)),
                release: Mutex::new(Some(release_rx)),
                finished: Mutex::new(Some(finished_tx)),
                lock_held_on_entry: std::sync::atomic::AtomicBool::new(false),
            },
            started_rx,
            release_tx,
            finished_rx,
        )
    }

    fn wait_for_cancel(&self, is_cancelled: &dyn Fn() -> bool) -> bool {
        self.lock_held_on_entry.store(
            self.maintenance_lock.try_read().is_err(),
            std::sync::atomic::Ordering::Release,
        );
        if let Some(tx) = self.started.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release.lock().unwrap().take() {
            rx.recv_timeout(Duration::from_secs(5))
                .expect("test must release executor after triggering cancel");
        }
        let cancelled = is_cancelled();
        if let Some(tx) = self.finished.lock().unwrap().take() {
            let _ = tx.send(cancelled);
        }
        cancelled
    }
}

impl DataArchiveExecutor for DeterministicCancelWaitExecutor {
    fn import_full_data(
        &self,
        _request: ImportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
        if self.wait_for_cancel(is_cancelled) {
            Err(DataArchiveImportFailure::new(
                DomainError::cancelled("Job cancelled"),
                DataArchiveLocalMutationSummary::default(),
            ))
        } else {
            Err(DataArchiveImportFailure::new(
                DomainError::InternalError("executor resumed without cancellation".to_string()),
                DataArchiveLocalMutationSummary::default(),
            ))
        }
    }

    fn export_full_data(
        &self,
        _request: ExportArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError> {
        unreachable!()
    }

    fn export_user_backup(
        &self,
        _request: UserBackupArchiveExecutionRequest,
        _report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError> {
        if self.wait_for_cancel(is_cancelled) {
            Err(DomainError::cancelled("Job cancelled"))
        } else {
            Err(DomainError::InternalError(
                "executor resumed without cancellation".to_string(),
            ))
        }
    }
}

#[tokio::test]
async fn dropping_data_archive_service_cancels_active_background_jobs_and_releases_lock() {
    // 1. Active `start_user_backup_export`: background task must hold only `Weak` registry refs
    //    so dropping the last external `DataArchiveService` immediately runs `DataArchiveJobRegistry::drop`.
    let export_jobs = Arc::new(DataArchiveJobRegistry::new());
    let export_jobs_weak = Arc::downgrade(&export_jobs);
    let export_hook = Arc::new(RecordingMaintenanceHook::new(false));
    let export_maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            export_hook.clone(),
        ),
    );
    let (export_executor, export_started_rx, export_release_tx, export_finished_rx) =
        DeterministicCancelWaitExecutor::new(export_hook.lock.clone());
    let export_executor = Arc::new(export_executor);
    let export_files = Arc::new(UserBackupFiles {
        target_output_path: PathBuf::from("/tmp/.drop-service-user-backup.zip"),
        file_name: "alice-drop-service.zip".to_string(),
        observed_protected_paths: Mutex::new(Vec::new()),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let export_service = DataArchiveService::new(
        export_maintenance,
        export_jobs,
        tokio::runtime::Handle::current(),
        export_executor.clone(),
        export_files,
        TestReconciler::unused(),
    );

    let _export_job_id = export_service
        .start_user_backup_export("alice".to_string(), false)
        .expect("start user backup export");
    tokio::time::timeout(Duration::from_secs(5), export_started_rx)
        .await
        .expect("export executor must enter blocking execution")
        .expect("export started signal");
    assert!(
        export_executor
            .lock_held_on_entry
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert!(export_hook.lock.try_read().is_err());
    assert_eq!(
        export_jobs_weak.strong_count(),
        1,
        "spawned export task must not hold a strong Arc<DataArchiveJobRegistry>"
    );

    drop(export_service);
    assert!(
        export_jobs_weak.upgrade().is_none(),
        "dropping DataArchiveService must immediately drop DataArchiveJobRegistry"
    );
    export_release_tx
        .send(())
        .expect("release export executor after service drop");

    let export_cancelled = tokio::time::timeout(Duration::from_secs(5), export_finished_rx)
        .await
        .expect("export executor must unblock promptly after service drop")
        .expect("export finished signal");
    assert!(
        export_cancelled,
        "dropping DataArchiveService must flip is_cancelled() to true"
    );
    let _export_lock_guard = tokio::time::timeout(Duration::from_secs(5), export_hook.lock.read())
        .await
        .expect("maintenance lock must be released promptly after export cancel");
    drop(_export_lock_guard);

    // 2. Active `start_import`: same registry drop cancellation + workspace cleanup without panic.
    let import_jobs = Arc::new(DataArchiveJobRegistry::new());
    let import_jobs_weak = Arc::downgrade(&import_jobs);
    let import_hook = Arc::new(RecordingMaintenanceHook::new(false));
    let import_maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            import_hook.clone(),
        ),
    );
    let (import_executor, import_started_rx, import_release_tx, import_finished_rx) =
        DeterministicCancelWaitExecutor::new(import_hook.lock.clone());
    let import_executor = Arc::new(import_executor);
    let workspace_root = PathBuf::from("/tmp/tauritavern-drop-service-import-workspace");
    let import_files = Arc::new(RecordingFiles::with_import(ImportArchiveExecutionRequest {
        data_root: PathBuf::from("/tmp/tauritavern-drop-service-data-root"),
        archive_path: PathBuf::from("/tmp/drop-service-import.archive"),
        workspace_root: workspace_root.clone(),
    }));
    let import_service = DataArchiveService::new(
        import_maintenance,
        import_jobs,
        tokio::runtime::Handle::current(),
        import_executor.clone(),
        import_files.clone(),
        TestReconciler::unused(),
    );

    let _import_job_id = import_service
        .start_import(Path::new("/tmp/source-drop-service.archive"), true)
        .expect("start import");
    tokio::time::timeout(Duration::from_secs(5), import_started_rx)
        .await
        .expect("import executor must enter blocking execution")
        .expect("import started signal");
    assert!(
        import_executor
            .lock_held_on_entry
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert!(import_hook.lock.try_read().is_err());
    assert_eq!(
        import_jobs_weak.strong_count(),
        1,
        "spawned import task must not hold a strong Arc<DataArchiveJobRegistry>"
    );

    drop(import_service);
    assert!(
        import_jobs_weak.upgrade().is_none(),
        "dropping DataArchiveService must immediately drop DataArchiveJobRegistry for import"
    );
    import_release_tx
        .send(())
        .expect("release import executor after service drop");

    let import_cancelled = tokio::time::timeout(Duration::from_secs(5), import_finished_rx)
        .await
        .expect("import executor must unblock promptly after service drop")
        .expect("import finished signal");
    assert!(
        import_cancelled,
        "dropping DataArchiveService must flip is_cancelled() to true for import"
    );
    let _import_lock_guard = tokio::time::timeout(Duration::from_secs(5), import_hook.lock.read())
        .await
        .expect("maintenance lock must be released promptly after import cancel");
    drop(_import_lock_guard);
    tokio::time::timeout(
        Duration::from_secs(5),
        import_files.cleanup_finished.notified(),
    )
    .await
    .expect("import workspace cleanup must still finish cleanly after registry drop");
    assert_eq!(
        *import_files.cleaned_directories.lock().unwrap(),
        vec![workspace_root]
    );
}

#[tokio::test]
async fn discard_export_job_cancels_running_disposes_unclaimed_preserves_in_flight_and_rejects_import()
 {
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let unrelated_path = PathBuf::from("/tmp/unrelated-completed-export.zip");
    let unrelated_job = Arc::new(DataArchiveJobHandle::new_export(
        "unrelated-export",
        unrelated_path.clone(),
    ));
    assert_eq!(
        unrelated_job
            .try_complete_export("unrelated.zip".to_string(), unrelated_path.clone())
            .expect("complete unrelated export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("unrelated-export", unrelated_job)
        .expect("insert unrelated export");

    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let running_path = PathBuf::from("/tmp/running-discard-export.zip");
    let files = Arc::new(UserBackupFiles {
        target_output_path: running_path.clone(),
        file_name: "running-discard.zip".to_string(),
        observed_protected_paths: Mutex::new(Vec::new()),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (executor, started_rx, release_tx, finished_rx) =
        DeterministicCancelWaitExecutor::new(hook.lock.clone());
    let executor = Arc::new(executor);
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    );

    // 1. Discarding a RUNNING export job cancels it, releases maintenance lock & protected path,
    //    and leaves unrelated export files untouched.
    let running_job_id = service
        .start_user_backup_export("alice".to_string(), false)
        .expect("start running user backup export");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("running export should enter executor")
        .expect("started signal");
    assert!(hook.lock.try_read().is_err());
    let protected_while_running = jobs.protected_export_artifact_paths().unwrap();
    assert!(protected_while_running.contains(&running_path));
    assert!(protected_while_running.contains(&unrelated_path));

    service
        .discard_export_job(&running_job_id)
        .expect("discard running export");
    release_tx
        .send(())
        .expect("release running export executor after discard");

    let running_cancelled = tokio::time::timeout(Duration::from_secs(5), finished_rx)
        .await
        .expect("running export must exit after discard")
        .expect("finished signal");
    assert!(
        running_cancelled,
        "discard_export_job while running must flip is_cancelled() to true"
    );
    let _lock_guard = tokio::time::timeout(Duration::from_secs(5), hook.lock.read())
        .await
        .expect("maintenance lock must be released after discarding running export");
    drop(_lock_guard);

    let running_status =
        wait_for_job_state(&service, &running_job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(running_status.result.is_none());
    assert!(
        files.cleaned_exports.lock().unwrap().is_empty(),
        "running discard must not call cleanup_export on unrelated files"
    );
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![unrelated_path.clone()]
    );

    // 2. Discarding a COMPLETED + AVAILABLE export atomically marks DISPOSED, cleans ONLY its
    //    own archive, drops it from protected paths, and makes it evictable.
    //    (Note: `running_job_id` is already 1 evictable cancelled job, so fill up to the cap.)
    for idx in 0..(MAX_RETAINED_TERMINAL_JOBS - 1) {
        let id = format!("older-evict-{idx:03}");
        let job = Arc::new(DataArchiveJobHandle::new(&id, DATA_ARCHIVE_KIND_IMPORT));
        job.mark_completed_import(vec!["alice".to_string()], "alice".to_string())
            .expect("complete import");
        jobs.insert(&id, job).expect("insert evictable job");
    }
    let completed_path = PathBuf::from("/tmp/completed-discard-export.zip");
    let completed_job = Arc::new(DataArchiveJobHandle::new_export(
        "completed-discard",
        completed_path.clone(),
    ));
    assert_eq!(
        completed_job
            .try_complete_export("completed-discard.zip".to_string(), completed_path.clone())
            .expect("complete export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("completed-discard", completed_job)
        .expect("insert completed export");

    assert!(
        service.get_status(&running_job_id).is_ok(),
        "oldest evictable job should remain before completed export becomes evictable"
    );
    let protected_before_discard = jobs.protected_export_artifact_paths().unwrap();
    assert!(protected_before_discard.contains(&completed_path));
    assert!(protected_before_discard.contains(&unrelated_path));

    service
        .discard_export_job("completed-discard")
        .expect("discard completed export");

    let discarded_status = service
        .get_status("completed-discard")
        .expect("just-disposed export stays retained with newest seq");
    assert_eq!(discarded_status.state, DATA_ARCHIVE_STATE_COMPLETED);
    assert_eq!(
        discarded_status
            .result
            .as_ref()
            .and_then(|r| r.artifact_state.as_deref()),
        Some(DATA_ARCHIVE_ARTIFACT_DISPOSED)
    );
    assert_eq!(
        *files.cleaned_exports.lock().unwrap(),
        vec![completed_path],
        "discard_export_job must clean ONLY the discarded job's archive"
    );
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![unrelated_path.clone()],
        "discarded completed export must leave protected paths without affecting other exports"
    );
    assert!(service.claim_export_artifact("completed-discard").is_err());
    assert!(
        matches!(
            service.get_status(&running_job_id),
            Err(DomainError::NotFound(_))
        ),
        "discard_export_job must make the disposed export evictable and prune oldest terminal job"
    );

    // Repeating discard on an already-disposed export is an idempotent no-op.
    service
        .discard_export_job("completed-discard")
        .expect("idempotent discard on disposed export");
    assert_eq!(files.cleaned_exports.lock().unwrap().len(), 1);

    // Filling `MAX_RETAINED_TERMINAL_JOBS` newer evictable jobs must evict `completed-discard`
    // while keeping `unrelated-export` (still AVAILABLE) protected and retained.
    for idx in 0..MAX_RETAINED_TERMINAL_JOBS {
        let id = format!("newer-evict-{idx:03}");
        let job = Arc::new(DataArchiveJobHandle::new_export(
            &id,
            PathBuf::from(format!("/tmp/newer-failed-{idx}.zip")),
        ));
        job.mark_failed("failed").expect("mark failed");
        jobs.insert(&id, job).expect("insert newer failed job");
    }
    assert!(
        matches!(
            service.get_status("completed-discard"),
            Err(DomainError::NotFound(_))
        ),
        "disposed export job must be evictable by prune_evictable_terminal_jobs()"
    );
    assert!(service.get_status("unrelated-export").is_ok());

    // 3. Discarding while delivery is ALREADY in flight (`claim_export_artifact` already claimed
    //    the path) must NOT call `cleanup_export`, must NOT flip to DISPOSED, and must NOT drop
    //    protection until `finish_export_delivery` completes.
    let claimed = service
        .claim_export_artifact("unrelated-export")
        .expect("claim unrelated export for in-flight delivery");
    assert_eq!(claimed.archive_path, unrelated_path);
    files.cleaned_exports.lock().unwrap().clear();

    service
        .discard_export_job("unrelated-export")
        .expect("discard during in-flight delivery is a safe no-op");
    assert!(
        files.cleaned_exports.lock().unwrap().is_empty(),
        "discard_export_job must not clean up an already-claimed in-flight delivery"
    );
    assert_eq!(
        service
            .get_status("unrelated-export")
            .expect("in-flight export remains available")
            .result
            .as_ref()
            .and_then(|r| r.artifact_state.as_deref()),
        Some(DATA_ARCHIVE_ARTIFACT_AVAILABLE)
    );
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![unrelated_path]
    );
    service
        .finish_export_delivery("unrelated-export")
        .expect("finish in-flight delivery");
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());

    // 4. Rejects non-export (import) jobs without mutating them, and returns NotFound for unknown IDs.
    let import_job = Arc::new(DataArchiveJobHandle::new(
        "import-job",
        DATA_ARCHIVE_KIND_IMPORT,
    ));
    import_job
        .mark_running("extracting", "Importing")
        .expect("mark import running");
    jobs.insert("import-job", import_job.clone())
        .expect("insert import job");

    let non_export_err = service
        .discard_export_job("import-job")
        .expect_err("discard_export_job must reject import jobs");
    assert!(
        matches!(
            non_export_err,
            DomainError::InvalidData(ref msg) if msg.contains("Job is not an export job: import-job")
        ),
        "unexpected error for import job: {non_export_err:?}"
    );
    assert!(!import_job.is_cancel_requested());
    assert_eq!(
        service.get_status("import-job").unwrap().state,
        DATA_ARCHIVE_STATE_RUNNING
    );
    assert!(matches!(
        service.discard_export_job("missing-export-job"),
        Err(DomainError::NotFound(_))
    ));
}

#[tokio::test]
async fn discard_export_job_propagates_non_not_found_cleanup_errors_and_ignores_not_found() {
    struct CleanupResultGateway {
        fail_path: PathBuf,
        missing_path: PathBuf,
        cleaned_exports: Mutex<Vec<PathBuf>>,
    }

    #[async_trait]
    impl DataArchiveFileGateway for CleanupResultGateway {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            unreachable!()
        }

        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_export_archive(
            &self,
            _job_id: &str,
            _protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_user_backup_archive(
            &self,
            _handle: &str,
            _include_secrets: bool,
            _protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            unreachable!()
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
            self.cleaned_exports
                .lock()
                .unwrap()
                .push(archive_path.to_path_buf());
            if archive_path == self.fail_path {
                return Err(DomainError::InternalError(
                    "permission denied removing archive".to_string(),
                ));
            }
            if archive_path == self.missing_path {
                return Err(DomainError::NotFound(
                    "Export archive file not found".to_string(),
                ));
            }
            Ok(())
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let fail_path = PathBuf::from("/tmp/locked-discard-export.zip");
    let missing_path = PathBuf::from("/tmp/already-missing-discard-export.zip");
    let files = Arc::new(CleanupResultGateway {
        fail_path: fail_path.clone(),
        missing_path: missing_path.clone(),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (executor, _started_rx, _release_tx, _finished_rx) =
        DeterministicCancelWaitExecutor::new(hook.lock.clone());
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(executor),
        files.clone(),
        Arc::new(RecordingReconciler::default()),
    );

    // Fill registry to the evictable terminal cap so we also prove pruning still executes even
    // when physical file deletion returns an error.
    for idx in 0..MAX_RETAINED_TERMINAL_JOBS {
        let id = format!("cap-terminal-{idx:03}");
        let job = Arc::new(DataArchiveJobHandle::new(&id, DATA_ARCHIVE_KIND_IMPORT));
        job.mark_completed_import(vec!["alice".to_string()], "alice".to_string())
            .expect("complete cap job");
        jobs.insert(&id, job).expect("insert cap job");
    }

    let failing_job = Arc::new(DataArchiveJobHandle::new_export(
        "failing-cleanup",
        fail_path.clone(),
    ));
    assert_eq!(
        failing_job
            .try_complete_export("locked.zip".to_string(), fail_path.clone())
            .expect("complete failing-cleanup job"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("failing-cleanup", failing_job)
        .expect("insert failing-cleanup job");

    let missing_job = Arc::new(DataArchiveJobHandle::new_export(
        "missing-cleanup",
        missing_path.clone(),
    ));
    assert_eq!(
        missing_job
            .try_complete_export("missing.zip".to_string(), missing_path.clone())
            .expect("complete missing-cleanup job"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("missing-cleanup", missing_job)
        .expect("insert missing-cleanup job");

    // 1. Non-NotFound physical cleanup failure MUST propagate (never silently return Ok), while
    //    still pruning the oldest evictable terminal job.
    let err = service
        .discard_export_job("failing-cleanup")
        .expect_err("non-NotFound cleanup failure must propagate");
    assert!(
        matches!(err, DomainError::InternalError(ref msg) if msg.contains("permission denied")),
        "expected InternalError propagation, got: {err:?}"
    );
    assert!(
        matches!(
            service.get_status("cap-terminal-000"),
            Err(DomainError::NotFound(_))
        ),
        "registry pruning must still execute when cleanup_export returns an error"
    );

    // 2. NotFound cleanup error is treated as idempotent success.
    service
        .discard_export_job("missing-cleanup")
        .expect("NotFound during discard cleanup must succeed idempotently");
    assert_eq!(
        *files.cleaned_exports.lock().unwrap(),
        vec![fail_path, missing_path]
    );
}

#[tokio::test]
async fn cancel_while_awaiting_prepare_archive_unblocks_immediately_without_running_executor() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tt_ports::database::PrimaryStorageMaintenance;

    struct BlockingPrepareHook {
        lock: Arc<tokio::sync::RwLock<()>>,
        entered_prepare: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl PrimaryStorageMaintenance for BlockingPrepareHook {
        async fn prepare_maintenance(
            &self,
            _close_connections: bool,
            _non_blocking: bool,
        ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
            if let Some(tx) = self.entered_prepare.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Ok(self.lock.clone().write_owned().await)
        }

        async fn prepare_sync_maintenance(
            &self,
            _receiving: bool,
        ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
            self.lock
                .clone()
                .try_write_owned()
                .map_err(|_| DomainError::InvalidData("storage busy".to_string()))
        }
    }

    struct CountingUnreachableExecutor {
        invocations: AtomicUsize,
    }

    impl DataArchiveExecutor for CountingUnreachableExecutor {
        fn import_full_data(
            &self,
            _request: ImportArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            Err(DataArchiveImportFailure::new(
                DomainError::InternalError("import executor must not run after cancel".to_string()),
                DataArchiveLocalMutationSummary::default(),
            ))
        }

        fn export_full_data(
            &self,
            _request: ExportArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveExportExecutionReport, DomainError> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            Err(DomainError::InternalError(
                "export executor must not run after cancel".to_string(),
            ))
        }

        fn export_user_backup(
            &self,
            _request: UserBackupArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<(), DomainError> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            Err(DomainError::InternalError(
                "user backup executor must not run after cancel".to_string(),
            ))
        }
    }

    // 1. Export job waiting inside `prepare_archive(false)` cancels immediately while another
    //    operation continuously holds the exclusive primary storage lock.
    let (export_entered_tx, export_entered_rx) = tokio::sync::oneshot::channel();
    let hook = Arc::new(BlockingPrepareHook {
        lock: Arc::new(tokio::sync::RwLock::new(())),
        entered_prepare: Mutex::new(Some(export_entered_tx)),
    });
    let held_primary_lock = hook.lock.clone().write_owned().await;

    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let export_output = PathBuf::from("/tmp/blocked-prepare-export.zip");
    let workspace_root = PathBuf::from("/tmp/blocked-prepare-import-workspace");
    let files = Arc::new(RecordingFiles {
        import_request: Mutex::new(Some(ImportArchiveExecutionRequest {
            data_root: PathBuf::from("/tmp/blocked-prepare-data-root"),
            archive_path: PathBuf::from("/tmp/blocked-prepare-import.archive"),
            workspace_root: workspace_root.clone(),
        })),
        export_request: Mutex::new(Some(ExportArchiveExecutionRequest {
            data_root: PathBuf::from("/tmp/blocked-prepare-data-root"),
            output_path: export_output,
            file_name: "blocked.zip".to_string(),
        })),
        ..RecordingFiles::default()
    });
    let executor = Arc::new(CountingUnreachableExecutor {
        invocations: AtomicUsize::new(0),
    });
    let service = DataArchiveService::new(
        maintenance.clone(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    );

    let export_job_id = service.start_export().expect("start blocked export");
    tokio::time::timeout(Duration::from_secs(5), export_entered_rx)
        .await
        .expect("export job must enter prepare_archive")
        .expect("entered_prepare signal");
    assert_eq!(executor.invocations.load(Ordering::SeqCst), 0);

    service
        .cancel(&export_job_id)
        .expect("cancel blocked export");

    let export_status =
        wait_for_job_state(&service, &export_job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(export_status.result.is_none());
    assert_eq!(
        executor.invocations.load(Ordering::SeqCst),
        0,
        "cancelled export waiting on prepare_archive must never invoke executor"
    );
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
    assert!(
        hook.lock.try_read().is_err(),
        "exclusive lock must still be held by Job 1 while Job 2 cancelled"
    );

    // 2. Import job waiting inside `prepare_archive(true)` also cancels immediately while the
    //    lock remains held, cleans up its staging workspace, and never invokes the executor.
    let (import_entered_tx, import_entered_rx) = tokio::sync::oneshot::channel();
    *hook.entered_prepare.lock().unwrap() = Some(import_entered_tx);
    let import_job_id = service
        .start_import(Path::new("/tmp/blocked-source.archive"), true)
        .expect("start blocked import");
    tokio::time::timeout(Duration::from_secs(5), import_entered_rx)
        .await
        .expect("import job must enter prepare_archive")
        .expect("import entered_prepare signal");

    service
        .cancel(&import_job_id)
        .expect("cancel blocked import");

    let import_status = wait_for_job_cleanup(
        &service,
        &files,
        &import_job_id,
        DATA_ARCHIVE_STATE_CANCELLED,
    )
    .await;
    assert!(import_status.result.is_none());
    assert_eq!(
        executor.invocations.load(Ordering::SeqCst),
        0,
        "cancelled import waiting on prepare_archive must never invoke executor"
    );
    assert_eq!(
        *files.cleaned_directories.lock().unwrap(),
        vec![workspace_root]
    );
    assert!(
        hook.lock.try_read().is_err(),
        "exclusive lock must still be held by Job 1 after import cancel"
    );

    // 3. Releasing Job 1's lock confirms cancelling `prepare_archive` unwound the coordinator's
    //    outer maintenance guard cleanly.
    drop(held_primary_lock);
    let fresh_guard = tokio::time::timeout(
        Duration::from_secs(5),
        maintenance.prepare_archive(false),
    )
    .await
    .expect("coordinator maintenance lock must not remain wedged after cancelled prepare_archive")
    .expect("acquire fresh archive guard");
    drop(fresh_guard);
}

#[tokio::test]
async fn late_cancel_cleanup_arbitrates_before_publishing_terminal_state_and_surfaces_cleanup_failure()
 {
    struct ControlledCleanupFiles {
        export_request: Mutex<Option<ExportArchiveExecutionRequest>>,
        cleanup_started: Mutex<Option<tokio::sync::oneshot::Sender<PathBuf>>>,
        cleanup_release: Mutex<Option<std::sync::mpsc::Receiver<Result<(), DomainError>>>>,
        cleaned_exports: Mutex<Vec<PathBuf>>,
    }

    #[async_trait]
    impl DataArchiveFileGateway for ControlledCleanupFiles {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            unreachable!()
        }

        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_export_archive(
            &self,
            _job_id: &str,
            _protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            self.export_request
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| DomainError::InternalError("missing export request".to_string()))
        }

        fn prepare_user_backup_archive(
            &self,
            _handle: &str,
            _include_secrets: bool,
            _protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            unreachable!()
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
            self.cleaned_exports
                .lock()
                .unwrap()
                .push(archive_path.to_path_buf());
            if let Some(tx) = self.cleanup_started.lock().unwrap().take() {
                let _ = tx.send(archive_path.to_path_buf());
            }
            if let Some(rx) = self.cleanup_release.lock().unwrap().take() {
                return rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("test must release controlled cleanup_export");
            }
            Ok(())
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let unrelated_path = PathBuf::from("/tmp/unrelated-claimed-export.zip");
    let unrelated_job = Arc::new(DataArchiveJobHandle::new_export(
        "unrelated-claimed",
        unrelated_path.clone(),
    ));
    assert_eq!(
        unrelated_job
            .try_complete_export("unrelated.zip".to_string(), unrelated_path.clone())
            .expect("complete unrelated export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("unrelated-claimed", unrelated_job)
        .expect("insert unrelated export");

    // 1. Non-NotFound cleanup error during late-cancel arbitration:
    //    - Job stays RUNNING (`stage == "cancelling"`) with archive protected while cleanup runs.
    //    - When `cleanup_export` returns an error, job transitions to FAILED (NOT CANCELLED)
    //      with diagnostic context naming both the archive path and underlying error.
    let fail_output = PathBuf::from("/tmp/late-cancel-cleanup-fail.zip");
    let (cleanup_started_tx, cleanup_started_rx) = tokio::sync::oneshot::channel();
    let (cleanup_release_tx, cleanup_release_rx) = std::sync::mpsc::channel();
    let files = Arc::new(ControlledCleanupFiles {
        export_request: Mutex::new(Some(ExportArchiveExecutionRequest {
            data_root: PathBuf::from("/tmp/data-root"),
            output_path: fail_output.clone(),
            file_name: "late-cancel-fail.zip".to_string(),
        })),
        cleanup_started: Mutex::new(Some(cleanup_started_tx)),
        cleanup_release: Mutex::new(Some(cleanup_release_rx)),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(LateCancelExportExecutor {
            started: Mutex::new(Some(started_tx)),
            release: Mutex::new(Some(release_rx)),
        }),
        files.clone(),
        TestReconciler::unused(),
    );

    let claimed_unrelated = service
        .claim_export_artifact("unrelated-claimed")
        .expect("claim unrelated export");
    assert_eq!(claimed_unrelated.archive_path, unrelated_path);

    let fail_job_id = service
        .start_export()
        .expect("start late-cancel fail export");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("export executor should start")
        .expect("started signal");

    service
        .cancel(&fail_job_id)
        .expect("request late cancel before executor completes");
    release_tx
        .send(())
        .expect("release executor to hit try_complete_export");

    let cleaning_path = tokio::time::timeout(Duration::from_secs(5), cleanup_started_rx)
        .await
        .expect("late-cancel cleanup_export must start")
        .expect("cleanup started path");
    assert_eq!(cleaning_path, fail_output);

    // Before `cleanup_export` finishes, pollers MUST NOT observe a terminal state and the path
    // MUST remain protected from stale-export sweeps.
    let in_progress = service
        .get_status(&fail_job_id)
        .expect("status while cleaning");
    assert_eq!(in_progress.state, DATA_ARCHIVE_STATE_RUNNING);
    assert_eq!(in_progress.stage, "cancelling");
    assert!(in_progress.result.is_none());
    assert!(service.claim_export_artifact(&fail_job_id).is_err());
    let protected_during_cleanup = jobs.protected_export_artifact_paths().unwrap();
    assert!(protected_during_cleanup.contains(&fail_output));
    assert!(protected_during_cleanup.contains(&unrelated_path));

    // Re-discarding while late-cancel cleanup is already running must not trigger a duplicate delete.
    service
        .discard_export_job(&fail_job_id)
        .expect("discard during late-cancel cleanup is a safe no-op");
    assert_eq!(files.cleaned_exports.lock().unwrap().len(), 1);

    cleanup_release_tx
        .send(Err(DomainError::InternalError(
            "permission denied removing cancelled zip".to_string(),
        )))
        .expect("deliver cleanup failure");

    let failed_status = wait_for_job_state(&service, &fail_job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert!(failed_status.result.is_none());
    let error_msg = failed_status
        .error
        .as_deref()
        .expect("failed late-cancel cleanup must record diagnostic error");
    assert!(
        error_msg.contains(&fail_output.display().to_string()),
        "error message must name archive path: {error_msg}"
    );
    assert!(
        error_msg.contains("permission denied removing cancelled zip"),
        "error message must include cleanup cause: {error_msg}"
    );
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![unrelated_path.clone()],
        "failed late-cancel export must release its own protection while keeping unrelated claimed export protected"
    );

    // 2. `NotFound` during late-cancel cleanup transitions cleanly to CANCELLED.
    let not_found_output = PathBuf::from("/tmp/late-cancel-cleanup-missing.zip");
    let (nf_cleanup_started_tx, nf_cleanup_started_rx) = tokio::sync::oneshot::channel();
    let (nf_cleanup_release_tx, nf_cleanup_release_rx) = std::sync::mpsc::channel();
    let nf_files = Arc::new(ControlledCleanupFiles {
        export_request: Mutex::new(Some(ExportArchiveExecutionRequest {
            data_root: PathBuf::from("/tmp/data-root"),
            output_path: not_found_output.clone(),
            file_name: "late-cancel-missing.zip".to_string(),
        })),
        cleanup_started: Mutex::new(Some(nf_cleanup_started_tx)),
        cleanup_release: Mutex::new(Some(nf_cleanup_release_rx)),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (nf_started_tx, nf_started_rx) = tokio::sync::oneshot::channel();
    let (nf_release_tx, nf_release_rx) = std::sync::mpsc::channel();
    let nf_service = DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(LateCancelExportExecutor {
            started: Mutex::new(Some(nf_started_tx)),
            release: Mutex::new(Some(nf_release_rx)),
        }),
        nf_files,
        TestReconciler::unused(),
    );

    let nf_job_id = nf_service
        .start_export()
        .expect("start late-cancel missing export");
    tokio::time::timeout(Duration::from_secs(5), nf_started_rx)
        .await
        .expect("nf export executor should start")
        .expect("nf started signal");
    nf_service.cancel(&nf_job_id).expect("cancel nf export");
    nf_release_tx.send(()).expect("release nf executor");

    let nf_cleaning_path = tokio::time::timeout(Duration::from_secs(5), nf_cleanup_started_rx)
        .await
        .expect("nf late-cancel cleanup must start")
        .expect("nf cleanup path");
    assert_eq!(nf_cleaning_path, not_found_output);
    nf_cleanup_release_tx
        .send(Err(DomainError::NotFound(
            "Export archive already gone".to_string(),
        )))
        .expect("deliver NotFound cleanup result");

    let cancelled_status =
        wait_for_job_state(&nf_service, &nf_job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(cancelled_status.result.is_none());
    assert!(cancelled_status.error.is_none());
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![unrelated_path]
    );
}

#[tokio::test]
async fn shutdown_discard_exports_cancels_running_and_synchronously_deletes_unclaimed_without_touching_claimed()
 {
    use std::sync::mpsc;

    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let running_path = PathBuf::from("/tmp/shutdown-running-export.zip");
    let unclaimed_path = PathBuf::from("/tmp/shutdown-unclaimed-export.zip");
    let claimed_path = PathBuf::from("/tmp/shutdown-claimed-export.zip");

    let files = Arc::new(RecordingFiles::with_export(ExportArchiveExecutionRequest {
        data_root: PathBuf::from("/tmp/shutdown-data-root"),
        output_path: running_path.clone(),
        file_name: "shutdown-running.zip".to_string(),
    }));
    let (executor, started_rx, release_tx) = BlockingCancelExecutor::for_export();
    let executor = Arc::new(executor);
    let service = Arc::new(DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    ));

    // (a) Active RUNNING export holding the maintenance lock inside the executor.
    let running_job_id = service.start_export().expect("start running export");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("running export must enter executor")
        .expect("running export started signal");
    assert!(
        hook.lock.try_read().is_err(),
        "running export must hold maintenance lock before shutdown"
    );

    // (b) Unclaimed COMPLETED + AVAILABLE export job.
    let unclaimed_job_id = "shutdown-unclaimed-job";
    let unclaimed_job = Arc::new(DataArchiveJobHandle::new_export(
        unclaimed_job_id,
        unclaimed_path.clone(),
    ));
    assert_eq!(
        unclaimed_job
            .try_complete_export("unclaimed.zip".to_string(), unclaimed_path.clone())
            .expect("complete unclaimed export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert(unclaimed_job_id, unclaimed_job)
        .expect("insert unclaimed export");

    // (c) In-flight claimed export job (`claim_export_artifact` already called).
    let claimed_job_id = "shutdown-claimed-job";
    let claimed_job = Arc::new(DataArchiveJobHandle::new_export(
        claimed_job_id,
        claimed_path.clone(),
    ));
    assert_eq!(
        claimed_job
            .try_complete_export("claimed.zip".to_string(), claimed_path.clone())
            .expect("complete claimed export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert(claimed_job_id, claimed_job)
        .expect("insert claimed export");
    let claimed_artifact = service
        .claim_export_artifact(claimed_job_id)
        .expect("claim in-flight export");
    assert_eq!(claimed_artifact.archive_path, claimed_path);

    // (d) Active import job (must be completely untouched by export shutdown cleanup).
    let import_job_id = "shutdown-active-import-job";
    let import_job = Arc::new(DataArchiveJobHandle::new(
        import_job_id,
        DATA_ARCHIVE_KIND_IMPORT,
    ));
    import_job
        .mark_running("importing", "Importing archive")
        .expect("mark import running");
    jobs.insert(import_job_id, import_job.clone())
        .expect("insert active import");

    // Execute production `shutdown_discard_exports()` on a background thread so we can observe
    // its deterministic `wait_all()` entry while the running export executor is still unwinding.
    let (wait_entered_tx, wait_entered_rx) = mpsc::channel();
    let (shutdown_done_tx, shutdown_done_rx) = mpsc::channel();
    let _wait_hook = service.set_shutdown_wait_hook(move || {
        let _ = wait_entered_tx.send(());
    });
    let shutdown_service = Arc::clone(&service);
    let shutdown_thread = std::thread::spawn(move || {
        shutdown_service.shutdown_discard_exports();
        let _ = shutdown_done_tx.send(());
    });
    wait_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown_discard_exports must enter wait_all for the running export");

    // Immediate post-conditions as soon as shutdown enters `wait_all()`:
    let running_handle = jobs.get(&running_job_id).expect("running export handle");
    assert!(
        running_handle.is_cancel_requested(),
        "running export must be marked cancelled before waiting"
    );
    assert_eq!(
        *files.cleaned_exports.lock().expect("cleaned exports"),
        vec![unclaimed_path.clone()],
        "unclaimed completed export must be synchronously passed to cleanup_export before waiting"
    );
    assert_eq!(
        service
            .get_status(unclaimed_job_id)
            .expect("unclaimed status")
            .result
            .and_then(|r| r.artifact_state),
        Some(DATA_ARCHIVE_ARTIFACT_DISPOSED.to_string())
    );
    assert!(service.claim_export_artifact(unclaimed_job_id).is_err());

    let protected_immediately = jobs
        .protected_export_artifact_paths()
        .expect("protected paths");
    assert!(
        !protected_immediately.contains(&unclaimed_path),
        "unclaimed export must be removed from protected paths immediately"
    );
    assert!(
        protected_immediately.contains(&claimed_path),
        "claimed in-flight export must remain protected until finish_export_delivery"
    );
    assert_eq!(
        service
            .get_status(claimed_job_id)
            .expect("claimed status")
            .result
            .and_then(|r| r.artifact_state),
        Some(DATA_ARCHIVE_ARTIFACT_AVAILABLE.to_string())
    );

    assert!(
        !import_job.is_cancel_requested(),
        "active import job must not be cancelled by shutdown_discard_exports"
    );
    assert_eq!(
        service
            .get_status(import_job_id)
            .expect("import status")
            .state,
        DATA_ARCHIVE_STATE_RUNNING
    );
    assert!(
        matches!(shutdown_done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "shutdown_discard_exports must wait for the running export to unwind before returning"
    );

    // Release running export executor -> shutdown returns only after unwind and lock release.
    release_tx
        .send(())
        .expect("release running export executor");
    shutdown_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown_discard_exports must unblock once running export finishes unwinding");
    shutdown_thread.join().expect("join shutdown thread");
    drop(_wait_hook);

    assert!(
        executor
            .observed_cancelled
            .load(std::sync::atomic::Ordering::Acquire),
        "running export must observe cancellation"
    );
    assert!(
        hook.lock.try_read().is_ok(),
        "maintenance lock must already be free when shutdown_discard_exports returns"
    );

    wait_for_job_state(&service, &running_job_id, DATA_ARCHIVE_STATE_CANCELLED).await;

    // Calling a second time directly (simulating WindowEvent::Destroyed -> RunEvent::Exit)
    // returns immediately as an idempotent no-op.
    service.shutdown_discard_exports();
    assert_eq!(
        *files.cleaned_exports.lock().expect("cleaned exports"),
        vec![unclaimed_path],
        "second shutdown_discard_exports must not double-delete"
    );
    assert!(!import_job.is_cancel_requested());

    assert_eq!(
        jobs.protected_export_artifact_paths()
            .expect("protected paths after running cancel"),
        vec![claimed_path],
        "only the claimed in-flight export should remain protected"
    );

    service
        .finish_export_delivery(claimed_job_id)
        .expect("finish claimed delivery");
    assert!(
        jobs.protected_export_artifact_paths()
            .expect("protected paths after finish_export_delivery")
            .is_empty()
    );
}

#[tokio::test]
async fn shutdown_discard_exports_waits_for_in_flight_background_reload_cleanup_without_touching_claimed()
 {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    struct BlockingReloadCleanupGateway {
        blocked_path: PathBuf,
        started_tx: Mutex<Option<mpsc::Sender<PathBuf>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        deleted: Arc<AtomicBool>,
        cleaned_exports: Mutex<Vec<PathBuf>>,
    }

    #[async_trait]
    impl DataArchiveFileGateway for BlockingReloadCleanupGateway {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            unreachable!()
        }

        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_export_archive(
            &self,
            _job_id: &str,
            _protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_user_backup_archive(
            &self,
            _handle: &str,
            _include_secrets: bool,
            _protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            unreachable!()
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
            self.cleaned_exports
                .lock()
                .unwrap()
                .push(archive_path.to_path_buf());
            if archive_path == self.blocked_path {
                if let Some(tx) = self.started_tx.lock().unwrap().take() {
                    let _ = tx.send(archive_path.to_path_buf());
                }
                if let Some(rx) = self.release_rx.lock().unwrap().take() {
                    rx.recv_timeout(Duration::from_secs(5))
                        .expect("test must release blocked background cleanup");
                }
                self.deleted.store(true, Ordering::Release);
            }
            Ok(())
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let reloaded_path = PathBuf::from("/tmp/reloaded-pending-cleanup.zip");
    let claimed_path = PathBuf::from("/tmp/claimed-delivery-intact.zip");
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let deleted = Arc::new(AtomicBool::new(false));
    let files = Arc::new(BlockingReloadCleanupGateway {
        blocked_path: reloaded_path.clone(),
        started_tx: Mutex::new(Some(started_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        deleted: deleted.clone(),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (executor, _started_rx, _release_tx, _finished_rx) =
        DeterministicCancelWaitExecutor::new(hook.lock.clone());
    let service = Arc::new(DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(executor),
        files.clone(),
        Arc::new(RecordingReconciler::default()),
    ));

    // Seed an unclaimed completed export (to be discarded by reload) and an already-claimed
    // in-flight delivery (must never be deleted by reload or shutdown).
    let reloaded_job = Arc::new(DataArchiveJobHandle::new_export(
        "reloaded-export",
        reloaded_path.clone(),
    ));
    assert_eq!(
        reloaded_job
            .try_complete_export("reloaded.zip".to_string(), reloaded_path.clone())
            .expect("complete reloaded export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("reloaded-export", reloaded_job)
        .expect("insert reloaded export");

    let claimed_job = Arc::new(DataArchiveJobHandle::new_export(
        "claimed-export",
        claimed_path.clone(),
    ));
    assert_eq!(
        claimed_job
            .try_complete_export("claimed.zip".to_string(), claimed_path.clone())
            .expect("complete claimed export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("claimed-export", claimed_job)
        .expect("insert claimed export");
    let claimed_artifact = service
        .claim_export_artifact("claimed-export")
        .expect("claim in-flight delivery");
    assert_eq!(claimed_artifact.archive_path, claimed_path);

    // 1. Page reload hands off physical deletion to background blocking pool.
    let bg_handle = service
        .discard_export_job_nonblocking("reloaded-export")
        .expect("nonblocking reload discard")
        .expect("must schedule background cleanup");
    assert_eq!(
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background cleanup must enter gateway"),
        reloaded_path
    );
    assert!(
        !deleted.load(Ordering::Acquire),
        "physical deletion is still blocked in background"
    );

    // 2. Normal shutdown starts while background deletion is still blocked: it MUST wait and
    //    must NOT return before physical deletion finishes.
    let (wait_entered_tx, wait_entered_rx) = mpsc::channel();
    let (shutdown_done_tx, shutdown_done_rx) = mpsc::channel();
    let _wait_hook = service.set_shutdown_wait_hook(move || {
        let _ = wait_entered_tx.send(());
    });
    let shutdown_service = Arc::clone(&service);
    let shutdown_thread = std::thread::spawn(move || {
        shutdown_service.shutdown_discard_exports();
        let _ = shutdown_done_tx.send(());
    });
    wait_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown_discard_exports must enter Condvar::wait_while for unfinished cleanup");
    assert!(!deleted.load(Ordering::Acquire));
    assert!(
        matches!(shutdown_done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "shutdown_discard_exports must not return before in-flight background deletion finishes"
    );

    // 3. Release blocked deletion -> shutdown completes promptly only after deletion succeeded.
    release_tx
        .send(())
        .expect("release blocked background cleanup");
    shutdown_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown_discard_exports must unblock once background deletion completes");
    shutdown_thread.join().expect("join shutdown thread");
    drop(_wait_hook);
    bg_handle.await.expect("background cleanup handle");

    assert!(
        deleted.load(Ordering::Acquire),
        "physical deletion must be complete when shutdown_discard_exports returns"
    );
    assert_eq!(
        *files.cleaned_exports.lock().unwrap(),
        vec![reloaded_path],
        "cleanup_export must run once for reloaded export and never touch claimed delivery"
    );
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![claimed_path],
        "in-flight claimed delivery must remain protected until finish_export_delivery"
    );
    service
        .finish_export_delivery("claimed-export")
        .expect("finish claimed delivery");
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());

    // 4. Handoff window test: pause RIGHT AFTER `discard_export_or_cancel` takes the path and
    //    BEFORE `spawn_blocking` submits the background deletion. `shutdown_discard_exports()`
    //    must STILL wait (never returning early while the claimed path hasn't been deleted yet).
    let handoff_path = PathBuf::from("/tmp/reloaded-handoff-window.zip");
    let handoff_job = Arc::new(DataArchiveJobHandle::new_export(
        "handoff-export",
        handoff_path.clone(),
    ));
    assert_eq!(
        handoff_job
            .try_complete_export("handoff.zip".to_string(), handoff_path.clone())
            .expect("complete handoff export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("handoff-export", handoff_job)
        .expect("insert handoff export");
    files.cleaned_exports.lock().unwrap().clear();

    let (claimed_tx, claimed_rx) = mpsc::channel();
    let (allow_spawn_tx, allow_spawn_rx) = mpsc::channel();
    let reload_service = Arc::clone(&service);
    let reload_thread = std::thread::spawn(move || {
        reload_service
            .discard_export_job_nonblocking_with_hook("handoff-export", move || {
                let _ = claimed_tx.send(());
                allow_spawn_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("test must release paused handoff before spawn_blocking");
            })
            .expect("nonblocking discard with hook")
            .expect("must return cleanup join handle")
    });

    // Path is now claimed (`DISPOSED`), but `spawn_blocking` has NOT been called yet.
    claimed_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reload thread must reach post-claim pre-spawn pause");
    assert!(
        jobs.protected_export_artifact_paths().unwrap().is_empty(),
        "path was already taken from job before shutdown runs"
    );
    assert!(
        files.cleaned_exports.lock().unwrap().is_empty(),
        "background deletion has not even been submitted yet"
    );

    let (handoff_wait_entered_tx, handoff_wait_entered_rx) = mpsc::channel();
    let (handoff_shutdown_done_tx, handoff_shutdown_done_rx) = mpsc::channel();
    let _handoff_wait_hook = service.set_shutdown_wait_hook(move || {
        let _ = handoff_wait_entered_tx.send(());
    });
    let handoff_shutdown_service = Arc::clone(&service);
    let handoff_shutdown_thread = std::thread::spawn(move || {
        handoff_shutdown_service.shutdown_discard_exports();
        let _ = handoff_shutdown_done_tx.send(());
    });
    handoff_wait_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect(
            "shutdown_discard_exports must enter Condvar::wait_while during pre-spawn handoff window",
        );
    assert!(
        files.cleaned_exports.lock().unwrap().is_empty(),
        "background deletion has still not run while handoff is paused"
    );
    assert!(
        matches!(
            handoff_shutdown_done_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ),
        "shutdown_discard_exports must wait even when reload is paused between claim and spawn_blocking"
    );

    // Release reload thread -> `spawn_blocking` runs `cleanup_export` -> shutdown unblocks only after.
    allow_spawn_tx
        .send(())
        .expect("release paused reload handoff");
    handoff_shutdown_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown_discard_exports must unblock once handoff deletion finishes");
    handoff_shutdown_thread
        .join()
        .expect("join handoff shutdown thread");
    drop(_handoff_wait_hook);
    let handoff_bg_handle = reload_thread.join().expect("join reload thread");
    handoff_bg_handle.await.expect("handoff cleanup handle");
    assert_eq!(
        *files.cleaned_exports.lock().unwrap(),
        vec![handoff_path],
        "handoff path must be physically deleted before shutdown_discard_exports returns"
    );
}

#[tokio::test]
async fn shutdown_discard_exports_waits_for_in_flight_explicit_discard_export_job_and_propagates_errors()
 {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    struct BlockingExplicitDiscardGateway {
        started_tx: Mutex<Option<mpsc::Sender<PathBuf>>>,
        release_rx: Mutex<Option<mpsc::Receiver<Result<(), DomainError>>>>,
        finished: Arc<AtomicBool>,
        cleaned_exports: Mutex<Vec<PathBuf>>,
    }

    #[async_trait]
    impl DataArchiveFileGateway for BlockingExplicitDiscardGateway {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            unreachable!()
        }

        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_export_archive(
            &self,
            _job_id: &str,
            _protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_user_backup_archive(
            &self,
            _handle: &str,
            _include_secrets: bool,
            _protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            unreachable!()
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
            self.cleaned_exports
                .lock()
                .unwrap()
                .push(archive_path.to_path_buf());
            if let Some(tx) = self.started_tx.lock().unwrap().take() {
                let _ = tx.send(archive_path.to_path_buf());
            }
            let result = if let Some(rx) = self.release_rx.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("test must release blocked explicit discard cleanup")
            } else {
                Ok(())
            };
            self.finished.store(true, Ordering::Release);
            result
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let finished = Arc::new(AtomicBool::new(false));
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let files = Arc::new(BlockingExplicitDiscardGateway {
        started_tx: Mutex::new(Some(started_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        finished: Arc::clone(&finished),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let service = Arc::new(DataArchiveService::new(
        test_storage_maintenance(),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(RecordingExecutor::default()),
        files.clone(),
        TestReconciler::unused(),
    ));

    // Seed an unrelated in-flight claimed delivery that must never be touched.
    let claimed_path = PathBuf::from("/tmp/explicit-discard-claimed-intact.zip");
    let claimed_job = Arc::new(DataArchiveJobHandle::new_export(
        "claimed-delivery",
        claimed_path.clone(),
    ));
    assert_eq!(
        claimed_job
            .try_complete_export("claimed.zip".to_string(), claimed_path.clone())
            .expect("complete claimed delivery"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("claimed-delivery", claimed_job)
        .expect("insert claimed delivery");
    let claimed_artifact = service
        .claim_export_artifact("claimed-delivery")
        .expect("claim delivery");
    assert_eq!(claimed_artifact.archive_path, claimed_path);

    // 1. Explicit `discard_export_job` blocked in `cleanup_export`: shutdown must wait until
    //    physical deletion completes while leaving the unrelated claimed delivery untouched.
    let ok_path = PathBuf::from("/tmp/explicit-discard-ok.zip");
    let ok_job = Arc::new(DataArchiveJobHandle::new_export(
        "explicit-discard-ok",
        ok_path.clone(),
    ));
    assert_eq!(
        ok_job
            .try_complete_export("ok.zip".to_string(), ok_path.clone())
            .expect("complete ok export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("explicit-discard-ok", ok_job)
        .expect("insert ok export");

    let discard_service = Arc::clone(&service);
    let discard_thread =
        std::thread::spawn(move || discard_service.discard_export_job("explicit-discard-ok"));
    assert_eq!(
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("explicit discard must enter cleanup_export"),
        ok_path
    );
    assert!(!finished.load(Ordering::Acquire));

    let (wait_entered_tx, wait_entered_rx) = mpsc::channel();
    let (shutdown_done_tx, shutdown_done_rx) = mpsc::channel();
    let _wait_hook = service.set_shutdown_wait_hook(move || {
        let _ = wait_entered_tx.send(());
    });
    let shutdown_service = Arc::clone(&service);
    let shutdown_thread = std::thread::spawn(move || {
        shutdown_service.shutdown_discard_exports();
        let _ = shutdown_done_tx.send(());
    });
    wait_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown must enter Condvar::wait_while for explicit discard_export_job");
    assert!(!finished.load(Ordering::Acquire));
    assert!(
        matches!(shutdown_done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "shutdown must not return while explicit discard_export_job is still deleting"
    );

    release_tx
        .send(Ok(()))
        .expect("release explicit discard cleanup");
    shutdown_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown must unblock once explicit discard deletion finishes");
    shutdown_thread.join().expect("join shutdown thread");
    drop(_wait_hook);
    discard_thread
        .join()
        .expect("join discard thread")
        .expect("explicit discard succeeds");
    assert!(finished.load(Ordering::Acquire));
    assert_eq!(*files.cleaned_exports.lock().unwrap(), vec![ok_path]);
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![claimed_path.clone()]
    );

    // 2. Non-NotFound error from blocked `discard_export_job` still propagates to the caller
    //    while `shutdown_discard_exports` still waits for the cleanup call to finish.
    let err_path = PathBuf::from("/tmp/explicit-discard-err.zip");
    let err_job = Arc::new(DataArchiveJobHandle::new_export(
        "explicit-discard-err",
        err_path.clone(),
    ));
    assert_eq!(
        err_job
            .try_complete_export("err.zip".to_string(), err_path.clone())
            .expect("complete err export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("explicit-discard-err", err_job)
        .expect("insert err export");

    finished.store(false, Ordering::Release);
    let (err_started_tx, err_started_rx) = mpsc::channel();
    let (err_release_tx, err_release_rx) = mpsc::channel();
    *files.started_tx.lock().unwrap() = Some(err_started_tx);
    *files.release_rx.lock().unwrap() = Some(err_release_rx);

    let err_discard_service = Arc::clone(&service);
    let err_discard_thread =
        std::thread::spawn(move || err_discard_service.discard_export_job("explicit-discard-err"));
    assert_eq!(
        err_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("failing explicit discard must enter cleanup_export"),
        err_path
    );
    assert!(!finished.load(Ordering::Acquire));

    let (err_wait_entered_tx, err_wait_entered_rx) = mpsc::channel();
    let (err_shutdown_done_tx, err_shutdown_done_rx) = mpsc::channel();
    let _err_wait_hook = service.set_shutdown_wait_hook(move || {
        let _ = err_wait_entered_tx.send(());
    });
    let err_shutdown_service = Arc::clone(&service);
    let err_shutdown_thread = std::thread::spawn(move || {
        err_shutdown_service.shutdown_discard_exports();
        let _ = err_shutdown_done_tx.send(());
    });
    err_wait_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown must enter Condvar::wait_while for failing explicit discard_export_job");
    assert!(!finished.load(Ordering::Acquire));
    assert!(
        matches!(
            err_shutdown_done_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ),
        "shutdown must wait until failing explicit discard cleanup returns"
    );

    err_release_tx
        .send(Err(DomainError::InternalError(
            "permission denied removing explicit discard archive".to_string(),
        )))
        .expect("deliver error to blocked explicit discard");
    err_shutdown_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown must unblock after failing explicit discard finishes");
    err_shutdown_thread
        .join()
        .expect("join error shutdown thread");
    drop(_err_wait_hook);
    let discard_err = err_discard_thread
        .join()
        .expect("join error discard thread")
        .expect_err("non-NotFound cleanup error must propagate to discard_export_job caller");
    assert!(
        matches!(
            discard_err,
            DomainError::InternalError(ref msg)
                if msg.contains("permission denied removing explicit discard archive")
        ),
        "unexpected discard error: {discard_err:?}"
    );
    assert!(finished.load(Ordering::Acquire));
    assert!(
        !files
            .cleaned_exports
            .lock()
            .unwrap()
            .contains(&claimed_path),
        "unrelated claimed delivery must never be cleaned up"
    );
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![claimed_path]
    );
    service
        .finish_export_delivery("claimed-delivery")
        .expect("finish claimed delivery");
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
}

#[tokio::test]
async fn shutdown_discard_exports_waits_for_in_flight_late_cancel_cleanup_without_touching_claimed()
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    struct BlockingLateCancelCleanupGateway {
        export_request: Mutex<Option<ExportArchiveExecutionRequest>>,
        cleanup_started: Mutex<Option<tokio::sync::oneshot::Sender<PathBuf>>>,
        cleanup_release: Mutex<Option<mpsc::Receiver<Result<(), DomainError>>>>,
        deleted: Arc<AtomicBool>,
        cleaned_exports: Mutex<Vec<PathBuf>>,
    }

    #[async_trait]
    impl DataArchiveFileGateway for BlockingLateCancelCleanupGateway {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            unreachable!()
        }

        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_export_archive(
            &self,
            _job_id: &str,
            _protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            self.export_request
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| DomainError::InternalError("missing export request".to_string()))
        }

        fn prepare_user_backup_archive(
            &self,
            _handle: &str,
            _include_secrets: bool,
            _protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            unreachable!()
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
            self.cleaned_exports
                .lock()
                .unwrap()
                .push(archive_path.to_path_buf());
            if let Some(tx) = self.cleanup_started.lock().unwrap().take() {
                let _ = tx.send(archive_path.to_path_buf());
            }
            let result = if let Some(rx) = self.cleanup_release.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("test must release blocked late-cancel cleanup")
            } else {
                Ok(())
            };
            self.deleted.store(true, Ordering::Release);
            result
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let export_path = PathBuf::from("/tmp/late-cancel-shutdown-wait.zip");
    let claimed_path = PathBuf::from("/tmp/late-cancel-shutdown-claimed.zip");
    let deleted = Arc::new(AtomicBool::new(false));
    let (cleanup_started_tx, cleanup_started_rx) = tokio::sync::oneshot::channel();
    let (cleanup_release_tx, cleanup_release_rx) = mpsc::channel();
    let files = Arc::new(BlockingLateCancelCleanupGateway {
        export_request: Mutex::new(Some(ExportArchiveExecutionRequest {
            data_root: PathBuf::from("/tmp/data-root"),
            output_path: export_path.clone(),
            file_name: "late-cancel-shutdown.zip".to_string(),
        })),
        cleanup_started: Mutex::new(Some(cleanup_started_tx)),
        cleanup_release: Mutex::new(Some(cleanup_release_rx)),
        deleted: Arc::clone(&deleted),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let service = Arc::new(DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(LateCancelExportExecutor {
            started: Mutex::new(Some(started_tx)),
            release: Mutex::new(Some(release_rx)),
        }),
        files.clone(),
        TestReconciler::unused(),
    ));

    // Seed an unrelated claimed delivery that must remain untouched.
    let claimed_job = Arc::new(DataArchiveJobHandle::new_export(
        "claimed-export",
        claimed_path.clone(),
    ));
    assert_eq!(
        claimed_job
            .try_complete_export("claimed.zip".to_string(), claimed_path.clone())
            .expect("complete claimed export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("claimed-export", claimed_job)
        .expect("insert claimed export");
    let claimed_artifact = service
        .claim_export_artifact("claimed-export")
        .expect("claim delivery");
    assert_eq!(claimed_artifact.archive_path, claimed_path);

    // Trigger late-cancel (`CancelledNeedsCleanup`) and pause inside `cleanup_export`.
    let job_id = service.start_export().expect("start late-cancel export");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("export executor must start")
        .expect("started signal");
    assert!(
        hook.lock.try_read().is_err(),
        "maintenance lock must be held during export execution"
    );

    service.cancel(&job_id).expect("request late cancel");
    release_tx
        .send(())
        .expect("release executor to hit try_complete_export");

    let cleaning_path = tokio::time::timeout(Duration::from_secs(5), cleanup_started_rx)
        .await
        .expect("late-cancel cleanup must enter gateway")
        .expect("cleanup path");
    assert_eq!(cleaning_path, export_path);
    assert!(
        hook.lock.try_read().is_ok(),
        "DB maintenance lock must be dropped before late-cancel physical cleanup runs"
    );
    let status_while_cleaning = service
        .get_status(&job_id)
        .expect("status while late-cancel cleaning");
    assert_eq!(status_while_cleaning.state, DATA_ARCHIVE_STATE_RUNNING);
    assert_eq!(status_while_cleaning.stage, "cancelling");
    assert!(!deleted.load(Ordering::Acquire));

    // Shutdown starts while late-cancel cleanup is blocked: must enter Condvar::wait_while
    // and remain blocked until physical deletion finishes.
    let (wait_entered_tx, wait_entered_rx) = mpsc::channel();
    let (shutdown_done_tx, shutdown_done_rx) = mpsc::channel();
    let _wait_hook = service.set_shutdown_wait_hook(move || {
        let _ = wait_entered_tx.send(());
    });
    let shutdown_service = Arc::clone(&service);
    let shutdown_thread = std::thread::spawn(move || {
        shutdown_service.shutdown_discard_exports();
        let _ = shutdown_done_tx.send(());
    });
    wait_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown must enter Condvar::wait_while for late-cancel cleanup");
    assert!(!deleted.load(Ordering::Acquire));
    assert!(
        matches!(shutdown_done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "shutdown must not return before late-cancel cleanup finishes"
    );

    cleanup_release_tx
        .send(Ok(()))
        .expect("release late-cancel cleanup");
    shutdown_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown must unblock once late-cancel cleanup completes");
    shutdown_thread.join().expect("join shutdown thread");
    drop(_wait_hook);

    assert!(deleted.load(Ordering::Acquire));
    let cancelled_status =
        wait_for_job_state(&service, &job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(cancelled_status.result.is_none());
    assert!(cancelled_status.error.is_none());
    assert_eq!(*files.cleaned_exports.lock().unwrap(), vec![export_path]);
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![claimed_path]
    );
    service
        .finish_export_delivery("claimed-export")
        .expect("finish claimed delivery");
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
}

#[tokio::test]
async fn shutdown_discard_exports_waits_for_post_write_pre_arbitration_handoff_and_deletes_completed_zip()
 {
    use std::sync::mpsc;

    struct RealDiskExportCleanupGateway {
        export_request: Mutex<Option<ExportArchiveExecutionRequest>>,
        cleaned_exports: Mutex<Vec<PathBuf>>,
    }

    #[async_trait]
    impl DataArchiveFileGateway for RealDiskExportCleanupGateway {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            unreachable!()
        }

        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_export_archive(
            &self,
            _job_id: &str,
            _protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            self.export_request
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| DomainError::InternalError("missing export request".to_string()))
        }

        fn prepare_user_backup_archive(
            &self,
            _handle: &str,
            _include_secrets: bool,
            _protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            unreachable!()
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
            self.cleaned_exports
                .lock()
                .unwrap()
                .push(archive_path.to_path_buf());
            match std::fs::remove_file(archive_path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(
                    DomainError::NotFound(format!("Archive not found: {}", archive_path.display())),
                ),
                Err(error) => Err(DomainError::InternalError(format!(
                    "Failed to remove archive {}: {error}",
                    archive_path.display()
                ))),
            }
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    struct PostWritePauseExecutor {
        written_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl DataArchiveExecutor for PostWritePauseExecutor {
        fn import_full_data(
            &self,
            _request: ImportArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
            unreachable!()
        }

        fn export_full_data(
            &self,
            request: ExportArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveExportExecutionReport, DomainError> {
            // Simulate a finished ZIP on disk after `PartialArchiveFileGuard::disarm()`, then
            // pause before returning `Ok(report)` to `try_complete_export`.
            std::fs::write(&request.output_path, b"PK\x03\x04completed-export-zip")
                .expect("write completed export archive to disk");
            if let Some(tx) = self.written_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("test must release post-write executor");
            }
            Ok(ArchiveExportExecutionReport {
                file_name: request.file_name,
                archive_path: request.output_path,
            })
        }

        fn export_user_backup(
            &self,
            _request: UserBackupArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    let temp = tempfile::tempdir().expect("create tempdir");
    let export_path = temp.path().join("post-write-handoff-export.zip");
    let claimed_path = temp.path().join("claimed-delivery-intact.zip");
    std::fs::write(&claimed_path, b"claimed-delivery-payload")
        .expect("write claimed delivery archive to disk");

    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let files = Arc::new(RealDiskExportCleanupGateway {
        export_request: Mutex::new(Some(ExportArchiveExecutionRequest {
            data_root: temp.path().to_path_buf(),
            output_path: export_path.clone(),
            file_name: "post-write-handoff.zip".to_string(),
        })),
        cleaned_exports: Mutex::new(Vec::new()),
    });
    let (written_tx, written_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let service = Arc::new(DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(PostWritePauseExecutor {
            written_tx: Mutex::new(Some(written_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        }),
        files.clone(),
        TestReconciler::unused(),
    ));

    // Seed an already-claimed delivery file on disk (must stay completely intact).
    let claimed_job = Arc::new(DataArchiveJobHandle::new_export(
        "claimed-disk-export",
        claimed_path.clone(),
    ));
    assert_eq!(
        claimed_job
            .try_complete_export("claimed.zip".to_string(), claimed_path.clone())
            .expect("complete claimed export"),
        ExportCompletionDecision::Completed
    );
    jobs.insert("claimed-disk-export", claimed_job)
        .expect("insert claimed export");
    let claimed_artifact = service
        .claim_export_artifact("claimed-disk-export")
        .expect("claim delivery");
    assert_eq!(claimed_artifact.archive_path, claimed_path);

    // 1. Start export and pause AFTER the completed ZIP is written to disk, BEFORE returning
    //    `Ok(report)` into `try_complete_export`.
    let job_id = service.start_export().expect("start post-write export");
    tokio::time::timeout(Duration::from_secs(5), written_rx)
        .await
        .expect("executor must finish writing archive to disk")
        .expect("written signal");
    assert!(export_path.is_file());
    assert!(hook.lock.try_read().is_err());

    // 2. Trigger production `shutdown_discard_exports()` while the executor is paused in the
    //    post-write pre-arbitration window. It must enter `wait_all()` and stay blocked.
    let (wait_entered_tx, wait_entered_rx) = mpsc::channel();
    let (shutdown_done_tx, shutdown_done_rx) = mpsc::channel();
    let _wait_hook = service.set_shutdown_wait_hook(move || {
        let _ = wait_entered_tx.send(());
    });
    let shutdown_service = Arc::clone(&service);
    let shutdown_thread = std::thread::spawn(move || {
        shutdown_service.shutdown_discard_exports();
        let _ = shutdown_done_tx.send(());
    });
    wait_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown_discard_exports must enter wait_all during post-write handoff");
    assert!(export_path.is_file());
    assert_eq!(
        service.get_status(&job_id).expect("status").state,
        DATA_ARCHIVE_STATE_RUNNING
    );
    assert!(
        matches!(shutdown_done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "shutdown_discard_exports must not return before post-write handoff deletes completed ZIP"
    );

    // 3. Release executor -> `try_complete_export` arbitrates `CancelledNeedsCleanup`, deletes
    //    the real ZIP on disk, marks CANCELLED, and ONLY THEN unblocks `shutdown_discard_exports`.
    release_tx.send(()).expect("release post-write executor");
    shutdown_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shutdown_discard_exports must unblock once post-write cleanup completes");
    shutdown_thread.join().expect("join shutdown thread");
    drop(_wait_hook);

    assert!(
        !export_path.exists(),
        "completed ZIP on disk must already be deleted when shutdown_discard_exports returns"
    );
    assert!(
        hook.lock.try_read().is_ok(),
        "maintenance lock must be free when shutdown_discard_exports returns"
    );
    assert_eq!(
        service.get_status(&job_id).expect("job status").state,
        DATA_ARCHIVE_STATE_CANCELLED
    );
    let cancelled_status =
        wait_for_job_state(&service, &job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(cancelled_status.result.is_none());
    assert!(cancelled_status.error.is_none());
    assert_eq!(*files.cleaned_exports.lock().unwrap(), vec![export_path]);
    assert_eq!(
        std::fs::read(&claimed_path).expect("claimed delivery file must stay intact on disk"),
        b"claimed-delivery-payload"
    );
    assert_eq!(
        jobs.protected_export_artifact_paths().unwrap(),
        vec![claimed_path]
    );
    service
        .finish_export_delivery("claimed-disk-export")
        .expect("finish claimed delivery");
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
}

#[tokio::test]
async fn start_export_and_user_backup_offload_preparation_support_cancel_during_prepare_and_propagate_prepare_errors()
 {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    type ExportPrepareOutcome = Result<ExportArchiveExecutionRequest, DomainError>;
    type BackupPrepareOutcome = Result<UserBackupArchiveTarget, DomainError>;

    #[derive(Default)]
    struct BlockingPrepareGateway {
        export_started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        export_release: Mutex<Option<mpsc::Receiver<ExportPrepareOutcome>>>,
        export_exited: Mutex<Option<mpsc::Sender<()>>>,
        backup_started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        backup_release: Mutex<Option<mpsc::Receiver<BackupPrepareOutcome>>>,
        backup_exited: Mutex<Option<mpsc::Sender<()>>>,
    }

    #[async_trait]
    impl DataArchiveFileGateway for BlockingPrepareGateway {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            unreachable!()
        }

        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_export_archive(
            &self,
            _job_id: &str,
            _protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            if let Some(tx) = self.export_started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let outcome = self
                .export_release
                .lock()
                .unwrap()
                .take()
                .expect("export prepare release receiver")
                .recv_timeout(Duration::from_secs(5))
                .expect("test must release prepare_export_archive");
            if let Some(tx) = self.export_exited.lock().unwrap().take() {
                let _ = tx.send(());
            }
            outcome
        }

        fn prepare_user_backup_archive(
            &self,
            _handle: &str,
            _include_secrets: bool,
            _protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            if let Some(tx) = self.backup_started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let outcome = self
                .backup_release
                .lock()
                .unwrap()
                .take()
                .expect("backup prepare release receiver")
                .recv_timeout(Duration::from_secs(5))
                .expect("test must release prepare_user_backup_archive");
            if let Some(tx) = self.backup_exited.lock().unwrap().take() {
                let _ = tx.send(());
            }
            outcome
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, _archive_path: &Path) -> Result<(), DomainError> {
            Ok(())
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    struct CountingUnusedExecutor {
        invocations: AtomicUsize,
    }

    impl DataArchiveExecutor for CountingUnusedExecutor {
        fn import_full_data(
            &self,
            _request: ImportArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            unreachable!()
        }

        fn export_full_data(
            &self,
            _request: ExportArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveExportExecutionReport, DomainError> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            Err(DomainError::InternalError(
                "export executor must not run when prepare is cancelled or fails".to_string(),
            ))
        }

        fn export_user_backup(
            &self,
            _request: UserBackupArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<(), DomainError> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            Err(DomainError::InternalError(
                "user backup executor must not run when prepare is cancelled or fails".to_string(),
            ))
        }
    }

    let hook = Arc::new(RecordingMaintenanceHook::new(false));
    let maintenance = Arc::new(
        crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator::with_primary_storage(
            hook.clone(),
        ),
    );
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let files = Arc::new(BlockingPrepareGateway::default());
    let executor = Arc::new(CountingUnusedExecutor {
        invocations: AtomicUsize::new(0),
    });
    let service = DataArchiveService::new(
        maintenance,
        jobs.clone(),
        tokio::runtime::Handle::current(),
        executor.clone(),
        files.clone(),
        TestReconciler::unused(),
    );

    // 1. `start_export()` returns `Ok(job_id)` immediately before `prepare_export_archive`
    //    unblocks; cancelling while blocked immediately marks CANCELLED and never acquires the
    //    maintenance lock or invokes the executor even after prepare returns.
    let (export_started_tx, export_started_rx) = tokio::sync::oneshot::channel();
    let (export_release_tx, export_release_rx) = mpsc::channel();
    let (export_exited_tx, export_exited_rx) = mpsc::channel();
    *files.export_started.lock().unwrap() = Some(export_started_tx);
    *files.export_release.lock().unwrap() = Some(export_release_rx);
    *files.export_exited.lock().unwrap() = Some(export_exited_tx);

    let export_job_id = service
        .start_export()
        .expect("start_export must return immediately while prepare_export_archive is blocked");
    tokio::time::timeout(Duration::from_secs(5), export_started_rx)
        .await
        .expect("prepare_export_archive must run on background worker")
        .expect("export prepare started");
    assert!(hook.calls.lock().unwrap().is_empty());
    assert_eq!(executor.invocations.load(Ordering::SeqCst), 0);

    service
        .cancel(&export_job_id)
        .expect("cancel export while prepare_export_archive is blocked");
    let export_status =
        wait_for_job_state(&service, &export_job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(export_status.result.is_none());

    export_release_tx
        .send(Ok(ExportArchiveExecutionRequest {
            data_root: PathBuf::from("/tmp/data-root"),
            output_path: PathBuf::from("/tmp/cancelled-during-prepare-export.zip"),
            file_name: "cancelled-prepare.zip".to_string(),
        }))
        .expect("release blocked prepare_export_archive");
    export_exited_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("prepare_export_archive blocking call must finish cleanly");
    assert!(hook.calls.lock().unwrap().is_empty());
    assert_eq!(executor.invocations.load(Ordering::SeqCst), 0);
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());

    // 2. `start_user_backup_export()` returns `Ok(job_id)` immediately before
    //    `prepare_user_backup_archive` unblocks; cancelling while blocked immediately marks
    //    CANCELLED and never acquires the maintenance lock or invokes the executor.
    let (backup_started_tx, backup_started_rx) = tokio::sync::oneshot::channel();
    let (backup_release_tx, backup_release_rx) = mpsc::channel();
    let (backup_exited_tx, backup_exited_rx) = mpsc::channel();
    *files.backup_started.lock().unwrap() = Some(backup_started_tx);
    *files.backup_release.lock().unwrap() = Some(backup_release_rx);
    *files.backup_exited.lock().unwrap() = Some(backup_exited_tx);

    let backup_job_id = service
        .start_user_backup_export("alice".to_string(), false)
        .expect("start_user_backup_export must return immediately while prepare is blocked");
    tokio::time::timeout(Duration::from_secs(5), backup_started_rx)
        .await
        .expect("prepare_user_backup_archive must run on background worker")
        .expect("backup prepare started");
    assert!(hook.calls.lock().unwrap().is_empty());
    assert_eq!(executor.invocations.load(Ordering::SeqCst), 0);

    service
        .cancel(&backup_job_id)
        .expect("cancel user backup while prepare_user_backup_archive is blocked");
    let backup_status =
        wait_for_job_state(&service, &backup_job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
    assert!(backup_status.result.is_none());

    backup_release_tx
        .send(Ok(UserBackupArchiveTarget {
            file_name: "alice-cancelled-prepare.zip".to_string(),
            request: UserBackupArchiveExecutionRequest {
                user_root: PathBuf::from("/tmp/user-root"),
                output_path: PathBuf::from("/tmp/cancelled-during-prepare-backup.zip"),
                include_secrets: false,
            },
        }))
        .expect("release blocked prepare_user_backup_archive");
    backup_exited_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("prepare_user_backup_archive blocking call must finish cleanly");
    assert!(hook.calls.lock().unwrap().is_empty());
    assert_eq!(executor.invocations.load(Ordering::SeqCst), 0);
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());

    // 3. Dropping `export_user_backup(...).await` while `prepare_user_backup_archive` is blocked
    //    cancels via `CancelJobOnDrop` and unregisters without touching maintenance lock/executor.
    let baseline_jobs = jobs.len();
    let (drop_started_tx, drop_started_rx) = tokio::sync::oneshot::channel();
    let (drop_release_tx, drop_release_rx) = mpsc::channel();
    let (drop_exited_tx, drop_exited_rx) = mpsc::channel();
    *files.backup_started.lock().unwrap() = Some(drop_started_tx);
    *files.backup_release.lock().unwrap() = Some(drop_release_rx);
    *files.backup_exited.lock().unwrap() = Some(drop_exited_tx);

    {
        let export_fut = service.export_user_backup("alice".to_string(), false);
        tokio::pin!(export_fut);
        tokio::select! {
            res = &mut export_fut => panic!("export_user_backup finished unexpectedly while prepare was blocked: {res:?}"),
            started = tokio::time::timeout(Duration::from_secs(5), drop_started_rx) => {
                started
                    .expect("prepare_user_backup_archive must start for export_user_backup")
                    .expect("drop prepare started signal");
            }
        }
        assert_eq!(jobs.len(), baseline_jobs + 1);
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while jobs.len() != baseline_jobs {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropped export_user_backup must cancel and unregister while prepare is blocked");

    drop_release_tx
        .send(Ok(UserBackupArchiveTarget {
            file_name: "alice-dropped-prepare.zip".to_string(),
            request: UserBackupArchiveExecutionRequest {
                user_root: PathBuf::from("/tmp/user-root"),
                output_path: PathBuf::from("/tmp/dropped-during-prepare-backup.zip"),
                include_secrets: false,
            },
        }))
        .expect("release dropped prepare_user_backup_archive");
    drop_exited_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("dropped prepare_user_backup_archive call must finish cleanly");
    assert!(hook.calls.lock().unwrap().is_empty());
    assert_eq!(executor.invocations.load(Ordering::SeqCst), 0);

    // 4. Failing `prepare_user_backup_archive` marks `start_user_backup_export` FAILED with the
    //    error message AND causes `export_user_backup(...).await` to return `Err(error)` directly.
    let (fail_release_tx, fail_release_rx) = mpsc::channel();
    fail_release_tx
        .send(Err(DomainError::NotFound(
            "User not found: ghost".to_string(),
        )))
        .expect("enqueue prepare failure");
    *files.backup_release.lock().unwrap() = Some(fail_release_rx);

    let fail_job_id = service
        .start_user_backup_export("ghost".to_string(), false)
        .expect("start_user_backup_export returns job_id even when background prepare will fail");
    let fail_status = wait_for_job_state(&service, &fail_job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert!(
        fail_status
            .error
            .as_deref()
            .is_some_and(|msg| msg.contains("User not found: ghost")),
        "expected prepare error message on failed job, got: {:?}",
        fail_status.error
    );

    let (compat_release_tx, compat_release_rx) = mpsc::channel();
    compat_release_tx
        .send(Err(DomainError::NotFound(
            "User not found: ghost-compat".to_string(),
        )))
        .expect("enqueue compat prepare failure");
    *files.backup_release.lock().unwrap() = Some(compat_release_rx);

    let compat_err = service
        .export_user_backup("ghost-compat".to_string(), false)
        .await
        .expect_err("export_user_backup must propagate prepare_user_backup_archive error");
    assert!(
        matches!(
            compat_err,
            DomainError::NotFound(ref msg) if msg.contains("User not found: ghost-compat")
        ),
        "unexpected compat error: {compat_err:?}"
    );
    assert!(hook.calls.lock().unwrap().is_empty());
    assert_eq!(executor.invocations.load(Ordering::SeqCst), 0);
    assert!(jobs.protected_export_artifact_paths().unwrap().is_empty());
}
