use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{Manager, Resource, ResourceId, ResourceTable, State, Webview, WebviewWindow};

use crate::app::AppState;
use crate::app::host::PageGeneration;
use crate::platform::file_transfer::{self, PickKind};
use crate::presentation::commands::file_transfer_commands::DeliveryResult;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::errors::CommandError;
use tt_application::dto::data_archive_dto::{
    DATA_ARCHIVE_ARTIFACT_DISPOSED, DATA_ARCHIVE_STATE_CANCELLED, DATA_ARCHIVE_STATE_FAILED,
    DataArchiveJobStatus,
};
use tt_application::services::data_archive_service::DataArchiveService;
use tt_domain::errors::DomainError;

enum PageExportJobLeaseState {
    Pending,
    Bound(String),
    Released,
}

/// Binds a page-scoped export job to the webview lifecycle so page reload or navigation before
/// delivery cancels/disposes the export instead of leaking an eternally protected archive.
pub(crate) struct PageExportJobLeaseResource {
    service: Arc<DataArchiveService>,
    state: Mutex<PageExportJobLeaseState>,
}

impl PageExportJobLeaseResource {
    pub(crate) fn new(service: Arc<DataArchiveService>) -> Self {
        Self {
            service,
            state: Mutex::new(PageExportJobLeaseState::Pending),
        }
    }

    pub(crate) fn bind(&self, job_id: String) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*state, PageExportJobLeaseState::Pending) {
            *state = PageExportJobLeaseState::Bound(job_id);
            true
        } else {
            false
        }
    }

    pub(crate) fn release_if_matches(&self, job_id: &str) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state {
            PageExportJobLeaseState::Bound(bound_id) if bound_id == job_id => {
                *state = PageExportJobLeaseState::Released;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn release_without_discard(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *state = PageExportJobLeaseState::Released;
    }

    pub(crate) fn is_stale_or_released(&self) -> bool {
        let bound_id = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*state {
                PageExportJobLeaseState::Pending => return false,
                PageExportJobLeaseState::Released => return true,
                PageExportJobLeaseState::Bound(job_id) => job_id.clone(),
            }
        };
        match self.service.get_status(&bound_id) {
            Err(DomainError::NotFound(_)) => true,
            Ok(status) => {
                matches!(
                    status.state.as_str(),
                    DATA_ARCHIVE_STATE_FAILED | DATA_ARCHIVE_STATE_CANCELLED
                ) || status
                    .result
                    .as_ref()
                    .and_then(|result| result.artifact_state.as_deref())
                    == Some(DATA_ARCHIVE_ARTIFACT_DISPOSED)
            }
            Err(_) => false,
        }
    }

    pub(crate) fn close_and_discard(&self) -> Option<tokio::task::JoinHandle<()>> {
        let job_id = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match std::mem::replace(&mut *state, PageExportJobLeaseState::Released) {
                PageExportJobLeaseState::Bound(job_id) => job_id,
                PageExportJobLeaseState::Pending | PageExportJobLeaseState::Released => {
                    return None;
                }
            }
        };

        match self.service.discard_export_job_nonblocking(&job_id) {
            Ok(handle) => handle,
            Err(DomainError::NotFound(_)) => None,
            Err(error) => {
                tracing::warn!(
                    job_id = %job_id,
                    error = %error,
                    "Failed to discard page-scoped export job on page lifecycle close"
                );
                None
            }
        }
    }
}

impl Resource for PageExportJobLeaseResource {
    fn close(self: Arc<Self>) {
        let _ = self.close_and_discard();
    }
}

fn release_page_export_lease(table: &mut ResourceTable, job_id: &str) {
    let matched_ids: Vec<ResourceId> = table
        .names()
        .map(|(rid, _)| rid)
        .filter(|rid| {
            table
                .get::<PageExportJobLeaseResource>(*rid)
                .is_ok_and(|lease| lease.release_if_matches(job_id))
        })
        .collect();
    for rid in matched_ids {
        let _ = table.close(rid);
    }
}

fn sweep_stale_page_export_leases(table: &mut ResourceTable) {
    let stale_ids: Vec<ResourceId> = table
        .names()
        .map(|(rid, _)| rid)
        .filter(|rid| {
            table
                .get::<PageExportJobLeaseResource>(*rid)
                .is_ok_and(|lease| {
                    if lease.is_stale_or_released() {
                        lease.release_without_discard();
                        true
                    } else {
                        false
                    }
                })
        })
        .collect();
    for rid in stale_ids {
        let _ = table.close(rid);
    }
}

fn discard_export_after_startup_race(
    service: &DataArchiveService,
    job_id: &str,
) -> Option<tokio::task::JoinHandle<()>> {
    match service.discard_export_job_nonblocking(job_id) {
        Ok(handle) => handle,
        Err(DomainError::NotFound(_)) => None,
        Err(error) => {
            tracing::warn!(
                job_id = %job_id,
                error = %error,
                "Failed to discard export job after page reloaded during startup"
            );
            None
        }
    }
}

fn bind_or_discard_started_export_with_cleanup(
    service: &DataArchiveService,
    lease: &PageExportJobLeaseResource,
    page_guard: Option<(&PageGeneration, u64)>,
    job_id: String,
) -> Result<String, (CommandError, Option<tokio::task::JoinHandle<()>>)> {
    let generation_still_valid =
        page_guard.is_none_or(|(generation, expected)| generation.current() == expected);
    if generation_still_valid && lease.bind(job_id.clone()) {
        return Ok(job_id);
    }
    lease.release_without_discard();
    let cleanup_handle = discard_export_after_startup_race(service, &job_id);
    Err((
        CommandError::Cancelled("Page reloaded before export started".to_string()),
        cleanup_handle,
    ))
}

