mod artifact;
mod job;
mod ports;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use tokio::runtime::Handle as TokioRuntimeHandle;
use uuid::Uuid;

use crate::dto::data_archive_dto::{DATA_ARCHIVE_KIND_IMPORT, DataArchiveJobStatus};
use crate::services::data_change_reconciler::DataChangeReconciler;
use crate::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator;
use tt_domain::errors::DomainError;

pub use job::DataArchiveJobRegistry;
#[cfg(test)]
pub(crate) use job::MAX_RETAINED_TERMINAL_JOBS;
pub(crate) use job::{DataArchiveJobHandle, ExportCompletionDecision};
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

#[derive(Clone, Copy)]
pub(super) enum RegistryRetention {
    RetainForPolling,
    RemoveOnFinish,
}

struct UnregisterJobOnDrop {
    jobs: Weak<DataArchiveJobRegistry>,
    job_id: String,
}

impl Drop for UnregisterJobOnDrop {
    fn drop(&mut self) {
        if let Some(jobs) = self.jobs.upgrade() {
            jobs.remove(&self.job_id);
        }
    }
}

struct PruneTerminalJobsOnDrop {
    jobs: Weak<DataArchiveJobRegistry>,
}

impl Drop for PruneTerminalJobsOnDrop {
    fn drop(&mut self) {
        if let Some(jobs) = self.jobs.upgrade() {
            jobs.prune_evictable_terminal_jobs();
        }
    }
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
    pending_export_cleanups: Arc<artifact::PendingExportCleanups>,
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
            pending_export_cleanups: Arc::new(artifact::PendingExportCleanups::default()),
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
        let jobs = Arc::downgrade(&self.jobs);

