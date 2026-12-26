mod artifact;
mod job;
mod ports;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::runtime::Handle as TokioRuntimeHandle;
use uuid::Uuid;

use crate::dto::data_archive_dto::{DATA_ARCHIVE_KIND_IMPORT, DataArchiveJobStatus};
use crate::services::data_change_reconciler::DataChangeReconciler;
use crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator;
use tt_domain::errors::DomainError;

pub(crate) use job::DataArchiveJobHandle;
pub use job::DataArchiveJobRegistry;
pub(crate) use ports::{ArchiveExportExecutionReport, UserBackupArchiveTarget};
#[cfg(test)]
pub(crate) use ports::{
    ArchiveImportExecutionReport, ExportArchiveExecutionRequest, ImportArchiveExecutionRequest,
    UserBackupArchiveExecutionRequest,
};
pub use ports::{DataArchiveExecutor, DataArchiveFileGateway};

pub struct CompletedExportArchive {
    pub archive_path: PathBuf,
    pub file_name: String,
}

pub(super) struct SpawnedExportJob {
    pub(super) job: Arc<DataArchiveJobHandle>,
    pub(super) task_handle:
        tokio::task::JoinHandle<Result<ArchiveExportExecutionReport, DomainError>>,
}

pub struct DataArchiveService {
    storage_maintenance: Arc<StorageMaintenanceCoordinator>,
    jobs: Arc<DataArchiveJobRegistry>,
    runtime: TokioRuntimeHandle,
    executor: Arc<dyn DataArchiveExecutor>,
    files: Arc<dyn DataArchiveFileGateway>,
    reconciler: Arc<dyn DataChangeReconciler>,
}

impl DataArchiveService {
    pub fn new(
        storage_maintenance: Arc<StorageMaintenanceCoordinator>,
        jobs: Arc<DataArchiveJobRegistry>,
        runtime: TokioRuntimeHandle,
        executor: Arc<dyn DataArchiveExecutor>,
        files: Arc<dyn DataArchiveFileGateway>,
        reconciler: Arc<dyn DataChangeReconciler>,
    ) -> Self {
        Self {
            storage_maintenance,
            jobs,
            runtime,
            executor,
            files,
            reconciler,
        }
    }

    pub fn start_import(
        &self,
        archive_path: &Path,
        archive_is_temporary: bool,
    ) -> Result<String, DomainError> {
        let job_id = Uuid::new_v4().simple().to_string();
        let request =
            self.files
                .prepare_import_archive(archive_path, archive_is_temporary, &job_id)?;
        let workspace_root = request.workspace_root.clone();
        let data_root = request.data_root.clone();
        let job = Arc::new(DataArchiveJobHandle::new(&job_id, DATA_ARCHIVE_KIND_IMPORT));
        if let Err(error) = self.jobs.insert(&job_id, job.clone()) {
            self.files.cleanup_directory(&workspace_root);
            return Err(error);
        }

        let executor = self.executor.clone();
        let storage_maintenance = self.storage_maintenance.clone();
        let files = self.files.clone();
        let reconciler = self.reconciler.clone();
        let runtime = self.runtime.clone();

        runtime.clone().spawn(async move {
            let _ = job.mark_running("starting", "Import job started");
            let guard = match storage_maintenance.prepare_archive(true).await {
                Ok(guard) => guard,
                Err(error) => {
                    let _ = job.mark_failed(&error.to_string());
                    files.cleanup_directory(&workspace_root);
                    return;
                }
            };

            let blocking_job = job.clone();
            let blocking_result = runtime
                .spawn_blocking(move || {
                    let _guard = guard;
                    let progress_job = blocking_job.clone();
                    let mut report_progress =
                        move |stage: &str, progress_percent: f32, message: &str| {
                            let _ = progress_job.update_progress(stage, progress_percent, message);
                        };

                    let cancel_job = blocking_job.clone();
                    let is_cancelled = move || cancel_job.is_cancel_requested();

                    executor.import_full_data(request, &mut report_progress, &is_cancelled)
                })
                .await;

            match blocking_result {
                Ok(Ok(result)) => {
                    if result.local_applied.changed()
                        && let Err(error) =
                            reconcile_import_data_change(&files, &reconciler, &data_root).await
                    {
                        let _ = job.mark_failed_after_local_mutation(
                            &format!("Import completed but {}", error),
                            result.local_applied,
                            Some(error),
                        );
                        return;
                    }
                    let _ = job.mark_completed_import(result.source_users, result.target_user);
                }
                Ok(Err(failure)) => {
                    let cancelled = job.is_cancel_requested() || is_cancelled_error(&failure.error);
                    if failure.local_applied.changed() {
                        let reconcile_error =
                            reconcile_import_data_change(&files, &reconciler, &data_root)
                                .await
                                .err();

                        if cancelled {
                            let _ = job.mark_cancelled_after_local_mutation(
                                failure.local_applied,
                                reconcile_error,
                            );
                        } else {
                            let _ = job.mark_failed_after_local_mutation(
                                &failure.error.to_string(),
                                failure.local_applied,
                                reconcile_error,
                            );
                        }
                    } else if cancelled {
                        let _ = job.mark_cancelled();
                    } else {
                        let _ = job.mark_failed(&failure.error.to_string());
                    }
                }
                Err(error) => {
                    let _ = job.mark_failed(&format!("Import task join error: {}", error));
                }
            }

            files.cleanup_directory(&workspace_root);
        });

        Ok(job_id)
    }