fn bind_or_discard_started_export(
    service: &DataArchiveService,
    lease: &PageExportJobLeaseResource,
    page_guard: Option<(&PageGeneration, u64)>,
    job_id: String,
) -> Result<String, CommandError> {
    bind_or_discard_started_export_with_cleanup(service, lease, page_guard, job_id)
        .map_err(|(error, _cleanup_handle)| error)
}

fn start_page_scoped_export_in_table<G, F>(
    lock_table: impl Fn() -> G,
    page_guard: Option<(&PageGeneration, u64)>,
    service: Arc<DataArchiveService>,
    error_context: &'static str,
    start_fn: F,
) -> Result<String, CommandError>
where
    G: std::ops::DerefMut<Target = ResourceTable>,
    F: FnOnce(&DataArchiveService) -> Result<String, DomainError>,
{
    let (rid, lease) = {
        let mut table = lock_table();
        sweep_stale_page_export_leases(&mut table);
        if page_guard.is_some_and(|(generation, expected)| generation.current() != expected) {
            return Err(CommandError::Cancelled(
                "Page reloaded before export started".to_string(),
            ));
        }
        let rid = table.add(PageExportJobLeaseResource::new(service.clone()));
        let lease = table
            .get::<PageExportJobLeaseResource>(rid)
            .expect("just-inserted PageExportJobLeaseResource must exist");
        if page_guard.is_some_and(|(generation, expected)| generation.current() != expected) {
            lease.release_without_discard();
            let _ = table.close(rid);
            return Err(CommandError::Cancelled(
                "Page reloaded before export started".to_string(),
            ));
        }
        (rid, lease)
    };

    let job_id = match start_fn(&service).map_err(map_command_error(error_context)) {
        Ok(job_id) => job_id,
        Err(error) => {
            lease.release_without_discard();
            let _ = lock_table().close(rid);
            return Err(error);
        }
    };

    match bind_or_discard_started_export(&service, &lease, page_guard, job_id) {
        Ok(job_id) => Ok(job_id),
        Err(error) => {
            let _ = lock_table().close(rid);
            Err(error)
        }
    }
}

fn start_page_scoped_export<F>(
    webview: &Webview,
    page_generation: &PageGeneration,
    expected_generation: Option<u64>,
    service: Arc<DataArchiveService>,
    error_context: &'static str,
    start_fn: F,
) -> Result<String, CommandError>
where
    F: FnOnce(&DataArchiveService) -> Result<String, DomainError>,
{
    start_page_scoped_export_in_table(
        || webview.resources_table(),
        expected_generation.map(|expected| (page_generation, expected)),
        service,
        error_context,
        start_fn,
    )
}

#[derive(Serialize)]
pub struct ImportArchiveResult {
    cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_name: Option<String>,
}

#[tauri::command]
pub async fn import_data_archive_from_picker(
    app_state: State<'_, Arc<AppState>>,
    window: WebviewWindow,
) -> Result<ImportArchiveResult, CommandError> {
    log_command("import_data_archive_from_picker");
    let Some(files) = file_transfer::pick(&window, PickKind::DataArchive, false).await? else {
        return Ok(ImportArchiveResult {
            cancelled: true,
            job_id: None,
            file_name: None,
        });
    };
    let picked = files
        .into_iter()
        .next()
        .ok_or_else(|| CommandError::BadRequest("No archive was selected".into()))?;
    let service = app_state.services.sync.data_archive_service.clone();

    #[cfg(desktop)]
    let (archive_path, temporary) = {
        let file_transfer::PickedSource::UserPath(path) = picked.source;
        (path, false)
    };
    #[cfg(mobile)]
    let (archive_path, temporary) = {
        let staging_service = service.clone();
        let target = tauri::async_runtime::spawn_blocking(move || {
            staging_service.prepare_incoming_import_archive_path()
        })
        .await
        .map_err(|error| {
            CommandError::InternalServerError(format!("Import staging task failed: {error}"))
        })??;
        (
            file_transfer::materialize(window.app_handle(), picked.source, target).await?,
            true,
        )
    };

    let job_id = tauri::async_runtime::spawn_blocking(move || {
        let result = service.start_import(&archive_path, temporary);
        // A temporary source is moved into the job workspace before returning.
        if temporary && result.is_err()
            && let Err(error) = std::fs::remove_file(&archive_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, path = %archive_path.display(), "Failed to discard imported archive");
        }
        result
    }).await.map_err(|error| CommandError::InternalServerError(format!("Import startup task failed: {error}")))??;
    Ok(ImportArchiveResult {
        cancelled: false,
        job_id: Some(job_id),
        file_name: Some(picked.name),
    })
}

/// Captures `PageGeneration`, registers the page lease, and registers the in-memory export job
/// synchronously on IPC dispatch so no `tokio::spawn` scheduling gap can let a page reload sweep
/// pass before registration; blocking filesystem preparation runs off the IPC thread.
#[tauri::command]
pub fn start_export_data_archive(
    app_state: State<'_, Arc<AppState>>,
    page_generation: State<'_, Arc<PageGeneration>>,
    webview: Webview,
) -> Result<String, CommandError> {
    let expected_generation = (webview.label() == "main").then(|| page_generation.current());
    log_command("start_export_data_archive");
    let service = app_state.services.sync.data_archive_service.clone();
    start_page_scoped_export(
        &webview,
        page_generation.inner(),
        expected_generation,
        service,
        "Failed to start data archive export",
        |service| service.start_export(),
    )
}

