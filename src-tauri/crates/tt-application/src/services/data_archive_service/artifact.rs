use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use uuid::Uuid;

use crate::dto::data_archive_dto::UserBackupArchiveResult;
use tt_domain::errors::DomainError;

use super::{
    CompletedExportArchive, DataArchiveFileGateway, DataArchiveJobHandle, DataArchiveService,
    RegistryRetention, run_blocking,
};

type CleanupCompletionSignal = Arc<(Mutex<bool>, Condvar)>;

#[derive(Default)]
pub(super) struct PendingExportCleanups {
    next_id: AtomicU64,
    in_flight: Mutex<HashMap<u64, CleanupCompletionSignal>>,
}

impl PendingExportCleanups {
    fn begin(
        self: &Arc<Self>,
        job_id: String,
        files: Arc<dyn DataArchiveFileGateway>,
    ) -> PendingExportCleanupGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, Arc::clone(&done));
        PendingExportCleanupGuard {
            tracker: Arc::clone(self),
            id,
            done,
            job_id,
            path: None,
            files,
        }
    }

    fn wait_all(&self) {
        loop {
            let pending: Vec<CleanupCompletionSignal> = {
                let map = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if map.is_empty() {
                    return;
                }
                map.values().cloned().collect()
            };
            for done in pending {
                let guard = done
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _guard = done
                    .1
                    .wait_while(guard, |finished| !*finished)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
    }
}

struct PendingExportCleanupGuard {
    tracker: Arc<PendingExportCleanups>,
    id: u64,
    done: CleanupCompletionSignal,
    job_id: String,
    path: Option<PathBuf>,
    files: Arc<dyn DataArchiveFileGateway>,
}

impl PendingExportCleanupGuard {
    fn arm(&mut self, path: PathBuf) {
        self.path = Some(path);
    }

    fn run(mut self) {
        if let Some(path) = self.path.take()
            && let Err(error) = self.files.cleanup_export(&path)
            && !matches!(error, DomainError::NotFound(_))
        {
            tracing::warn!(
                job_id = %self.job_id,
                path = %path.display(),
                error = %error,
                "Failed to remove discarded export archive in background cleanup"
            );
        }
    }
}

impl Drop for PendingExportCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take()
            && let Err(error) = self.files.cleanup_export(&path)
            && !matches!(error, DomainError::NotFound(_))
        {
            tracing::warn!(
                job_id = %self.job_id,
                path = %path.display(),
                error = %error,
                "Failed to remove discarded export archive during fallback cleanup drop"
            );
        }
        self.tracker
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
        let mut finished = self
            .done
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *finished = true;
        self.done.1.notify_all();
    }
}

struct CancelJobOnDrop {
    job_id: String,
    job: Arc<DataArchiveJobHandle>,
    files: Arc<dyn DataArchiveFileGateway>,
    armed: bool,
}

impl CancelJobOnDrop {
    fn new(
        job_id: String,
        job: Arc<DataArchiveJobHandle>,
        files: Arc<dyn DataArchiveFileGateway>,
    ) -> Self {
        Self {
            job_id,
            job,
            files,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelJobOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(Some(completed_path)) = self.job.discard_export_or_cancel(&self.job_id)
            && let Err(error) = self.files.cleanup_export(&completed_path)
            && !matches!(error, DomainError::NotFound(_))
        {
            tracing::warn!(
                job_id = %self.job_id,
                path = %completed_path.display(),
                error = %error,
                "Failed to remove completed export archive after dropped backup future"
            );
        }
    }
}

impl DataArchiveService {
    /// Removes the artifact from the available set before opening a native dialog.
    pub fn claim_export_artifact(
        &self,
        job_id: &str,
    ) -> Result<CompletedExportArchive, DomainError> {
        self.jobs.get(job_id)?.claim_export_artifact(job_id)
    }

    /// Delivery consumes an artifact on success, cancellation, and failure alike.
    pub fn finish_export_delivery(&self, job_id: &str) -> Result<(), DomainError> {
        self.jobs.get(job_id)?.mark_export_artifact_disposed()?;
        self.jobs.prune_evictable_terminal_jobs();
        Ok(())
    }

    /// Cancels an active export job or disposes and cleans up an unclaimed completed export.
    pub fn discard_export_job(&self, job_id: &str) -> Result<(), DomainError> {
        let job = self.jobs.get(job_id)?;
        let cleanup_result = if let Some(completed_path) = job.discard_export_or_cancel(job_id)? {
            match self.files.cleanup_export(&completed_path) {
                Ok(()) | Err(DomainError::NotFound(_)) => Ok(()),
                Err(error) => {
                    tracing::warn!(
                        job_id = %job_id,
                        path = %completed_path.display(),
                        error = %error,
                        "Failed to remove discarded export archive"
                    );
                    Err(error)
                }
            }
        } else {
            Ok(())
        };
        self.jobs.prune_evictable_terminal_jobs();
        cleanup_result
    }

