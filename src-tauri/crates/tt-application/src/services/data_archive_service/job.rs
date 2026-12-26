use chrono::Utc;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

use crate::dto::data_archive_dto::{
    DATA_ARCHIVE_ARTIFACT_AVAILABLE, DATA_ARCHIVE_ARTIFACT_DISPOSED, DATA_ARCHIVE_KIND_EXPORT,
    DATA_ARCHIVE_STATE_CANCELLED, DATA_ARCHIVE_STATE_COMPLETED, DATA_ARCHIVE_STATE_FAILED,
    DATA_ARCHIVE_STATE_PENDING, DATA_ARCHIVE_STATE_RUNNING, DataArchiveJobResult,
    DataArchiveJobStatus,
};
use tt_domain::errors::DomainError;
use tt_domain::models::data_archive::DataArchiveLocalMutationSummary;

use super::CompletedExportArchive;

pub(crate) const MAX_RETAINED_TERMINAL_JOBS: usize = 32;

static TERMINAL_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_terminal_seq() -> u64 {
    TERMINAL_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn is_terminal_state(state: &str) -> bool {
    matches!(
        state,
        DATA_ARCHIVE_STATE_COMPLETED | DATA_ARCHIVE_STATE_FAILED | DATA_ARCHIVE_STATE_CANCELLED
    )
}

#[derive(Default)]
pub struct DataArchiveJobRegistry {
    jobs: Mutex<HashMap<String, Arc<DataArchiveJobHandle>>>,
}

impl DataArchiveJobRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn insert(
        &self,
        job_id: &str,
        job: Arc<DataArchiveJobHandle>,
    ) -> Result<(), DomainError> {
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| DomainError::InternalError("Failed to lock job registry".to_string()))?;
        jobs.insert(job_id.to_string(), job);
        Self::prune_evictable_terminal_jobs_locked(&mut jobs);
        Ok(())
    }

    pub(crate) fn remove(&self, job_id: &str) {
        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.remove(job_id);
        }
    }

    pub(crate) fn prune_evictable_terminal_jobs(&self) {
        if let Ok(mut jobs) = self.jobs.lock() {
            Self::prune_evictable_terminal_jobs_locked(&mut jobs);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.jobs.lock().map(|jobs| jobs.len()).unwrap_or(0)
    }

    pub(crate) fn get(&self, job_id: &str) -> Result<Arc<DataArchiveJobHandle>, DomainError> {
        let jobs = self
            .jobs
            .lock()
            .map_err(|_| DomainError::InternalError("Failed to lock job registry".to_string()))?;
        jobs.get(job_id)
            .cloned()
            .ok_or_else(|| DomainError::NotFound(format!("Data archive job not found: {}", job_id)))
    }

    pub(crate) fn export_job_entries(&self) -> Vec<(String, Arc<DataArchiveJobHandle>)> {
        let Ok(jobs) = self.jobs.lock() else {
            return Vec::new();
        };
        jobs.iter()
            .filter(|(_, job)| job.is_export())
            .map(|(id, job)| (id.clone(), job.clone()))
            .collect()
    }

    pub(crate) fn protected_export_artifact_paths(&self) -> Result<Vec<PathBuf>, DomainError> {
        let jobs = self
            .jobs
            .lock()
            .map_err(|_| DomainError::InternalError("Failed to lock job registry".to_string()))?;
        let handles = jobs.values().cloned().collect::<Vec<_>>();
        drop(jobs);

        let mut paths = Vec::new();
        for job in handles {
            if let Some(path) = job.protected_export_artifact_path()? {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    fn prune_evictable_terminal_jobs_locked(jobs: &mut HashMap<String, Arc<DataArchiveJobHandle>>) {
        let mut evictable: Vec<(u64, String)> = jobs
            .iter()
            .filter_map(|(id, job)| job.evictable_terminal_seq().map(|seq| (seq, id.clone())))
            .collect();
        if evictable.len() <= MAX_RETAINED_TERMINAL_JOBS {
            return;
        }
        evictable.sort_unstable_by_key(|(seq, _)| *seq);
        let to_evict = evictable.len() - MAX_RETAINED_TERMINAL_JOBS;
        for (_, job_id) in evictable.into_iter().take(to_evict) {
            jobs.remove(&job_id);
        }
    }
}

impl Drop for DataArchiveJobRegistry {
    fn drop(&mut self) {
        if let Ok(jobs) = self.jobs.get_mut() {
            for job in jobs.values() {
                job.request_cancel();
            }
        }
    }
}

struct JobInner {
    status: DataArchiveJobStatus,
    export_artifact_path: Option<PathBuf>,
    cancel_requested: bool,
    terminal_seq: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportCompletionDecision {
    Completed,
    CancelledNeedsCleanup,
    AlreadyTerminal,
}

pub(crate) struct DataArchiveJobHandle {
    is_export: bool,
    inner: Mutex<JobInner>,
    // Lock-free mirror of `inner.cancel_requested` for hot streaming loops;
    // written ONLY while holding `inner` (`Release`) and read via `Acquire`.
    cancel_requested_flag: AtomicBool,
    // Async wakeup mirror of `inner.cancel_requested` for cancellable `.await` points
    // such as `prepare_archive`; cancelled ONLY while holding `inner`.
    cancel_token: CancellationToken,
}

impl DataArchiveJobHandle {
    pub(crate) fn new(job_id: &str, kind: &str) -> Self {
        Self {
            is_export: kind == DATA_ARCHIVE_KIND_EXPORT,
            inner: Mutex::new(JobInner {
                status: DataArchiveJobStatus {
                    job_id: job_id.to_string(),
                    kind: kind.to_string(),
                    state: DATA_ARCHIVE_STATE_PENDING.to_string(),
                    stage: "queued".to_string(),
                    progress_percent: 0.0,
                    message: "Job queued".to_string(),
                    result: None,
                    error: None,
                    local_applied: None,
                    reconcile_error: None,
                    started_at: Utc::now().to_rfc3339(),
                    finished_at: None,
                },
                export_artifact_path: None,
                cancel_requested: false,
                terminal_seq: None,
            }),
            cancel_requested_flag: AtomicBool::new(false),
            cancel_token: CancellationToken::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_export(job_id: &str, artifact_path: PathBuf) -> Self {
        let handle = Self::new(job_id, DATA_ARCHIVE_KIND_EXPORT);
        let _ = handle.set_export_artifact_path(artifact_path);
        handle
    }

    pub(crate) fn set_export_artifact_path(
        &self,
        artifact_path: PathBuf,
    ) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        if !is_terminal_state(&inner.status.state) && !inner.cancel_requested {
            inner.export_artifact_path = Some(artifact_path);
        }
        Ok(())
    }

    pub(crate) fn is_export(&self) -> bool {
        self.is_export
    }

    pub(crate) fn snapshot(&self) -> Result<DataArchiveJobStatus, DomainError> {
        let inner = self.lock_inner()?;
        Ok(inner.status.clone())
    }

    pub(crate) fn mark_running(&self, stage: &str, message: &str) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        if is_terminal_state(&inner.status.state) {
            return Ok(());
        }
        inner.status.state = DATA_ARCHIVE_STATE_RUNNING.to_string();
        inner.status.stage = stage.to_string();
        if !inner.cancel_requested {
            inner.status.message = message.to_string();
        }
        inner.status.progress_percent = inner.status.progress_percent.clamp(0.0, 100.0);
        inner.status.error = None;
        Ok(())
    }

    pub(crate) fn update_progress(
        &self,
        stage: &str,
        progress_percent: f32,
        message: &str,
    ) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        if inner.status.state == DATA_ARCHIVE_STATE_PENDING {
            inner.status.state = DATA_ARCHIVE_STATE_RUNNING.to_string();
        }
        if inner.status.state != DATA_ARCHIVE_STATE_RUNNING {
            return Ok(());
        }
        inner.status.stage = stage.to_string();
        inner.status.progress_percent = progress_percent.clamp(0.0, 100.0);
        if !inner.cancel_requested {
            inner.status.message = message.to_string();
        }
        Ok(())
    }

    pub(crate) fn mark_completed_import(
        &self,
        source_users: Vec<String>,
        target_user: String,
    ) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        if is_terminal_state(&inner.status.state) {
            return Ok(());
        }
        inner.export_artifact_path = None;
        inner.status.state = DATA_ARCHIVE_STATE_COMPLETED.to_string();
        inner.status.stage = "completed".to_string();
        inner.status.progress_percent = 100.0;
        inner.status.message = "Import completed".to_string();
        inner.status.result = Some(DataArchiveJobResult {
            source_users,
            target_user: Some(target_user),
            file_name: None,
            archive_path: None,
            artifact_state: None,
        });
        inner.status.error = None;
        inner.status.local_applied = None;
        inner.status.reconcile_error = None;
        inner.status.finished_at = Some(Utc::now().to_rfc3339());
        inner.terminal_seq = Some(next_terminal_seq());
        Ok(())
    }

    /// Atomically arbitrates export completion against cancellation under the single job lock.
    ///
    /// - `Completed`: published permanently as `COMPLETED + AVAILABLE`.
    /// - `CancelledNeedsCleanup`: cancellation was requested before completion; the job stays
    ///   `RUNNING` (with `archive_path` still protected) until physical cleanup completes and
    ///   publishes `CANCELLED` or `FAILED`.
    /// - `AlreadyTerminal`: job already reached a terminal state.
    pub(crate) fn try_complete_export(
        &self,
        file_name: String,
        archive_path: PathBuf,
    ) -> Result<ExportCompletionDecision, DomainError> {
        let mut inner = self.lock_inner()?;
        if is_terminal_state(&inner.status.state) {
            return Ok(ExportCompletionDecision::AlreadyTerminal);
        }
        if inner.cancel_requested {
            inner.status.state = DATA_ARCHIVE_STATE_RUNNING.to_string();
            inner.status.stage = "cancelling".to_string();
            inner.status.message = "Cleaning up cancelled export".to_string();
            inner.export_artifact_path = Some(archive_path);
            return Ok(ExportCompletionDecision::CancelledNeedsCleanup);
        }
        inner.export_artifact_path = Some(archive_path.clone());
        inner.status.state = DATA_ARCHIVE_STATE_COMPLETED.to_string();
        inner.status.stage = "completed".to_string();
        inner.status.progress_percent = 100.0;
        inner.status.message = "Export completed".to_string();
        inner.status.result = Some(DataArchiveJobResult {
            source_users: Vec::new(),
            target_user: None,
            file_name: Some(file_name),
            archive_path: Some(archive_path.to_string_lossy().to_string()),
            artifact_state: Some(DATA_ARCHIVE_ARTIFACT_AVAILABLE.to_string()),
        });
        inner.status.error = None;
        inner.status.local_applied = None;
        inner.status.reconcile_error = None;
        inner.status.finished_at = Some(Utc::now().to_rfc3339());
        inner.terminal_seq = Some(next_terminal_seq());
        Ok(ExportCompletionDecision::Completed)
    }

    pub(crate) fn mark_failed(&self, error_message: &str) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        if is_terminal_state(&inner.status.state) {
            return Ok(());
        }
        inner.export_artifact_path = None;
        inner.status.state = DATA_ARCHIVE_STATE_FAILED.to_string();
        inner.status.stage = "failed".to_string();
        inner.status.message = "Job failed".to_string();
        inner.status.result = None;
        inner.status.error = Some(error_message.to_string());
        inner.status.local_applied = None;
        inner.status.reconcile_error = None;
        inner.status.finished_at = Some(Utc::now().to_rfc3339());
        inner.terminal_seq = Some(next_terminal_seq());
        Ok(())
    }

    pub(crate) fn mark_failed_after_local_mutation(
        &self,
        error_message: &str,
        local_applied: DataArchiveLocalMutationSummary,
        reconcile_error: Option<String>,
    ) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        if is_terminal_state(&inner.status.state) {
            return Ok(());
        }
        inner.export_artifact_path = None;
        inner.status.state = DATA_ARCHIVE_STATE_FAILED.to_string();
        inner.status.stage = "failed".to_string();
        inner.status.message = "Job failed".to_string();
        inner.status.result = None;
        inner.status.error = Some(error_message.to_string());
        inner.status.local_applied = Some(local_applied.into());
        inner.status.reconcile_error = reconcile_error;
        inner.status.finished_at = Some(Utc::now().to_rfc3339());
        inner.terminal_seq = Some(next_terminal_seq());
        Ok(())
    }

    pub(crate) fn mark_cancelled(&self) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        if is_terminal_state(&inner.status.state) {
            return Ok(());
        }
        apply_cancelled_locked(&mut inner);
        Ok(())
    }

    pub(crate) fn mark_cancelled_after_local_mutation(
        &self,
        local_applied: DataArchiveLocalMutationSummary,
        reconcile_error: Option<String>,
    ) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        if is_terminal_state(&inner.status.state) {
            return Ok(());
        }
        inner.export_artifact_path = None;
        inner.status.state = DATA_ARCHIVE_STATE_CANCELLED.to_string();
        inner.status.stage = "cancelled".to_string();
        inner.status.message = "Job cancelled".to_string();
        inner.status.result = None;
        inner.status.error = None;
        inner.status.local_applied = Some(local_applied.into());
        inner.status.reconcile_error = reconcile_error;
        inner.status.finished_at = Some(Utc::now().to_rfc3339());
        inner.terminal_seq = Some(next_terminal_seq());
        Ok(())
    }

    pub(crate) fn mark_export_artifact_disposed(&self) -> Result<(), DomainError> {
        let mut inner = self.lock_inner()?;
        inner.export_artifact_path = None;
        if let Some(result) = inner.status.result.as_mut()
            && result.artifact_state.as_deref() != Some(DATA_ARCHIVE_ARTIFACT_DISPOSED)
        {
            result.artifact_state = Some(DATA_ARCHIVE_ARTIFACT_DISPOSED.to_string());
            inner.terminal_seq = Some(next_terminal_seq());
        }
        Ok(())
    }

    pub(super) fn claim_export_artifact(
        &self,
        job_id: &str,
    ) -> Result<CompletedExportArchive, DomainError> {
        let mut inner = self.lock_inner()?;
        if inner.status.kind != DATA_ARCHIVE_KIND_EXPORT
            || inner.status.state != DATA_ARCHIVE_STATE_COMPLETED
        {
            return Err(DomainError::InvalidData(format!(
                "Export job is not completed: {job_id}"
            )));
        }
        let result = inner.status.result.as_ref().ok_or_else(|| {
            DomainError::InvalidData(format!("Export job has no result: {job_id}"))
        })?;
        match result.artifact_state.as_deref() {
            Some(DATA_ARCHIVE_ARTIFACT_AVAILABLE) => {}
            Some(DATA_ARCHIVE_ARTIFACT_DISPOSED) => {
                return Err(DomainError::InvalidData(format!(
                    "Export archive has already been handled: {job_id}"
                )));
            }
            state => {
                return Err(DomainError::InvalidData(format!(
                    "Invalid export artifact state for {job_id}: {state:?}"
                )));
            }
        }
        let file_name = result.file_name.clone().ok_or_else(|| {
            DomainError::InvalidData(format!("Export job has no file name: {job_id}"))
        })?;
        let archive_path = inner.export_artifact_path.take().ok_or_else(|| {
            DomainError::InvalidData(format!("Export archive is already being handled: {job_id}"))
        })?;
        Ok(CompletedExportArchive {
            archive_path,
            file_name,
        })
    }

    /// Atomically cancels an active export job OR claims and disposes an unclaimed completed
    /// export artifact under the single job lock.
    pub(super) fn discard_export_or_cancel(
        &self,
        job_id: &str,
    ) -> Result<Option<PathBuf>, DomainError> {
        let mut inner = self.lock_inner()?;
        if inner.status.kind != DATA_ARCHIVE_KIND_EXPORT {
            return Err(DomainError::InvalidData(format!(
                "Job is not an export job: {job_id}"
            )));
        }
        match inner.status.state.as_str() {
            DATA_ARCHIVE_STATE_PENDING | DATA_ARCHIVE_STATE_RUNNING => {
                self.request_cancel_locked(&mut inner);
                Ok(None)
            }
            DATA_ARCHIVE_STATE_COMPLETED => {
                let claimed = inner.export_artifact_path.take();
                if claimed.is_some()
                    && let Some(result) = inner.status.result.as_mut()
                    && result.artifact_state.as_deref() != Some(DATA_ARCHIVE_ARTIFACT_DISPOSED)
                {
                    result.artifact_state = Some(DATA_ARCHIVE_ARTIFACT_DISPOSED.to_string());
                    inner.terminal_seq = Some(next_terminal_seq());
                }
                Ok(claimed)
            }
            _ => Ok(None),
        }
    }

    pub(crate) fn protected_export_artifact_path(&self) -> Result<Option<PathBuf>, DomainError> {
        let inner = self.lock_inner()?;
        if inner.status.kind != DATA_ARCHIVE_KIND_EXPORT
            || inner.status.state == DATA_ARCHIVE_STATE_FAILED
            || inner.status.state == DATA_ARCHIVE_STATE_CANCELLED
        {
            return Ok(None);
        }

        if let Some(result) = inner.status.result.as_ref() {
            if matches!(
                result.artifact_state.as_deref(),
                Some(DATA_ARCHIVE_ARTIFACT_DISPOSED)
            ) {
                return Ok(None);
            }
            if inner.status.state == DATA_ARCHIVE_STATE_COMPLETED {
                return Ok(result.archive_path.as_ref().map(PathBuf::from));
            }
        }

        Ok(inner.export_artifact_path.clone())
    }

    pub(crate) fn request_cancel(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            if is_terminal_state(&inner.status.state) {
                return;
            }
            self.request_cancel_locked(&mut inner);
        }
    }

    pub(crate) fn is_cancel_requested(&self) -> bool {
        self.cancel_requested_flag.load(Ordering::Acquire)
    }

    pub(crate) fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.cancel_token.cancelled()
    }

    fn request_cancel_locked(&self, inner: &mut JobInner) {
        if inner.cancel_requested {
            return;
        }
        inner.cancel_requested = true;
        self.cancel_requested_flag.store(true, Ordering::Release);
        self.cancel_token.cancel();
        inner.status.message = "Cancellation requested".to_string();
    }

    fn evictable_terminal_seq(&self) -> Option<u64> {
        let inner = self.inner.lock().ok()?;
        let seq = inner.terminal_seq?;
        match inner.status.state.as_str() {
            DATA_ARCHIVE_STATE_FAILED | DATA_ARCHIVE_STATE_CANCELLED => Some(seq),
            DATA_ARCHIVE_STATE_COMPLETED => {
                if inner.status.kind == DATA_ARCHIVE_KIND_EXPORT {
                    let is_disposed = inner
                        .status
                        .result
                        .as_ref()
                        .and_then(|r| r.artifact_state.as_deref())
                        == Some(DATA_ARCHIVE_ARTIFACT_DISPOSED);
                    is_disposed.then_some(seq)
                } else {
                    Some(seq)
                }
            }
            _ => None,
        }
    }

    fn lock_inner(&self) -> Result<MutexGuard<'_, JobInner>, DomainError> {
        self.inner
            .lock()
            .map_err(|_| DomainError::InternalError("Failed to lock job status".to_string()))
    }
}

fn apply_cancelled_locked(inner: &mut JobInner) {
    inner.export_artifact_path = None;
    inner.status.state = DATA_ARCHIVE_STATE_CANCELLED.to_string();
    inner.status.stage = "cancelled".to_string();
    inner.status.message = "Job cancelled".to_string();
    inner.status.result = None;
    inner.status.error = None;
    inner.status.local_applied = None;
    inner.status.reconcile_error = None;
    inner
        .status
        .finished_at
        .get_or_insert_with(|| Utc::now().to_rfc3339());
    inner.terminal_seq.get_or_insert_with(next_terminal_seq);
}
