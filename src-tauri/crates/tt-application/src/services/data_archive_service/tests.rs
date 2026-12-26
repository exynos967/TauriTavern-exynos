use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::dto::data_archive_dto::{
    DATA_ARCHIVE_ARTIFACT_DISPOSED, DATA_ARCHIVE_KIND_EXPORT, DATA_ARCHIVE_STATE_CANCELLED,
    DATA_ARCHIVE_STATE_COMPLETED, DATA_ARCHIVE_STATE_FAILED, DATA_ARCHIVE_STATE_RUNNING,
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = service.get_status(job_id).expect("job status");
        if matches!(
            status.state.as_str(),
            DATA_ARCHIVE_STATE_COMPLETED | DATA_ARCHIVE_STATE_FAILED | DATA_ARCHIVE_STATE_CANCELLED
        ) {
            assert_eq!(status.state, expected_state);
            return status;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job {job_id} did not reach terminal state {expected_state}, last status: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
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
    job.mark_completed_export("tauritavern-data.zip".to_string(), archive_path.clone())
        .expect("mark completed export");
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
    observed_cancelled: std::sync::atomic::AtomicBool,
    maintenance_lock: Arc<tokio::sync::RwLock<()>>,
    lock_held_during_export: std::sync::atomic::AtomicBool,
}

impl CancellableUserBackupExecutor {
    fn new(
        maintenance_lock: Arc<tokio::sync::RwLock<()>>,
    ) -> (Self, tokio::sync::oneshot::Receiver<()>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            Self {
                started: Mutex::new(Some(tx)),
                observed_cancelled: std::sync::atomic::AtomicBool::new(false),
                maintenance_lock,
                lock_held_during_export: std::sync::atomic::AtomicBool::new(false),
            },
            rx,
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
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !is_cancelled() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let cancelled = is_cancelled();
        self.observed_cancelled
            .store(cancelled, std::sync::atomic::Ordering::Release);
        if cancelled {
            Err(DomainError::cancelled("Job cancelled"))
        } else {
            Err(DomainError::InternalError(
                "timed out waiting for cancellation".to_string(),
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
    let (executor, started_rx) = CancellableUserBackupExecutor::new(hook.lock.clone());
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
    let (executor, started_rx) = CancellableUserBackupExecutor::new(hook.lock.clone());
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

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while hook.lock.try_read().is_err()
        || !jobs.protected_export_artifact_paths().unwrap().is_empty()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "dropped export_user_backup did not release lock and protected path promptly"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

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
}
