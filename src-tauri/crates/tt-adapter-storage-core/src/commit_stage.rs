//! Bounded byte commits: session ownership, received files and cleanup.

use std::collections::HashMap;
use std::fs as std_fs;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::fs;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tt_contracts::byte_commit::CommitBegin;
use tt_domain::errors::DomainError;
use uuid::Uuid;

const MAX_ACTIVE_SESSIONS: usize = 8;

/// Shared by the receivers owned by one page. The host advances it on navigation.
#[derive(Default)]
pub struct PageGeneration(AtomicU64);

impl PageGeneration {
    pub fn advance(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    pub fn current(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct CommitSession<M> {
    pub stage: CommitStage,
    pub metadata: M,
}

struct ActiveSession<M> {
    session: Arc<Mutex<Option<CommitSession<M>>>>,
    permit: OwnedSemaphorePermit,
    generation: u64,
}

pub struct CommitSessions<M> {
    directory: PathBuf,
    max_frame_bytes: u64,
    memory_buffer_limit: usize,
    page: Arc<PageGeneration>,
    capacity: Arc<Semaphore>,
    active: Mutex<HashMap<Uuid, ActiveSession<M>>>,
}

impl<M> CommitSessions<M> {
    pub fn new(directory: PathBuf, page: Arc<PageGeneration>, max_frame_bytes: u64) -> Self {
        Self::with_memory_buffer(directory, page, max_frame_bytes, 0)
    }

    /// Buffers payloads up to `memory_buffer_limit` bytes in memory to avoid `.partial`
    /// write/readback amplification for small documents, spilling to disk transparently when exceeded.
    pub fn with_memory_buffer(
        directory: PathBuf,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
        memory_buffer_limit: usize,
    ) -> Self {
        Self {
            directory,
            max_frame_bytes,
            memory_buffer_limit,
            page,
            capacity: Arc::new(Semaphore::new(MAX_ACTIVE_SESSIONS)),
            active: Mutex::new(HashMap::new()),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Called at startup, before accepting commits. Orphans do not affect published data.
    pub async fn cleanup_orphans(&self) {
        if let Err(error) = fs::remove_dir_all(&self.directory).await
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.directory.display(), %error, "Failed to clean commit staging");
        }
    }

    pub async fn begin(&self, metadata: M) -> Result<CommitBegin, DomainError> {
        let generation = self.page.current();
        self.reclaim_stale().await;
        let permit = self
            .capacity
            .clone()
            .acquire_owned()
            .await
            .expect("Commit session admission is never closed");
        if generation != self.page.current() {
            return Err(expired_page());
        }
        let id = Uuid::new_v4();
        let path = self.directory.join(format!("{id}.partial"));
        let stage = if self.memory_buffer_limit > 0 {
            CommitStage::in_memory(path, self.memory_buffer_limit)
        } else {
            let directory = self.directory.clone();
            tokio::task::spawn_blocking(move || {
                std_fs::create_dir_all(&directory)
                    .map_err(|error| stage_error(&directory, "create directory for", error))?;
                CommitStage::create_file_blocking(path)
            })
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Commit stage create task failed: {error}"))
            })??
        };
        self.active.lock().await.insert(
            id,
            ActiveSession {
                session: Arc::new(Mutex::new(Some(CommitSession { stage, metadata }))),
                permit,
                generation,
            },
        );
        Ok(CommitBegin {
            session_id: id.to_string(),
            max_frame_bytes: self.max_frame_bytes,
        })
    }

    async fn reclaim_stale(&self) {
        let expired: Vec<_> = {
            let mut active = self.active.lock().await;
            let generation = self.page.current();
            active
                .extract_if(|_, entry| entry.generation != generation)
                .map(|(_, entry)| {
                    drop(entry.permit);
                    entry.session
                })
                .collect()
        };
        // Capacity is already returned. Let in-flight appends finish before closing
        // their file; leftover-file cleanup must not decide whether a new save succeeds.
        for entry in expired {
            let session = entry
                .lock()
                .await
                .take()
                .expect("reclaimed commit session must be active");
            let path = session.stage.path.clone();
            drop(session);
            cleanup_stage(&path).await;
        }
    }

    pub async fn append(
        &self,
        id: &str,
        offset: u64,
        bytes: &[u8],
        on_accepted: impl FnOnce(&mut M),
    ) -> Result<u64, DomainError> {
        let session = self
            .active
            .lock()
            .await
            .get(&session_id(id)?)
            .map(|active| active.session.clone())
            .ok_or_else(|| missing_session(id))?;
        let mut active = session.lock().await;
        let session = active.as_mut().ok_or_else(|| missing_session(id))?;
        if bytes.is_empty() || bytes.len() as u64 > self.max_frame_bytes {
            return Err(DomainError::InvalidData(format!(
                "Commit frame must contain 1..={} bytes",
                self.max_frame_bytes
            )));
        }
        let accepted = session.stage.append(offset, bytes).await?;
        on_accepted(&mut session.metadata);
        Ok(accepted)
    }

    pub async fn finish<T, F: Future<Output = Result<T, DomainError>>>(
        &self,
        id: &str,
        expected_size: u64,
        publish: impl FnOnce(CommitSession<M>) -> F,
    ) -> Result<T, DomainError> {
        let mut session = self.take(id).await?.ok_or_else(|| missing_session(id))?;
        let path = session.stage.path.clone();
        let publish_path = session.stage.publish_path();
        let touched_stage_file = session.stage.has_disk_file();
        let result = async {
            session.stage.validate_size(expected_size).await?;
            publish(session).await
        }
        .await;
        // Cleanup cannot change a confirmed publication or replace its original error.
        if touched_stage_file {
            cleanup_stage(&path).await;
        }
        cleanup_stage(&publish_path).await;
        result
    }

    pub async fn abort(&self, id: &str) -> Result<(), DomainError> {
        if let Some(session) = self.take(id).await? {
            let touched_stage_file = session.stage.has_disk_file();
            let path = session.stage.path.clone();
            drop(session);
            if touched_stage_file {
                remove_stage(&path).await?;
            }
        }
        Ok(())
    }

    async fn take(&self, id: &str) -> Result<Option<CommitSession<M>>, DomainError> {
        let Some(ActiveSession {
            session, permit, ..
        }) = self.active.lock().await.remove(&session_id(id)?)
        else {
            return Ok(None);
        };
        // The limit covers receiving sessions, not validation and publication after claim.
        drop(permit);
        Ok(Some(
            session
                .lock()
                .await
                .take()
                .expect("claimed commit session must be active"),
        ))
    }
}

async fn remove_stage(path: &Path) -> Result<(), DomainError> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(stage_error(path, "remove", error)),
    }
}