    /// Synchronously performs the atomic discard/cancel state transition (never blocks on disk IO)
    /// and, if an unclaimed archive path was taken, schedules physical deletion on the service's
    /// blocking pool, returning an optional `JoinHandle<()>` for deterministic test awaiting.
    pub fn discard_export_job_nonblocking(
        &self,
        job_id: &str,
    ) -> Result<Option<tokio::task::JoinHandle<()>>, DomainError> {
        self.discard_export_job_nonblocking_inner(job_id, || {})
    }

    #[cfg(test)]
    pub(super) fn discard_export_job_nonblocking_with_hook(
        &self,
        job_id: &str,
        after_claim: impl FnOnce(),
    ) -> Result<Option<tokio::task::JoinHandle<()>>, DomainError> {
        self.discard_export_job_nonblocking_inner(job_id, after_claim)
    }

    fn discard_export_job_nonblocking_inner(
        &self,
        job_id: &str,
        after_claim: impl FnOnce(),
    ) -> Result<Option<tokio::task::JoinHandle<()>>, DomainError> {
        // Register in `pending_export_cleanups` BEFORE taking `export_artifact_path` so a
        // concurrent `shutdown_discard_exports()` that observes the path already taken is
        // guaranteed to see this in-flight entry in `wait_all()`.
        let mut cleanup_guard = self
            .pending_export_cleanups
            .begin(job_id.to_string(), self.files.clone());
        let job = self.jobs.get(job_id)?;
        let claimed = job.discard_export_or_cancel(job_id)?;
        self.jobs.prune_evictable_terminal_jobs();
        if let Some(completed_path) = claimed {
            cleanup_guard.arm(completed_path);
            after_claim();
            let handle = self.runtime.spawn_blocking(move || cleanup_guard.run());
            Ok(Some(handle))
        } else {
            Ok(None)
        }
    }

    /// Cancels all active export jobs, synchronously disposes and deletes all unclaimed completed
    /// export archives, and waits for any in-flight background reload cleanups to finish physical
    /// deletion before returning. Already-claimed in-flight deliveries and non-export jobs are
    /// left untouched. Idempotent across repeated calls (e.g., window destruction followed by
    /// process exit).
    pub fn shutdown_discard_exports(&self) {
        for (job_id, job) in self.jobs.export_job_entries() {
            match job.discard_export_or_cancel(&job_id) {
                Ok(Some(completed_path)) => {
                    if let Err(error) = self.files.cleanup_export(&completed_path)
                        && !matches!(error, DomainError::NotFound(_))
                    {
                        tracing::warn!(
                            job_id = %job_id,
                            path = %completed_path.display(),
                            error = %error,
                            "Failed to remove completed export archive during shutdown"
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        job_id = %job_id,
                        error = %error,
                        "Failed to discard export job during shutdown"
                    );
                }
            }
        }
        self.pending_export_cleanups.wait_all();
        self.jobs.prune_evictable_terminal_jobs();
    }

    pub async fn export_user_backup(
        &self,
        handle: String,
        include_secrets: bool,
    ) -> Result<UserBackupArchiveResult, DomainError> {
        let protected_paths = self.jobs.protected_export_artifact_paths()?;
        let files = self.files.clone();
        let target = run_blocking(
            self.runtime.clone(),
            "User backup preparation task join error",
            move || files.prepare_user_backup_archive(&handle, include_secrets, &protected_paths),
        )
        .await?;

        let job_id = Uuid::new_v4().simple().to_string();
        let spawned = self.spawn_user_backup_export_job(
            job_id.clone(),
            target,
            RegistryRetention::RemoveOnFinish,
        )?;
        let mut cancel_on_drop =
            CancelJobOnDrop::new(job_id, spawned.job.clone(), self.files.clone());

        let result = spawned.task_handle.await;
        cancel_on_drop.disarm();

        match result {
            Ok(Ok(report)) => {
                let _ = spawned.job.mark_export_artifact_disposed();
                Ok(UserBackupArchiveResult {
                    file_name: report.file_name,
                    archive_path: report.archive_path.to_string_lossy().to_string(),
                })
            }
            Ok(Err(error)) => Err(error),
            Err(error) => {
                let _ = spawned
                    .job
                    .mark_failed(&format!("User backup export task join error: {error}"));
                Err(DomainError::InternalError(format!(
                    "User backup export task join error: {error}"
                )))
            }
        }
    }
}