    pub fn start_export(&self) -> Result<String, DomainError> {
        let job_id = Uuid::new_v4().simple().to_string();
        let protected_paths = self.jobs.protected_export_artifact_paths()?;
        let request = self
            .files
            .prepare_export_archive(&job_id, &protected_paths)?;
        let output_path = request.output_path.clone();
        let executor = self.executor.clone();
        let _ = self.spawn_export_job(
            job_id.clone(),
            output_path,
            move |report_progress, is_cancelled| {
                executor.export_full_data(request, report_progress, is_cancelled)
            },
        )?;
        Ok(job_id)
    }

    pub fn start_user_backup_export(
        &self,
        handle: String,
        include_secrets: bool,
    ) -> Result<String, DomainError> {
        let protected_paths = self.jobs.protected_export_artifact_paths()?;
        let target =
            self.files
                .prepare_user_backup_archive(&handle, include_secrets, &protected_paths)?;
        let job_id = Uuid::new_v4().simple().to_string();
        let _ = self.spawn_user_backup_export_job(job_id.clone(), target)?;
        Ok(job_id)
    }

    pub(super) fn spawn_user_backup_export_job(
        &self,
        job_id: String,
        target: UserBackupArchiveTarget,
    ) -> Result<SpawnedExportJob, DomainError> {
        let output_path = target.request.output_path.clone();
        let file_name = target.file_name;
        let request = target.request;
        let executor = self.executor.clone();
        self.spawn_export_job(
            job_id,
            output_path.clone(),
            move |report_progress, is_cancelled| {
                executor.export_user_backup(request, report_progress, is_cancelled)?;
                Ok(ArchiveExportExecutionReport {
                    file_name,
                    archive_path: output_path,
                })
            },
        )
    }