#[tauri::command]
pub fn get_data_archive_job_status(
    app_state: State<'_, Arc<AppState>>,
    job_id: String,
) -> Result<DataArchiveJobStatus, CommandError> {
    app_state
        .services
        .sync
        .data_archive_service
        .get_status(&job_id)
        .map_err(map_command_error("Failed to get data archive job status"))
}

#[tauri::command]
pub fn cancel_data_archive_job(
    app_state: State<'_, Arc<AppState>>,
    job_id: String,
) -> Result<(), CommandError> {
    app_state
        .services
        .sync
        .data_archive_service
        .cancel(&job_id)
        .map_err(map_command_error("Failed to cancel data archive job"))
}

#[tauri::command]
pub async fn save_export_data_archive(
    app_state: State<'_, Arc<AppState>>,
    window: WebviewWindow,
    job_id: String,
) -> Result<DeliveryResult, CommandError> {
    log_command(format!("save_export_data_archive {job_id}"));
    let service = &app_state.services.sync.data_archive_service;
    let artifact = service.claim_export_artifact(&job_id)?;
    release_page_export_lease(&mut window.resources_table(), &job_id);
    let delivery =
        file_transfer::deliver(&window, artifact.archive_path, &artifact.file_name).await;
    service.finish_export_delivery(&job_id)?;
    Ok(delivery?.into())
}

#[tauri::command]
pub async fn discard_export_data_archive(
    app_state: State<'_, Arc<AppState>>,
    webview: Webview,
    job_id: String,
) -> Result<(), CommandError> {
    log_command(format!("discard_export_data_archive {job_id}"));
    release_page_export_lease(&mut webview.resources_table(), &job_id);
    let service = app_state.services.sync.data_archive_service.clone();
    tauri::async_runtime::spawn_blocking(move || service.discard_export_job(&job_id))
        .await
        .map_err(|error| {
            CommandError::InternalServerError(format!("Export discard task failed: {error}"))
        })?
        .map_err(map_command_error("Failed to discard export data archive"))
}

#[derive(Serialize)]
pub struct StartUserBackupExportResult {
    job_id: String,
    includes_secrets: bool,
}

/// Captures `PageGeneration`, registers the page lease, and registers the in-memory export job
/// synchronously on IPC dispatch so no `tokio::spawn` scheduling gap can let a page reload sweep
/// pass before registration; blocking filesystem preparation runs off the IPC thread.
#[tauri::command]
pub fn start_export_user_backup_archive(
    app_state: State<'_, Arc<AppState>>,
    page_generation: State<'_, Arc<PageGeneration>>,
    webview: Webview,
    handle: String,
) -> Result<StartUserBackupExportResult, CommandError> {
    let expected_generation = (webview.label() == "main").then(|| page_generation.current());
    let includes_secrets = app_state
        .services
        .library
        .secret_service
        .read_settings()
        .allow_keys_exposure;
    log_command(format!(
        "start_export_user_backup_archive {handle} includes_secrets={includes_secrets}"
    ));
    let service = app_state.services.sync.data_archive_service.clone();
    let job_id = start_page_scoped_export(
        &webview,
        page_generation.inner(),
        expected_generation,
        service,
        "Failed to start user backup export",
        move |service| service.start_user_backup_export(handle, includes_secrets),
    )?;
    Ok(StartUserBackupExportResult {
        job_id,
        includes_secrets,
    })
}

#[derive(Serialize)]
pub struct UserBackupResult {
    #[serde(flatten)]
    delivery: DeliveryResult,
    includes_secrets: bool,
}