        runtime.clone().spawn(async move {
            let _prune_on_drop = PruneTerminalJobsOnDrop { jobs };
            let _ = job.mark_running("starting", "Import job started");
            if job.is_cancel_requested() {
                let _ = job.mark_cancelled();
                files.cleanup_directory(&workspace_root);
                return;
            }
            let guard = tokio::select! {
                biased;
                () = job.cancelled() => {
                    let _ = job.mark_cancelled();
                    files.cleanup_directory(&workspace_root);
                    return;
                }
                prepare_result = storage_maintenance.prepare_archive(true) => {
                    match prepare_result {
                        Ok(guard) => {
                            if job.is_cancel_requested() {
                                drop(guard);
                                let _ = job.mark_cancelled();
                                files.cleanup_directory(&workspace_root);
                                return;
                            }
                            guard
                        }
                        Err(error) => {
                            if job.is_cancel_requested() || is_cancelled_error(&error) {
                                let _ = job.mark_cancelled();
                            } else {
                                let _ = job.mark_failed(&error.to_string());
                            }
                            files.cleanup_directory(&workspace_root);
                            return;
                        }
                    }
                }
            };

            let blocking_job = job.clone();
            let blocking_result = runtime
                .spawn_blocking(move || {
                    let _guard = guard;
                    if blocking_job.is_cancel_requested() {
                        return Err(
                            tt_domain::models::data_archive::DataArchiveImportFailure::new(
                                DomainError::cancelled("Job cancelled"),
                                tt_domain::models::data_archive::DataArchiveLocalMutationSummary::default(),
                            ),
                        );
                    }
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
            RegistryRetention::RetainForPolling,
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
        let _ = self.spawn_user_backup_export_job(
            job_id.clone(),
            target,
            RegistryRetention::RetainForPolling,
        )?;
        Ok(job_id)
    }

    pub(super) fn spawn_user_backup_export_job(
        &self,
        job_id: String,
        target: UserBackupArchiveTarget,
        retention: RegistryRetention,
    ) -> Result<SpawnedExportJob, DomainError> {
        let output_path = target.request.output_path.clone();
        let file_name = target.file_name;
        let request = target.request;
        let executor = self.executor.clone();
        self.spawn_export_job(
            job_id,
            output_path.clone(),
            retention,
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
        retention: RegistryRetention,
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
        let jobs = Arc::downgrade(&self.jobs);
        let task_job = job.clone();

        let task_handle = runtime.clone().spawn(async move {
            let _unregister_on_drop =
                matches!(retention, RegistryRetention::RemoveOnFinish).then(|| {
                    UnregisterJobOnDrop {
                        jobs: jobs.clone(),
                        job_id: job_id.clone(),
                    }
                });
            let _prune_on_drop = matches!(retention, RegistryRetention::RetainForPolling)
                .then(|| PruneTerminalJobsOnDrop { jobs });

            let _ = task_job.mark_running("starting", "Export job started");
            if task_job.is_cancel_requested() {
                let _ = task_job.mark_cancelled();
                return Err(DomainError::cancelled("Job cancelled"));
            }

            let guard = tokio::select! {
                biased;
                () = task_job.cancelled() => {
                    let _ = task_job.mark_cancelled();
                    return Err(DomainError::cancelled("Job cancelled"));
                }
                prepare_result = storage_maintenance.prepare_archive(false) => {
                    match prepare_result {
                        Ok(guard) => {
                            if task_job.is_cancel_requested() {
                                drop(guard);
                                let _ = task_job.mark_cancelled();
                                return Err(DomainError::cancelled("Job cancelled"));
                            }
                            guard
                        }
                        Err(error) => {
                            let cancelled =
                                task_job.is_cancel_requested() || is_cancelled_error(&error);
                            if cancelled {
                                let _ = task_job.mark_cancelled();
                            } else {
                                let _ = task_job.mark_failed(&error.to_string());
                            }
                            return Err(if cancelled {
                                DomainError::cancelled("Job cancelled")
                            } else {
                                error
                            });
                        }
                    }
                }
            };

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
                    match task_job
                        .try_complete_export(report.file_name.clone(), report.archive_path.clone())
                    {
                        Ok(ExportCompletionDecision::Completed) => Ok(report),
                        Ok(ExportCompletionDecision::CancelledNeedsCleanup) => {
                            let cleanup_files = files.clone();
                            let cleanup_path = report.archive_path.clone();
                            let cleanup_result = runtime
                                .spawn_blocking(move || cleanup_files.cleanup_export(&cleanup_path))
                                .await;
                            match cleanup_result {
                                Ok(Ok(())) | Ok(Err(DomainError::NotFound(_))) => {
                                    let _ = task_job.mark_cancelled();
                                    Err(DomainError::cancelled("Job cancelled"))
                                }
                                Ok(Err(error)) => {
                                    let message = format!(
                                        "Export cancelled, but failed to remove archive {}: {}",
                                        report.archive_path.display(),
                                        error
                                    );
                                    tracing::warn!(
                                        job_id = %job_id,
                                        path = %report.archive_path.display(),
                                        error = %error,
                                        "Failed to remove archive after late export cancellation"
                                    );
                                    let _ = task_job.mark_failed(&message);
                                    Err(DomainError::InternalError(message))
                                }
                                Err(join_error) => {
                                    let message = format!(
                                        "Export cancelled, but cleanup task failed for {}: {}",
                                        report.archive_path.display(),
                                        join_error
                                    );
                                    tracing::warn!(
                                        job_id = %job_id,
                                        path = %report.archive_path.display(),
                                        error = %join_error,
                                        "Late export cancellation cleanup task failed"
                                    );
                                    let _ = task_job.mark_failed(&message);
                                    Err(DomainError::InternalError(message))
                                }
                            }
                        }
                        Ok(ExportCompletionDecision::AlreadyTerminal) => {
                            Err(DomainError::cancelled("Job cancelled"))
                        }
                        Err(error) => {
                            let cleanup_files = files.clone();
                            let cleanup_path = report.archive_path.clone();
                            let _ = runtime
                                .spawn_blocking(move || cleanup_files.cleanup_export(&cleanup_path))
                                .await;
                            Err(error)
                        }
                    }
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