    fn spawn_export_job(
        &self,
        job_id: String,
        output_path: PathBuf,
        run_export: impl FnOnce(
            &mut dyn FnMut(&str, f32, &str),
            &dyn Fn() -> bool,
        ) -> Result<ArchiveExportExecutionReport, DomainError>
        + Send
        + 'static,
    ) -> Result<SpawnedExportJob, DomainError> {
        let job = Arc::new(DataArchiveJobHandle::new_export(&job_id, output_path));
        self.jobs.insert(&job_id, job.clone())?;

        let storage_maintenance = self.storage_maintenance.clone();
        let files = self.files.clone();
        let runtime = self.runtime.clone();
        let task_job = job.clone();

        let task_handle = runtime.clone().spawn(async move {
            let _ = task_job.mark_running("starting", "Export job started");
            if task_job.is_cancel_requested() {
                let _ = task_job.mark_cancelled();
                let _ = task_job.clear_export_artifact_path();
                return Err(DomainError::cancelled("Job cancelled"));
            }

            let guard = match storage_maintenance.prepare_archive(false).await {
                Ok(guard) => guard,
                Err(error) => {
                    let cancelled = task_job.is_cancel_requested() || is_cancelled_error(&error);
                    if cancelled {
                        let _ = task_job.mark_cancelled();
                    } else {
                        let _ = task_job.mark_failed(&error.to_string());
                    }
                    let _ = task_job.clear_export_artifact_path();
                    return Err(if cancelled {
                        DomainError::cancelled("Job cancelled")
                    } else {
                        error
                    });
                }
            };

            if task_job.is_cancel_requested() {
                drop(guard);
                let _ = task_job.mark_cancelled();
                let _ = task_job.clear_export_artifact_path();
                return Err(DomainError::cancelled("Job cancelled"));
            }

            let blocking_job = task_job.clone();
            let blocking_result = runtime
                .spawn_blocking(move || {
                    let _guard = guard;
                    if blocking_job.is_cancel_requested() {
                        return Err(DomainError::cancelled("Job cancelled"));
                    }
                    let progress_job = blocking_job.clone();
                    let mut report_progress =
                        move |stage: &str, progress_percent: f32, message: &str| {
                            let _ = progress_job.update_progress(stage, progress_percent, message);
                        };

                    let cancel_job = blocking_job.clone();
                    let is_cancelled = move || cancel_job.is_cancel_requested();

                    run_export(&mut report_progress, &is_cancelled)
                })
                .await;

            match blocking_result {
                Ok(Ok(report)) => {
                    if task_job.is_cancel_requested() {
                        // Safe: `run_export` succeeded, so this job exclusively created `report.archive_path`.
                        let _ = files.cleanup_export(&report.archive_path);
                        let _ = task_job.mark_cancelled();
                        let _ = task_job.clear_export_artifact_path();
                        return Err(DomainError::cancelled("Job cancelled"));
                    }
                    let _ = task_job.mark_completed_export(
                        report.file_name.clone(),
                        report.archive_path.clone(),
                    );
                    if task_job.is_cancel_requested()
                        && let Ok(Some(claimed_path)) = task_job.claim_export_artifact_path()
                    {
                        let _ = files.cleanup_export(&claimed_path);
                        let _ = task_job.mark_cancelled();
                        let _ = task_job.clear_export_artifact_path();
                        return Err(DomainError::cancelled("Job cancelled"));
                    }
                    Ok(report)
                }
                Ok(Err(error)) => {
                    // Do not call `files.cleanup_export` on failure: the archive writer owns
                    // cleaning up any partial file it created via `PartialArchiveFileGuard`,
                    // preserving any pre-existing file on `create_new` collision.
                    let cancelled = task_job.is_cancel_requested() || is_cancelled_error(&error);
                    if cancelled {
                        let _ = task_job.mark_cancelled();
                    } else {
                        let _ = task_job.mark_failed(&error.to_string());
                    }
                    let _ = task_job.clear_export_artifact_path();
                    Err(if cancelled {
                        DomainError::cancelled("Job cancelled")
                    } else {
                        error
                    })
                }
                Err(error) => {
                    let cancelled = task_job.is_cancel_requested();
                    if cancelled {
                        let _ = task_job.mark_cancelled();
                    } else {
                        let _ = task_job.mark_failed(&format!("Export task join error: {}", error));
                    }
                    let _ = task_job.clear_export_artifact_path();
                    Err(if cancelled {
                        DomainError::cancelled("Job cancelled")
                    } else {
                        DomainError::InternalError(format!("Export task join error: {}", error))
                    })
                }
            }
        });

        Ok(SpawnedExportJob { job, task_handle })
    }

    pub fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
        self.files.prepare_incoming_import_archive_path()
    }

    pub fn get_status(&self, job_id: &str) -> Result<DataArchiveJobStatus, DomainError> {
        self.jobs.get(job_id)?.snapshot()
    }

    pub fn cancel(&self, job_id: &str) -> Result<(), DomainError> {
        self.jobs.get(job_id)?.request_cancel();
        Ok(())
    }
}

fn is_cancelled_error(error: &DomainError) -> bool {
    matches!(error, DomainError::Cancelled(_))
}

async fn reconcile_import_data_change(
    files: &Arc<dyn DataArchiveFileGateway>,
    reconciler: &Arc<dyn DataChangeReconciler>,
    data_root: &Path,
) -> Result<(), String> {
    files
        .initialize_data_root(data_root)
        .await
        .map_err(|error| format!("failed to initialize data directory: {}", error))?;
    reconciler
        .reconcile("import")
        .await
        .map_err(|error| format!("failed to refresh runtime caches: {}", error))?;
    Ok(())
}

async fn run_blocking<T>(
    runtime: TokioRuntimeHandle,
    context: &'static str,
    operation: impl FnOnce() -> Result<T, DomainError> + Send + 'static,
) -> Result<T, DomainError>
where
    T: Send + 'static,
{
    runtime
        .spawn_blocking(operation)
        .await
        .map_err(|error| DomainError::InternalError(format!("{}: {}", context, error)))?
}