#[tauri::command]
pub async fn export_user_backup_archive(
    app_state: State<'_, Arc<AppState>>,
    window: WebviewWindow,
    handle: String,
) -> Result<UserBackupResult, CommandError> {
    let includes_secrets = app_state
        .services
        .library
        .secret_service
        .read_settings()
        .allow_keys_exposure;
    log_command(format!(
        "export_user_backup_archive {handle} includes_secrets={includes_secrets}"
    ));
    let archive = app_state
        .services
        .sync
        .data_archive_service
        .export_user_backup(handle, includes_secrets)
        .await?;
    let delivery =
        file_transfer::deliver(&window, archive.archive_path.into(), &archive.file_name).await?;
    Ok(UserBackupResult {
        delivery: delivery.into(),
        includes_secrets,
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use tauri::ResourceTable;
    use tt_application::dto::data_archive_dto::{
        DATA_ARCHIVE_ARTIFACT_AVAILABLE, DATA_ARCHIVE_ARTIFACT_DISPOSED,
        DATA_ARCHIVE_STATE_CANCELLED, DATA_ARCHIVE_STATE_COMPLETED, DATA_ARCHIVE_STATE_FAILED,
        DataArchiveJobStatus,
    };
    use tt_application::services::data_archive_service::{
        DataArchiveExecutor, DataArchiveFileGateway, DataArchiveJobRegistry, DataArchiveService,
    };
    use tt_application::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator;
    use tt_domain::errors::DomainError;
    use tt_domain::models::data_archive::DataArchiveImportFailure;
    use tt_ports::data_archive::{
        ArchiveExportExecutionReport, ArchiveImportExecutionReport, ExportArchiveExecutionRequest,
        ImportArchiveExecutionRequest, UserBackupArchiveExecutionRequest, UserBackupArchiveTarget,
    };
    use tt_ports::database::PrimaryStorageMaintenance;
    use tt_ports::sync::DataChangeReconciler;

    use super::*;

    struct TestMaintenanceHook {
        lock: Arc<tokio::sync::RwLock<()>>,
    }

    #[async_trait]
    impl PrimaryStorageMaintenance for TestMaintenanceHook {
        async fn prepare_maintenance(
            &self,
            _close_connections: bool,
            _non_blocking: bool,
        ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
            Ok(self.lock.clone().write_owned().await)
        }

        async fn prepare_sync_maintenance(
            &self,
            _receiving: bool,
        ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
            unreachable!()
        }
    }

    struct RealFsLeaseTestGateway {
        next_output_path: Mutex<PathBuf>,
        last_protected_paths: Mutex<Vec<PathBuf>>,
        prepare_started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        prepare_release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        prepare_finished: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    impl RealFsLeaseTestGateway {
        fn new(initial_output: PathBuf) -> Self {
            Self {
                next_output_path: Mutex::new(initial_output),
                last_protected_paths: Mutex::new(Vec::new()),
                prepare_started: Mutex::new(None),
                prepare_release: Mutex::new(None),
                prepare_finished: Mutex::new(None),
            }
        }

        fn arm_prepare_pause(
            &self,
            output_path: PathBuf,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            std::sync::mpsc::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        ) {
            *self.next_output_path.lock().unwrap() = output_path;
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
            *self.prepare_started.lock().unwrap() = Some(started_tx);
            *self.prepare_release.lock().unwrap() = Some(release_rx);
            *self.prepare_finished.lock().unwrap() = Some(finished_tx);
            (started_rx, release_tx, finished_rx)
        }

        fn wait_prepare_gate(&self) -> PathBuf {
            if let Some(tx) = self.prepare_started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.prepare_release.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("test must release blocking prepare gateway");
            }
            let output_path = self.next_output_path.lock().unwrap().clone();
            if let Some(tx) = self.prepare_finished.lock().unwrap().take() {
                let _ = tx.send(());
            }
            output_path
        }
    }

    #[async_trait]
    impl DataArchiveFileGateway for RealFsLeaseTestGateway {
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
            protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            *self.last_protected_paths.lock().unwrap() = protected_paths.to_vec();
            let output_path = self.wait_prepare_gate();
            Ok(ExportArchiveExecutionRequest {
                data_root: output_path.parent().unwrap().to_path_buf(),
                file_name: output_path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string(),
                output_path,
            })
        }

        fn prepare_user_backup_archive(
            &self,
            handle: &str,
            include_secrets: bool,
            protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            *self.last_protected_paths.lock().unwrap() = protected_paths.to_vec();
            let output_path = self.wait_prepare_gate();
            Ok(UserBackupArchiveTarget {
                file_name: format!("{handle}-backup.zip"),
                request: UserBackupArchiveExecutionRequest {
                    user_root: output_path.parent().unwrap().to_path_buf(),
                    output_path,
                    include_secrets,
                },
            })
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
            match std::fs::remove_file(archive_path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Err(DomainError::NotFound(format!(
                        "Export archive not found: {}",
                        archive_path.display()
                    )))
                }
                Err(error) => Err(DomainError::InternalError(format!(
                    "Failed to remove {}: {error}",
                    archive_path.display()
                ))),
            }
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct NoopReconciler;

    #[async_trait]
    impl DataChangeReconciler for NoopReconciler {
        async fn reconcile(&self, _reason: &str) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct ControlledExportExecutor {
        started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        fail_next: AtomicBool,
        observed_cancelled: AtomicBool,
        invocations: AtomicUsize,
    }

    impl ControlledExportExecutor {
        fn immediate() -> Self {
            Self {
                started: Mutex::new(None),
                release: Mutex::new(None),
                fail_next: AtomicBool::new(false),
                observed_cancelled: AtomicBool::new(false),
                invocations: AtomicUsize::new(0),
            }
        }

        fn arm_pause(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            *self.started.lock().unwrap() = Some(started_tx);
            *self.release.lock().unwrap() = Some(release_rx);
            self.observed_cancelled.store(false, Ordering::Release);
            (started_rx, release_tx)
        }

        fn run_export(
            &self,
            output_path: &Path,
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<(), DomainError> {
            self.invocations.fetch_add(1, Ordering::AcqRel);
            if let Some(tx) = self.started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("test must release controlled export executor");
            }
            if is_cancelled() {
                self.observed_cancelled.store(true, Ordering::Release);
                return Err(DomainError::cancelled("Job cancelled"));
            }
            if self.fail_next.swap(false, Ordering::AcqRel) {
                return Err(DomainError::InternalError("injected export error".into()));
            }
            std::fs::write(output_path, b"PK\x05\x06test-archive").map_err(|error| {
                DomainError::InternalError(format!("write archive failed: {error}"))
            })
        }
    }

    impl DataArchiveExecutor for ControlledExportExecutor {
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
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveExportExecutionReport, DomainError> {
            self.run_export(&request.output_path, is_cancelled)?;
            Ok(ArchiveExportExecutionReport {
                file_name: request.file_name,
                archive_path: request.output_path,
            })
        }

        fn export_user_backup(
            &self,
            request: UserBackupArchiveExecutionRequest,
            _report_progress: &mut dyn FnMut(&str, f32, &str),
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<(), DomainError> {
            self.run_export(&request.output_path, is_cancelled)
        }
    }

    async fn wait_terminal(
        service: &DataArchiveService,
        job_id: &str,
        expected: &str,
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
                    assert_eq!(status.state, expected, "unexpected status: {status:?}");
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let status = service.get_status(job_id);
            panic!("timed out waiting for job {job_id} to reach {expected}: {status:?}")
        })
    }

    fn close_all_page_export_leases(table: &mut ResourceTable) {
        let ids: Vec<ResourceId> = table
            .names()
            .map(|(rid, _)| rid)
            .filter(|rid| table.get::<PageExportJobLeaseResource>(*rid).is_ok())
            .collect();
        for rid in ids {
            let _ = table.close(rid);
        }
    }

    fn count_page_export_leases(table: &ResourceTable) -> usize {
        table
            .names()
            .filter(|(rid, _)| table.get::<PageExportJobLeaseResource>(*rid).is_ok())
            .count()
    }

    #[tokio::test]
    async fn page_export_lease_handles_startup_race_running_completed_in_flight_and_table_cleanup()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let hook = Arc::new(TestMaintenanceHook {
            lock: Arc::new(tokio::sync::RwLock::new(())),
        });
        let jobs = Arc::new(DataArchiveJobRegistry::new());
        let gateway = Arc::new(RealFsLeaseTestGateway::new(temp.path().join("init.zip")));
        let executor = Arc::new(ControlledExportExecutor::immediate());
        let service = Arc::new(DataArchiveService::new(
            Arc::new(StorageMaintenanceCoordinator::with_primary_storage(
                hook.clone(),
            )),
            jobs.clone(),
            tokio::runtime::Handle::current(),
            executor.clone(),
            gateway.clone(),
            Arc::new(NoopReconciler),
        ));

        // 1a. Startup race while job is RUNNING: reload closes Pending lease before bind, so
        //     `bind_or_discard_started_export` cancels the job and returns Cancelled.
        let mut table = ResourceTable::default();
        let startup_running_path = temp.path().join("startup-race-running.zip");
        *gateway.next_output_path.lock().unwrap() = startup_running_path.clone();
        let rid = table.add(PageExportJobLeaseResource::new(service.clone()));
        let lease = table
            .get::<PageExportJobLeaseResource>(rid)
            .expect("pending lease");
        close_all_page_export_leases(&mut table);
        assert_eq!(count_page_export_leases(&table), 0);

        let (started_rx, release_tx) = executor.arm_pause();
        let startup_running_job_id = service
            .start_user_backup_export("alice".to_string(), false)
            .expect("start running export");
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("executor entered")
            .expect("started signal");

        let race_err =
            bind_or_discard_started_export(&service, &lease, None, startup_running_job_id.clone())
                .expect_err("closed pending lease must reject bind");
        assert!(matches!(race_err, CommandError::Cancelled(_)));

        release_tx.send(()).expect("release startup-race executor");
        wait_terminal(
            &service,
            &startup_running_job_id,
            DATA_ARCHIVE_STATE_CANCELLED,
        )
        .await;
        assert!(executor.observed_cancelled.load(Ordering::Acquire));
        let _lock = tokio::time::timeout(Duration::from_secs(5), hook.lock.read())
            .await
            .expect("maintenance lock released after startup-race cancel");
        drop(_lock);
        assert!(!startup_running_path.exists());

        // 1b. Startup race where fast export ALREADY completed on disk before bind ran:
        //     `bind_or_discard_started_export_with_cleanup` synchronously marks DISPOSED and
        //     schedules non-blocking deletion of the unclaimed ZIP on disk.
        let startup_done_path = temp.path().join("startup-race-completed.zip");
        *gateway.next_output_path.lock().unwrap() = startup_done_path.clone();
        let done_lease = Arc::new(PageExportJobLeaseResource::new(service.clone()));
        assert!(done_lease.close_and_discard().is_none());

        let startup_done_job_id = service.start_export().expect("start fast export");
        wait_terminal(&service, &startup_done_job_id, DATA_ARCHIVE_STATE_COMPLETED).await;
        assert!(startup_done_path.exists());

        let (done_race_err, done_cleanup_handle) = bind_or_discard_started_export_with_cleanup(
            &service,
            &done_lease,
            None,
            startup_done_job_id.clone(),
        )
        .expect_err("closed pending lease must discard already-completed export");
        assert!(matches!(done_race_err, CommandError::Cancelled(_)));
        assert_eq!(
            service
                .get_status(&startup_done_job_id)
                .unwrap()
                .result
                .and_then(|r| r.artifact_state),
            Some(DATA_ARCHIVE_ARTIFACT_DISPOSED.to_string())
        );
        let done_cleanup_handle = done_cleanup_handle.expect(
            "startup-race discard of already-completed export must schedule non-blocking cleanup",
        );
        tokio::time::timeout(Duration::from_secs(5), done_cleanup_handle)
            .await
            .expect("startup-race background discard cleanup must finish")
            .expect("startup-race cleanup task join");
        assert!(
            !startup_done_path.exists(),
            "startup-race discard must remove already-completed ZIP on disk"
        );

        // Seed an unrelated completed live export to verify page-close cleanup never deletes it.
        let kept_path = temp.path().join("kept-live-export.zip");
        *gateway.next_output_path.lock().unwrap() = kept_path.clone();
        let kept_job_id = service.start_export().expect("start kept export");
        wait_terminal(&service, &kept_job_id, DATA_ARCHIVE_STATE_COMPLETED).await;
        assert!(kept_path.exists());

        // 2. Reload while RUNNING cancels running export immediately and leaves unrelated ZIP intact.
        let running_reload_path = temp.path().join("reload-while-running.zip");
        *gateway.next_output_path.lock().unwrap() = running_reload_path.clone();
        let (run_started_rx, run_release_tx) = executor.arm_pause();
        let running_reload_job_id = service
            .start_user_backup_export("alice".to_string(), false)
            .expect("start running reload export");
        tokio::time::timeout(Duration::from_secs(5), run_started_rx)
            .await
            .expect("running reload executor started")
            .expect("signal");

        let running_lease = PageExportJobLeaseResource::new(service.clone());
        assert!(running_lease.bind(running_reload_job_id.clone()));
        assert!(
            running_lease.close_and_discard().is_none(),
            "closing a running export lease cancels without spawning file deletion"
        );
        run_release_tx
            .send(())
            .expect("release running reload executor");
        wait_terminal(
            &service,
            &running_reload_job_id,
            DATA_ARCHIVE_STATE_CANCELLED,
        )
        .await;
        assert!(executor.observed_cancelled.load(Ordering::Acquire));
        let _lock = tokio::time::timeout(Duration::from_secs(5), hook.lock.read())
            .await
            .expect("maintenance lock released after reload cancel");
        drop(_lock);
        assert!(kept_path.exists());

        // 3. Reload while COMPLETED + AVAILABLE synchronously disposes & unprotects, and
        //    asynchronously removes ONLY the abandoned ZIP while leaving `kept_path` intact.
        let abandoned_path = temp.path().join("reload-while-completed.zip");
        *gateway.next_output_path.lock().unwrap() = abandoned_path.clone();
        let abandoned_job_id = service
            .start_user_backup_export("alice".to_string(), false)
            .expect("start completed reload export");
        wait_terminal(&service, &abandoned_job_id, DATA_ARCHIVE_STATE_COMPLETED).await;
        assert!(abandoned_path.exists());

        let completed_lease = PageExportJobLeaseResource::new(service.clone());
        assert!(completed_lease.bind(abandoned_job_id.clone()));
        let cleanup_handle = completed_lease
            .close_and_discard()
            .expect("closing completed export lease must schedule non-blocking cleanup");

        // Synchronous transition already marked DISPOSED and unprotected before disk cleanup joins.
        assert_eq!(
            service
                .get_status(&abandoned_job_id)
                .unwrap()
                .result
                .and_then(|r| r.artifact_state),
            Some(DATA_ARCHIVE_ARTIFACT_DISPOSED.to_string())
        );
        assert!(service.claim_export_artifact(&abandoned_job_id).is_err());

        tokio::time::timeout(Duration::from_secs(5), cleanup_handle)
            .await
            .expect("background discard cleanup must finish")
            .expect("cleanup task join");
        assert!(
            !abandoned_path.exists(),
            "abandoned completed export ZIP must be deleted on reload"
        );
        assert!(
            kept_path.exists(),
            "unrelated live completed export ZIP must remain intact"
        );

        // Probe protected paths by starting and waiting for a fast check export to complete
        // (`prepare_export_archive` runs asynchronously in the export task).
        let probe_path = temp.path().join("probe-protected.zip");
        *gateway.next_output_path.lock().unwrap() = probe_path.clone();
        let probe_job_id = service.start_export().expect("start probe export");
        wait_terminal(&service, &probe_job_id, DATA_ARCHIVE_STATE_COMPLETED).await;
        let observed_protected = gateway.last_protected_paths.lock().unwrap().clone();
        assert!(observed_protected.contains(&kept_path));
        assert!(!observed_protected.contains(&abandoned_path));
        service
            .discard_export_job(&probe_job_id)
            .expect("discard probe export");

        // 4. Reload during in-flight delivery (`claim_export_artifact` already called) MUST NOT
        //    delete the file on disk or mark DISPOSED before `finish_export_delivery`.
        let delivery_lease = PageExportJobLeaseResource::new(service.clone());
        assert!(delivery_lease.bind(kept_job_id.clone()));
        let claimed = service
            .claim_export_artifact(&kept_job_id)
            .expect("claim kept export for delivery");
        assert_eq!(claimed.archive_path, kept_path);

        assert!(
            delivery_lease.close_and_discard().is_none(),
            "reload after claim_export_artifact must not schedule file deletion"
        );
        assert!(
            kept_path.exists(),
            "in-flight delivery ZIP must remain on disk when page reloads"
        );
        assert_eq!(
            service
                .get_status(&kept_job_id)
                .unwrap()
                .result
                .and_then(|r| r.artifact_state),
            Some(DATA_ARCHIVE_ARTIFACT_AVAILABLE.to_string())
        );
        service
            .finish_export_delivery(&kept_job_id)
            .expect("finish delivery");

        // 5. `release_page_export_lease` and `sweep_stale_page_export_leases` keep `ResourceTable`
        //    bounded across repeated exports without disturbing pending or live undelivered leases.
        let live_path = temp.path().join("live-table-export.zip");
        *gateway.next_output_path.lock().unwrap() = live_path.clone();
        let live_job_id = service.start_export().expect("start live export");
        wait_terminal(&service, &live_job_id, DATA_ARCHIVE_STATE_COMPLETED).await;

        let failed_path = temp.path().join("failed-table-export.zip");
        *gateway.next_output_path.lock().unwrap() = failed_path;
        executor.fail_next.store(true, Ordering::Release);
        let failed_job_id = service.start_export().expect("start failing export");
        wait_terminal(&service, &failed_job_id, DATA_ARCHIVE_STATE_FAILED).await;

        let live_lease = Arc::new(PageExportJobLeaseResource::new(service.clone()));
        assert!(live_lease.bind(live_job_id.clone()));
        let failed_lease = Arc::new(PageExportJobLeaseResource::new(service.clone()));
        assert!(failed_lease.bind(failed_job_id));
        let pending_lease = Arc::new(PageExportJobLeaseResource::new(service.clone()));

        table.add_arc(live_lease);
        table.add_arc(failed_lease);
        table.add_arc(pending_lease);
        assert_eq!(count_page_export_leases(&table), 3);

        sweep_stale_page_export_leases(&mut table);
        assert_eq!(
            count_page_export_leases(&table),
            2,
            "stale failed lease must be swept while live and pending leases stay"
        );

        release_page_export_lease(&mut table, &live_job_id);
        assert_eq!(
            count_page_export_leases(&table),
            1,
            "explicit release must remove only the matching live lease"
        );
        assert!(
            live_path.exists(),
            "releasing lease on save must not discard or delete the live archive"
        );
        service
            .discard_export_job(&live_job_id)
            .expect("clean up live export");
    }

    #[tokio::test]
    async fn start_page_scoped_export_rejects_reload_before_registration_and_during_startup_and_shutdown_deletes_disk_zip()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        let hook = Arc::new(TestMaintenanceHook {
            lock: Arc::new(tokio::sync::RwLock::new(())),
        });
        let jobs = Arc::new(DataArchiveJobRegistry::new());
        let gateway = Arc::new(RealFsLeaseTestGateway::new(temp.path().join("init.zip")));
        let executor = Arc::new(ControlledExportExecutor::immediate());
        let service = Arc::new(DataArchiveService::new(
            Arc::new(StorageMaintenanceCoordinator::with_primary_storage(
                hook.clone(),
            )),
            jobs.clone(),
            tokio::runtime::Handle::current(),
            executor.clone(),
            gateway.clone(),
            Arc::new(NoopReconciler),
        ));

        let page_generation = PageGeneration::default();
        let table = Mutex::new(ResourceTable::default());

        // 1. Reload BEFORE lease registration: capture expected generation as request enters host,
        //    then simulate `PageLoadEvent::Started` advancing generation + sweeping table before
        //    `table.add(...)`. `start_fn` must NEVER run, 0 jobs start, and 0 leases remain.
        let pre_reg_path = temp.path().join("pre-registration-reload.zip");
        *gateway.next_output_path.lock().unwrap() = pre_reg_path.clone();
        let expected_gen = page_generation.current();
        page_generation.advance();
        close_all_page_export_leases(&mut table.lock().unwrap());

        let start_invoked = AtomicBool::new(false);
        let pre_reg_err = start_page_scoped_export_in_table(
            || table.lock().unwrap(),
            Some((&page_generation, expected_gen)),
            service.clone(),
            "Failed to start data archive export",
            |service| {
                start_invoked.store(true, Ordering::SeqCst);
                service.start_export()
            },
        )
        .expect_err("reload before lease registration must return Cancelled");
        assert!(matches!(pre_reg_err, CommandError::Cancelled(_)));
        assert!(
            !start_invoked.load(Ordering::SeqCst),
            "start_fn must never be invoked when page already reloaded before lease registration"
        );
        assert_eq!(count_page_export_leases(&table.lock().unwrap()), 0);
        assert!(!pre_reg_path.exists());

        // 2. Reload DURING `start_fn` when `PageGeneration::advance()` ran before
        //    `close_page_resources` touched the table: generation mismatch must discard the
        //    started job and remove the pending lease cleanly.
        let mid_gen_path = temp.path().join("mid-start-generation-reload.zip");
        *gateway.next_output_path.lock().unwrap() = mid_gen_path.clone();
        let expected_gen = page_generation.current();
        let captured_job_id = Mutex::new(None);
        let mid_gen_err = start_page_scoped_export_in_table(
            || table.lock().unwrap(),
            Some((&page_generation, expected_gen)),
            service.clone(),
            "Failed to start data archive export",
            |service| {
                let job_id = service.start_export()?;
                *captured_job_id.lock().unwrap() = Some(job_id.clone());
                page_generation.advance();
                Ok(job_id)
            },
        )
        .expect_err("generation advance during start_fn must cancel and discard export");
        assert!(matches!(mid_gen_err, CommandError::Cancelled(_)));
        assert_eq!(count_page_export_leases(&table.lock().unwrap()), 0);
        let mid_job_id = captured_job_id
            .lock()
            .unwrap()
            .take()
            .expect("started job id");
        wait_terminal(&service, &mid_job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
        let _lock = tokio::time::timeout(Duration::from_secs(5), hook.lock.read())
            .await
            .expect("maintenance lock released after mid-start generation reload");
        drop(_lock);
        assert!(!mid_gen_path.exists());

        // 3. Reload DURING `start_fn` closing leases in `table` (verifying table lock is dropped
        //    while `start_fn` runs): must discard started job and leave 0 leases in `table`.
        let mid_close_path = temp.path().join("mid-start-close-reload.zip");
        *gateway.next_output_path.lock().unwrap() = mid_close_path.clone();
        let expected_gen = page_generation.current();
        let mid_close_err = start_page_scoped_export_in_table(
            || table.lock().unwrap(),
            Some((&page_generation, expected_gen)),
            service.clone(),
            "Failed to start data archive export",
            |service| {
                close_all_page_export_leases(&mut table.lock().unwrap());
                let job_id = service.start_export()?;
                *captured_job_id.lock().unwrap() = Some(job_id.clone());
                Ok(job_id)
            },
        )
        .expect_err("closing pending lease during start_fn must cancel and discard export");
        assert!(matches!(mid_close_err, CommandError::Cancelled(_)));
        assert_eq!(count_page_export_leases(&table.lock().unwrap()), 0);
        let close_job_id = captured_job_id
            .lock()
            .unwrap()
            .take()
            .expect("started close-race job id");
        wait_terminal(&service, &close_job_id, DATA_ARCHIVE_STATE_CANCELLED).await;
        let _lock = tokio::time::timeout(Duration::from_secs(5), hook.lock.read())
            .await
            .expect("maintenance lock released after mid-start lease close");
        drop(_lock);
        assert!(!mid_close_path.exists());

        // 4. Normal startup binds lease, completes on disk, and `shutdown_discard_exports()`
        //    synchronously deletes the unclaimed ZIP file on disk before returning.
        let disk_shutdown_path = temp.path().join("shutdown-real-disk.zip");
        *gateway.next_output_path.lock().unwrap() = disk_shutdown_path.clone();
        let expected_gen = page_generation.current();
        let completed_job_id = start_page_scoped_export_in_table(
            || table.lock().unwrap(),
            Some((&page_generation, expected_gen)),
            service.clone(),
            "Failed to start data archive export",
            |service| service.start_export(),
        )
        .expect("normal start_page_scoped_export_in_table must succeed");
        assert_eq!(count_page_export_leases(&table.lock().unwrap()), 1);
        wait_terminal(&service, &completed_job_id, DATA_ARCHIVE_STATE_COMPLETED).await;
        assert!(disk_shutdown_path.exists());

        service.shutdown_discard_exports();
        assert!(
            !disk_shutdown_path.exists(),
            "shutdown_discard_exports must synchronously delete unclaimed ZIP on disk before returning"
        );
        assert_eq!(
            service
                .get_status(&completed_job_id)
                .unwrap()
                .result
                .and_then(|r| r.artifact_state),
            Some(DATA_ARCHIVE_ARTIFACT_DISPOSED.to_string())
        );
    }

    #[tokio::test]
    async fn start_page_scoped_export_does_not_block_on_prepare_and_cancels_on_reload_during_prepare()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        let hook = Arc::new(TestMaintenanceHook {
            lock: Arc::new(tokio::sync::RwLock::new(())),
        });
        let jobs = Arc::new(DataArchiveJobRegistry::new());
        let gateway = Arc::new(RealFsLeaseTestGateway::new(temp.path().join("init.zip")));
        let executor = Arc::new(ControlledExportExecutor::immediate());
        let service = Arc::new(DataArchiveService::new(
            Arc::new(StorageMaintenanceCoordinator::with_primary_storage(
                hook.clone(),
            )),
            jobs,
            tokio::runtime::Handle::current(),
            executor.clone(),
            gateway.clone(),
            Arc::new(NoopReconciler),
        ));

        let page_generation = PageGeneration::default();
        let table = Mutex::new(ResourceTable::default());

        for (label, file_name, use_user_backup) in [
            (
                "user backup export",
                "blocked-prepare-user-backup.zip",
                true,
            ),
            (
                "full data archive export",
                "blocked-prepare-full-export.zip",
                false,
            ),
        ] {
            let output_path = temp.path().join(file_name);
            let (started_rx, release_tx, finished_rx) =
                gateway.arm_prepare_pause(output_path.clone());
            let expected_gen = page_generation.current();
            let job_id = start_page_scoped_export_in_table(
                || table.lock().unwrap(),
                Some((&page_generation, expected_gen)),
                service.clone(),
                "Failed to start export",
                |service| {
                    if use_user_backup {
                        service.start_user_backup_export("alice".to_string(), false)
                    } else {
                        service.start_export()
                    }
                },
            )
            .unwrap_or_else(|err| {
                panic!(
                    "{label}: start_page_scoped_export_in_table must return immediately without blocking on prepare: {err:?}"
                )
            });
            assert_eq!(
                count_page_export_leases(&table.lock().unwrap()),
                1,
                "{label}: bound lease must exist in ResourceTable"
            );

            tokio::time::timeout(Duration::from_secs(5), started_rx)
                .await
                .unwrap_or_else(|_| {
                    panic!("{label}: prepare must start in background blocking task")
                })
                .expect("prepare started signal");

            // Simulate page reload while prepare is still blocked in the background pool.
            page_generation.advance();
            close_all_page_export_leases(&mut table.lock().unwrap());
            assert_eq!(
                count_page_export_leases(&table.lock().unwrap()),
                0,
                "{label}: reload must clear bound lease from ResourceTable"
            );

            // Job must transition to CANCELLED immediately BEFORE releasing prepare.
            wait_terminal(&service, &job_id, DATA_ARCHIVE_STATE_CANCELLED).await;

            release_tx
                .send(())
                .unwrap_or_else(|_| panic!("{label}: release blocked prepare"));
            tokio::time::timeout(Duration::from_secs(5), finished_rx)
                .await
                .unwrap_or_else(|_| panic!("{label}: blocked prepare must finish after release"))
                .expect("prepare finished signal");
            let _lock = tokio::time::timeout(Duration::from_secs(5), hook.lock.read())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "{label}: maintenance lock must not remain held after cancel during prepare"
                    )
                });
            drop(_lock);

            assert_eq!(
                executor.invocations.load(Ordering::Acquire),
                0,
                "{label}: executor must never be invoked when cancelled during prepare"
            );
            assert!(
                !output_path.exists(),
                "{label}: no archive file may be created on disk when cancelled during prepare"
            );
        }
    }
}