async fn cleanup_stage(path: &Path) {
    if let Err(error) = remove_stage(path).await {
        tracing::warn!(%error, "Failed to clean commit stage");
    }
}

fn session_id(id: &str) -> Result<Uuid, DomainError> {
    Uuid::parse_str(id).map_err(|_| DomainError::InvalidData("Invalid commit session id".into()))
}

fn missing_session(id: &str) -> DomainError {
    DomainError::NotFound(format!("Commit session is no longer active: {id}"))
}

fn expired_page() -> DomainError {
    DomainError::Cancelled("Commit belongs to a previous page".into())
}

enum StageBacking {
    Memory { bytes: Vec<u8>, limit: usize },
    File(Option<std_fs::File>),
}

pub struct CommitStage {
    pub(crate) path: PathBuf,
    backing: StageBacking,
    pub(crate) accepted_offset: u64,
}

impl CommitStage {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn publish_path(&self) -> PathBuf {
        self.path.with_extension("publish")
    }

    pub fn has_disk_file(&self) -> bool {
        matches!(self.backing, StageBacking::File(_))
    }

    pub async fn take_bytes_async(
        self,
        join_error: impl FnOnce(tokio::task::JoinError) -> DomainError,
    ) -> Result<Vec<u8>, DomainError> {
        tokio::task::spawn_blocking(move || self.take_bytes_blocking())
            .await
            .map_err(join_error)?
    }

    /// Consumes the stage and returns its full bytes without disk readback when kept in memory.
    pub fn take_bytes_blocking(self) -> Result<Vec<u8>, DomainError> {
        match self.backing {
            StageBacking::Memory { bytes, .. } => Ok(bytes),
            StageBacking::File(file) => {
                drop(file);
                std_fs::read(&self.path).map_err(|error| stage_error(&self.path, "read", error))
            }
        }
    }

    /// Extracts the underlying file handle for disk-backed stages (e.g. direct `persist_file_blocking`).
    pub fn into_std_file(mut self) -> Option<std_fs::File> {
        match &mut self.backing {
            StageBacking::File(file) => file.take(),
            StageBacking::Memory { .. } => None,
        }
    }

    fn in_memory(path: PathBuf, limit: usize) -> Self {
        Self {
            path,
            backing: StageBacking::Memory {
                bytes: Vec::new(),
                limit,
            },
            accepted_offset: 0,
        }
    }

    fn create_file_blocking(path: PathBuf) -> Result<Self, DomainError> {
        let file = std_fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|error| stage_error(&path, "create", error))?;
        Ok(Self {
            path,
            backing: StageBacking::File(Some(file)),
            accepted_offset: 0,
        })
    }

    async fn append(&mut self, offset: u64, bytes: &[u8]) -> Result<u64, DomainError> {
        if offset != self.accepted_offset {
            return Err(DomainError::InvalidData(format!(
                "Commit offset mismatch: expected {}, got {offset}",
                self.accepted_offset
            )));
        }

        let spill_buffered = match &mut self.backing {
            StageBacking::Memory {
                bytes: buffered,
                limit,
            } => {
                if buffered.len().saturating_add(bytes.len()) <= *limit {
                    buffered.extend_from_slice(bytes);
                    self.accepted_offset += bytes.len() as u64;
                    return Ok(self.accepted_offset);
                }
                Some(std::mem::take(buffered))
            }
            StageBacking::File(_) => None,
        };

        let chunk = bytes.to_vec();
        let path = self.path.clone();

        if let Some(buffered) = spill_buffered {
            let file = tokio::task::spawn_blocking(move || {
                if let Some(parent) = path.parent() {
                    std_fs::create_dir_all(parent)
                        .map_err(|error| stage_error(parent, "create directory for", error))?;
                }
                let mut file = std_fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&path)
                    .map_err(|error| stage_error(&path, "create", error))?;
                if !buffered.is_empty() {
                    file.write_all(&buffered)
                        .map_err(|error| stage_error(&path, "append", error))?;
                }
                file.write_all(&chunk)
                    .map_err(|error| stage_error(&path, "append", error))?;
                Ok::<std_fs::File, DomainError>(file)
            })
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Commit stage spill task failed: {error}"))
            })??;
            self.backing = StageBacking::File(Some(file));
            self.accepted_offset += bytes.len() as u64;
            return Ok(self.accepted_offset);
        }

        let StageBacking::File(slot) = &mut self.backing else {
            unreachable!("memory backing returned or spilled above");
        };
        let mut file = slot
            .take()
            .ok_or_else(|| DomainError::InternalError("Commit stage file already closed".into()))?;
        let (file, write_result) = tokio::task::spawn_blocking(move || {
            let result = file
                .write_all(&chunk)
                .map_err(|error| stage_error(&path, "append", error));
            (file, result)
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Commit stage append task failed: {error}"))
        })?;
        *slot = Some(file);
        write_result?;
        self.accepted_offset += bytes.len() as u64;
        Ok(self.accepted_offset)
    }

    async fn validate_size(&mut self, expected_size: u64) -> Result<(), DomainError> {
        let actual_size = match &mut self.backing {
            StageBacking::Memory { bytes, .. } => bytes.len() as u64,
            StageBacking::File(slot) => {
                let mut file = slot.take().ok_or_else(|| {
                    DomainError::InternalError("Commit stage file already closed".into())
                })?;
                let path = self.path.clone();
                let (file, stat_result) = tokio::task::spawn_blocking(move || {
                    let result = file
                        .flush()
                        .map_err(|error| stage_error(&path, "flush", error))
                        .and_then(|()| {
                            file.metadata()
                                .map(|meta| meta.len())
                                .map_err(|error| stage_error(&path, "stat", error))
                        });
                    (file, result)
                })
                .await
                .map_err(|error| {
                    DomainError::InternalError(format!("Commit stage stat task failed: {error}"))
                })?;
                *slot = Some(file);
                stat_result?
            }
        };
        if expected_size != self.accepted_offset || actual_size != self.accepted_offset {
            return Err(DomainError::InvalidData(format!(
                "Commit size mismatch: expected {expected_size}, accepted {}, staged {actual_size}",
                self.accepted_offset
            )));
        }
        Ok(())
    }
}

fn stage_error(path: &std::path::Path, operation: &str, error: std::io::Error) -> DomainError {
    DomainError::InternalError(format!(
        "Failed to {operation} commit stage {}: {error}",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn advertised_frame_budget_is_enforced_without_consuming_rejected_bytes() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let sessions = CommitSessions::new(temp.path().to_path_buf(), Arc::default(), 4);
        let begin = sessions.begin(()).await.unwrap();
        assert!(
            sessions
                .append(&begin.session_id, 0, b"large", |()| {})
                .await
                .is_err()
        );
        let accepted = sessions
            .append(&begin.session_id, 0, b"fits", |()| {})
            .await
            .unwrap();
        assert_eq!(accepted, begin.max_frame_bytes);
        sessions.abort(&begin.session_id).await.unwrap();
    }

    #[tokio::test]
    async fn page_reload_reclaims_receivers_without_cancelling_publication() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();
        let page = Arc::new(PageGeneration::default());
        let sessions = Arc::new(CommitSessions::new(
            root.join("staging"),
            page.clone(),
            4 * 1024 * 1024,
        ));
        let publishing = sessions.begin(()).await.unwrap().session_id;
        sessions
            .append(&publishing, 0, b"saved", |()| {})
            .await
            .unwrap();
        let target = root.join("published");
        let (claimed, claimed_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let publisher = {
            let sessions = sessions.clone();
            let target = target.clone();
            tokio::spawn(async move {
                sessions
                    .finish(&publishing, 5, |session| async move {
                        let path = session.stage.path.clone();
                        drop(session);
                        claimed.send(()).unwrap();
                        release_rx.await.unwrap();
                        fs::rename(path, target).await.unwrap();
                        Ok(())
                    })
                    .await
            })
        };
        claimed_rx.await.unwrap();

        let mut receiving = Vec::new();
        for _ in 0..MAX_ACTIVE_SESSIONS {
            receiving.push(sessions.begin(()).await.unwrap().session_id);
        }
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let queued = {
            let sessions = sessions.clone();
            tokio::spawn(async move {
                started.send(()).unwrap();
                sessions.begin(()).await
            })
        };
        // On this current-thread runtime, begin reaches its first await before we resume.
        started_rx.await.unwrap();
        page.advance();
        let current = sessions.begin(()).await.unwrap();
        assert!(matches!(
            queued.await.unwrap(),
            Err(DomainError::Cancelled(_))
        ));
        for id in receiving {
            assert!(matches!(
                sessions.append(&id, 0, b"late", |()| {}).await,
                Err(DomainError::NotFound(_))
            ));
        }
        release.send(()).unwrap();
        publisher.await.unwrap().unwrap();
        assert_eq!(fs::read(target).await.unwrap(), b"saved");
        sessions.abort(&current.session_id).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_commits_above_capacity_all_publish() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();
        let sessions = Arc::new(CommitSessions::new(
            root.join("staging"),
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let count = MAX_ACTIVE_SESSIONS + 1;
        let start = Arc::new(tokio::sync::Barrier::new(count));
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..count {
            let sessions = sessions.clone();
            let start = start.clone();
            let target = root.join(index.to_string());
            tasks.spawn(async move {
                start.wait().await;
                let id = sessions.begin(()).await.unwrap().session_id;
                sessions.append(&id, 0, b"saved", |()| {}).await.unwrap();
                sessions
                    .finish(&id, 5, |session| async {
                        let path = session.stage.path.clone();
                        drop(session);
                        fs::rename(path, &target).await.unwrap();
                        Ok(())
                    })
                    .await
                    .unwrap();
                target
            });
        }
        while let Some(result) = tasks.join_next().await {
            assert_eq!(fs::read(result.unwrap()).await.unwrap(), b"saved");
        }
    }

    #[tokio::test]
    async fn commit_cleanup_failure_keeps_published_result() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();
        let sessions = CommitSessions::new(root.join("staging"), Arc::default(), 4 * 1024 * 1024);
        let target = root.join("published");
        let id = sessions.begin(()).await.unwrap().session_id;
        sessions.append(&id, 0, b"saved", |()| {}).await.unwrap();
        sessions
            .finish(&id, 5, |session| async {
                let path = session.stage.path.clone();
                drop(session);
                fs::rename(&path, &target).await.unwrap();
                // A directory cannot be removed as a file: force cleanup to fail after publication.
                fs::create_dir(&path).await.unwrap();
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(fs::read(&target).await.unwrap(), b"saved");
    }

    #[tokio::test]
    async fn memory_buffered_commit_skips_partial_file_until_limit_exceeded() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let staging = temp.path().join("staging");
        let sessions = CommitSessions::with_memory_buffer(staging.clone(), Arc::default(), 64, 8);

        let small = sessions.begin(()).await.unwrap().session_id;
        sessions
            .append(&small, 0, b"12345678", |()| {})
            .await
            .unwrap();
        assert!(!staging.exists(), "small commit should stay in memory");
        let bytes = sessions
            .finish(&small, 8, |session| async move {
                assert!(!session.stage.has_disk_file());
                session.stage.take_bytes_blocking()
            })
            .await
            .unwrap();
        assert_eq!(bytes, b"12345678");

        let spilled = sessions.begin(()).await.unwrap().session_id;
        sessions
            .append(&spilled, 0, b"12345", |()| {})
            .await
            .unwrap();
        assert!(!staging.exists());
        sessions
            .append(&spilled, 5, b"67890", |()| {})
            .await
            .unwrap();
        assert!(staging.exists(), "oversized commit must spill to disk");
        let bytes = sessions
            .finish(&spilled, 10, |session| async move {
                assert!(session.stage.has_disk_file());
                session.stage.take_bytes_blocking()
            })
            .await
            .unwrap();
        assert_eq!(bytes, b"1234567890");
    }
}
