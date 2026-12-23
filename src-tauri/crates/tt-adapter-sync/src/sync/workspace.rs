use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tt_ports::database::{DatabaseFileAccess, DatabaseMaintenanceGuard};
use tt_ports::sync::{SyncPrimaryStorageProjection, SyncProjectedEntry, SyncProjectedMutation};
use ttsync_core::database::namespace_directory;
use ttsync_fs::databases::DatabaseTransfer;

use tokio::io::{AsyncRead, AsyncWriteExt};
use ttsync_client::{ClientWorkspace, WorkspaceWriteError};
use ttsync_contract::manifest::{ManifestEntryV2, ManifestV2};
use ttsync_contract::path::SyncPath;
use ttsync_core::dataset::ResolvedDatasetPolicy;
use ttsync_core::error::SyncError;

use crate::sync::http_client::domain_error_to_sync;
use crate::sync::staging::{StagedPullWorkspace, cleanup_orphan_sync_pull_staging_dirs};
use crate::tt_sync::fs::{
    SkipSyncPathFn, is_retired_sync_path, scan_manifest_with_policy_skipping,
};
use crate::{sync_fs, sync_transfer};

#[derive(Default)]
struct SyncWorkspaceMetrics {
    prepare_sqlite_ms: AtomicU64,
    scan_disk_ms: AtomicU64,
    read_file_calls: AtomicU64,
    read_file_sqlite_calls: AtomicU64,
    read_file_bytes: AtomicU64,
    read_file_cpu_us: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SyncWorkspaceMetricsSnapshot {
    pub(crate) prepare_sqlite_ms: u64,
    pub(crate) scan_disk_ms: u64,
    pub(crate) read_file_calls: u64,
    pub(crate) read_file_sqlite_calls: u64,
    pub(crate) read_file_bytes: u64,
    pub(crate) read_file_cpu_ms: u64,
}

impl SyncWorkspaceMetrics {
    fn snapshot(&self) -> SyncWorkspaceMetricsSnapshot {
        SyncWorkspaceMetricsSnapshot {
            prepare_sqlite_ms: self.prepare_sqlite_ms.load(Ordering::Relaxed),
            scan_disk_ms: self.scan_disk_ms.load(Ordering::Relaxed),
            read_file_calls: self.read_file_calls.load(Ordering::Relaxed),
            read_file_sqlite_calls: self.read_file_sqlite_calls.load(Ordering::Relaxed),
            read_file_bytes: self.read_file_bytes.load(Ordering::Relaxed),
            read_file_cpu_ms: self.read_file_cpu_us.load(Ordering::Relaxed) / 1_000,
        }
    }
}

struct PreparedProjectionState {
    policy: ResolvedDatasetPolicy,
    snapshot: BTreeMap<String, SyncProjectedEntry>,
    staged_mutations: Mutex<Vec<SyncProjectedMutation>>,
    staging: Arc<StagedPullWorkspace>,
    committed: AtomicBool,
}

pub struct TauriTavernSyncWorkspace {
    sync_root: PathBuf,
    database: Arc<dyn DatabaseFileAccess>,
    projection: Option<Arc<dyn SyncPrimaryStorageProjection>>,
    prepared_projection: Option<PreparedProjectionState>,
    transfer: Option<DatabaseTransfer>,
    metrics: Arc<SyncWorkspaceMetrics>,
    _guard: Option<Arc<DatabaseMaintenanceGuard>>,
}

impl Drop for TauriTavernSyncWorkspace {
    fn drop(&mut self) {
        if self.prepared_projection.is_some()
            && let Some(projection) = &self.projection
        {
            projection.finish_sync_session();
        }
    }
}

impl TauriTavernSyncWorkspace {
    pub fn new(sync_root: PathBuf, database: Arc<dyn DatabaseFileAccess>) -> Self {
        Self {
            sync_root,
            database,
            projection: None,
            prepared_projection: None,
            transfer: None,
            metrics: Arc::new(SyncWorkspaceMetrics::default()),
            _guard: None,
        }
    }

    pub(crate) fn metrics_snapshot(&self) -> SyncWorkspaceMetricsSnapshot {
        self.metrics.snapshot()
    }

    pub fn with_projection(
        mut self,
        projection: Option<Arc<dyn SyncPrimaryStorageProjection>>,
    ) -> Self {
        self.projection = projection;
        self
    }

    fn resolve(&self, path: &SyncPath) -> PathBuf {
        sync_transfer::resolve_to_local(&self.sync_root, path)
    }

    fn is_sqlite_owned(&self, relative_path: &str) -> bool {
        self.projection
            .as_ref()
            .is_some_and(|projection| projection.owns_sync_path(relative_path))
    }
}

impl ClientWorkspace for TauriTavernSyncWorkspace {
    async fn prepare(
        self: Arc<Self>,
        policy: ResolvedDatasetPolicy,
        receiving: bool,
    ) -> Result<Arc<Self>, SyncError> {
        let includes_trivium = policy
            .selection()
            .dataset_ids
            .iter()
            .any(|id| id == ttsync_core::database::DATASET_ID);
        let includes_vectors = policy
            .selection()
            .dataset_ids
            .iter()
            .any(|id| id == "vectors");
        // Hold the exclusive maintenance lock when mutating local storage (`receiving`) or
        // reading raw TriviumDB / Redb vector files (`includes_trivium || includes_vectors`).
        // Read-only SQLite projections acquire a shared maintenance read lease inside
        // `scan_selected_metadata` / `read_projected_file` so they stay mutually exclusive
        // with Archive database swaps while still allowing concurrent pulls.
        let guard: Option<Arc<DatabaseMaintenanceGuard>> =
            if receiving || includes_trivium || includes_vectors {
                Some(Arc::new(
                    self.database
                        .prepare_sync(receiving)
                        .await
                        .map_err(domain_error_to_sync)?,
                ))
            } else {
                None
            };

        let prepared_projection = if let Some(projection) = self.projection.clone() {
            if receiving {
                let sweep_root = self.sync_root.clone();
                let blocking_guard = guard.clone();
                tokio::task::spawn_blocking(move || {
                    let _guard = blocking_guard;
                    cleanup_orphan_sync_pull_staging_dirs(&sweep_root)
                })
                .await
                .map_err(|error| SyncError::Internal(error.to_string()))??;
            }
            struct PrepareCancelGuard {
                cancelled: Arc<AtomicBool>,
                projection: Arc<dyn SyncPrimaryStorageProjection>,
                armed: bool,
            }
            impl Drop for PrepareCancelGuard {
                fn drop(&mut self) {
                    if self.armed {
                        self.cancelled.store(true, Ordering::Release);
                        self.projection.finish_sync_session();
                    }
                }
            }

            let scan_started = Instant::now();
            let scan_policy = policy.clone();
            let holds_exclusive_lease = guard.is_some();
            let blocking_guard = guard.clone();
            let cancelled = Arc::new(AtomicBool::new(false));
            let blocking_cancelled = Arc::clone(&cancelled);
            let mut cancel_guard = PrepareCancelGuard {
                cancelled,
                projection: Arc::clone(&projection),
                armed: true,
            };
            let projected_entries = tokio::task::spawn_blocking(move || {
                // Keep the exclusive guard alive inside the blocking task even if `prepare` is cancelled.
                let _guard = blocking_guard;
                let res = projection.scan_selected_metadata(
                    &|rel| scan_policy.contains_path(rel),
                    holds_exclusive_lease,
                );
                // Pull (`receiving = true`) never reads projected files for upload, and a cancelled
                // `prepare()` never constructs the prepared workspace whose `Drop` clears the buffer.
                if receiving || blocking_cancelled.load(Ordering::Acquire) {
                    projection.finish_sync_session();
                }
                res
            })
            .await
            .map_err(|error| SyncError::Internal(error.to_string()))?
            .map_err(domain_error_to_sync)?;
            cancel_guard.armed = false;
            self.metrics
                .prepare_sqlite_ms
                .fetch_add(scan_started.elapsed().as_millis() as u64, Ordering::Relaxed);

            let mut snapshot = BTreeMap::new();
            for entry in projected_entries {
                snapshot.insert(entry.relative_path.clone(), entry);
            }
            Some(PreparedProjectionState {
                policy,
                snapshot,
                staged_mutations: Mutex::new(Vec::new()),
                staging: Arc::new(StagedPullWorkspace::new(self.sync_root.clone())),
                committed: AtomicBool::new(false),
            })
        } else {
            None
        };

        Ok(Arc::new(Self {
            sync_root: self.sync_root.clone(),
            database: self.database.clone(),
            projection: self.projection.clone(),
            prepared_projection,
            transfer: (receiving && includes_trivium)
                .then(|| DatabaseTransfer::new(&self.sync_root)),
            metrics: Arc::clone(&self.metrics),
            _guard: guard,
        }))
    }

    fn set_plan(&self, plan: &ttsync_contract::plan::SyncPlan) {
        if let Some(transfer) = &self.transfer {
            transfer.set_plan(plan);
        }
    }

    fn is_applied(&self, path: &str) -> bool {
        if is_retired_sync_path(path) {
            return false;
        }
        if self.is_sqlite_owned(path) {
            return self
                .prepared_projection
                .as_ref()
                .is_some_and(|prepared| prepared.committed.load(Ordering::Acquire));
        }
        self.transfer
            .as_ref()
            .is_none_or(|transfer| transfer.is_applied(path))
    }

    async fn commit(self: Arc<Self>) -> Result<(), WorkspaceWriteError> {
        let mut trivium_changed = false;
        if self.transfer.is_some() {
            let this = Arc::clone(&self);
            tokio::task::spawn_blocking(move || {
                let transfer = this.transfer.as_ref().unwrap();
                transfer.commit().map_err(|error| {
                    if transfer.changed() {
                        WorkspaceWriteError::changed(error)
                    } else {
                        WorkspaceWriteError::unchanged(error)
                    }
                })
            })
            .await
            .map_err(|error| {
                WorkspaceWriteError::changed(SyncError::Internal(error.to_string()))
            })??;
            trivium_changed = self
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.changed());
        }

        if let (Some(projection), Some(prepared)) =
            (self.projection.clone(), self.prepared_projection.as_ref())
        {
            let mutations = {
                let mut guard = prepared.staged_mutations.lock().map_err(|_| {
                    WorkspaceWriteError::unchanged(SyncError::Internal(
                        "Sync projection staging lock poisoned".to_string(),
                    ))
                })?;
                std::mem::take(&mut *guard)
            };
            let mut shadow_changed = false;
            let commit_error = |error: SyncError, changed: bool| {
                if trivium_changed || changed {
                    WorkspaceWriteError::changed(error)
                } else {
                    WorkspaceWriteError::unchanged(error)
                }
            };
            // Remove any legacy on-disk shadow file (e.g. migrated persistent-state manifest.json)
            // before committing SQLite deletes. Because SQLite is authoritative, a failed shadow
            // cleanup leaves the SQLite row intact so the next sync retries it instead of leaving
            // an orphaned shadow file that a disk fallback could resurrect.
            for relative_path in final_deleted_paths(&mutations) {
                let sync_path = match SyncPath::new(relative_path) {
                    Ok(path) => path,
                    Err(error) => {
                        prepared.staging.cleanup();
                        return Err(commit_error(
                            SyncError::InvalidData(error.to_string()),
                            shadow_changed,
                        ));
                    }
                };
                let full_path = self.resolve(&sync_path);
                match tokio::fs::symlink_metadata(&full_path).await {
                    Ok(_) => {
                        if let Err(error) =
                            sync_fs::delete_sync_file(&self.sync_root, &sync_path).await
                        {
                            prepared.staging.cleanup();
                            let target_changed = error.target_changed();
                            return Err(commit_error(
                                error.into_error(),
                                shadow_changed || target_changed,
                            ));
                        }
                        shadow_changed = true;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        prepared.staging.cleanup();
                        return Err(commit_error(
                            SyncError::Io(format!("inspect shadow sync file {sync_path}: {error}")),
                            shadow_changed,
                        ));
                    }
                }
            }

            if !mutations.is_empty() {
                let blocking_guard = self._guard.clone();
                let staging_guard = Arc::clone(&prepared.staging);
                let holds_exclusive_lease = blocking_guard.is_some();
                let apply_result = tokio::task::spawn_blocking(move || {
                    // Keep BOTH the exclusive guard AND disk staging dir alive until
                    // `apply_mutations` completes, even if `commit` is cancelled mid-flight.
                    let _guard = blocking_guard;
                    let result = projection.apply_mutations(&mutations, holds_exclusive_lease);
                    staging_guard.cleanup();
                    result
                })
                .await
                .map_err(|error| SyncError::Internal(error.to_string()))
                .and_then(|res| res.map_err(domain_error_to_sync));
                if let Err(error) = apply_result {
                    return Err(commit_error(error, shadow_changed));
                }
            } else {
                prepared.staging.cleanup();
            }
            prepared.committed.store(true, Ordering::Release);
        }

        Ok(())
    }

    async fn scan(&self, policy: ResolvedDatasetPolicy) -> Result<ManifestV2, SyncError> {
        let disk_started = Instant::now();
        let skip_sqlite_owned: Option<SkipSyncPathFn> = if self.prepared_projection.is_some() {
            self.projection.clone().map(|projection| -> SkipSyncPathFn {
                Arc::new(move |rel: &str| projection.owns_sync_path(rel))
            })
        } else {
            None
        };
        let mut manifest = scan_manifest_with_policy_skipping(
            self.sync_root.clone(),
            policy.clone(),
            skip_sqlite_owned,
        )
        .await
        .map_err(domain_error_to_sync)?;
        self.metrics
            .scan_disk_ms
            .fetch_add(disk_started.elapsed().as_millis() as u64, Ordering::Relaxed);

        if let Some(prepared) = &self.prepared_projection {
            for (relative_path, entry) in &prepared.snapshot {
                if !policy.contains_path(relative_path) {
                    continue;
                }
                let path = SyncPath::new(relative_path.clone())
                    .map_err(|error| SyncError::InvalidData(error.to_string()))?;
                manifest.entries.push(ManifestEntryV2 {
                    path,
                    size_bytes: entry.size_bytes,
                    modified_ms: entry.modified_ms,
                    content_hash: None,
                });
            }
            manifest
                .entries
                .sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
        }

        Ok(manifest)
    }

    async fn read_file(
        &self,
        path: &SyncPath,
    ) -> Result<Box<dyn AsyncRead + Send + Unpin>, SyncError> {
        if is_retired_sync_path(path.as_str()) {
            return Err(SyncError::NotFound(format!(
                "Sync path has been retired: {path}"
            )));
        }
        let read_started = Instant::now();
        self.metrics.read_file_calls.fetch_add(1, Ordering::Relaxed);
        if self.is_sqlite_owned(path.as_str()) {
            let Some(prepared) = &self.prepared_projection else {
                return Err(SyncError::Internal(
                    "SQLite sync workspace was not prepared before read_file".to_string(),
                ));
            };
            if !prepared.snapshot.contains_key(path.as_str()) {
                return Err(SyncError::Io(format!(
                    "Projected sync path not present in selected dataset snapshot: {path}"
                )));
            }
            let Some(projection) = self.projection.clone() else {
                return Err(SyncError::Internal(
                    "SQLite sync projection missing during read_file".to_string(),
                ));
            };
            let relative_path = path.as_str().to_owned();
            let blocking_guard = self._guard.clone();
            let holds_exclusive_lease = blocking_guard.is_some();
            let file = tokio::task::spawn_blocking(move || {
                let _guard = blocking_guard;
                projection.read_projected_file(&relative_path, holds_exclusive_lease)
            })
            .await
            .map_err(|error| SyncError::Internal(error.to_string()))?
            .map_err(domain_error_to_sync)?
            .ok_or_else(|| {
                SyncError::Io(format!(
                    "Projected sync path disappeared before read_file: {path}"
                ))
            })?;
            self.metrics
                .read_file_sqlite_calls
                .fetch_add(1, Ordering::Relaxed);
            self.metrics
                .read_file_bytes
                .fetch_add(file.bytes.len() as u64, Ordering::Relaxed);
            self.metrics
                .read_file_cpu_us
                .fetch_add(read_started.elapsed().as_micros() as u64, Ordering::Relaxed);
            return Ok(Box::new(Cursor::new(file.bytes)));
        }

        let file = tokio::fs::File::open(self.resolve(path))
            .await
            .map_err(|error| SyncError::Io(error.to_string()))?;
        if let Ok(meta) = file.metadata().await {
            self.metrics
                .read_file_bytes
                .fetch_add(meta.len(), Ordering::Relaxed);
        }
        self.metrics
            .read_file_cpu_us
            .fetch_add(read_started.elapsed().as_micros() as u64, Ordering::Relaxed);
        Ok(Box::new(file))
    }

    async fn write_file(
        &self,
        path: &SyncPath,
        data: &mut (dyn AsyncRead + Send + Unpin),
        modified_ms: u64,
    ) -> Result<(), WorkspaceWriteError> {
        if is_retired_sync_path(path.as_str()) {
            tokio::io::copy(data, &mut tokio::io::sink())
                .await
                .map_err(|error| {
                    WorkspaceWriteError::unchanged(SyncError::Io(format!(
                        "Failed to drain retired sync payload {path}: {error}"
                    )))
                })?;
            return Ok(());
        }
        if self.is_sqlite_owned(path.as_str()) {
            let Some(prepared) = &self.prepared_projection else {
                return Err(WorkspaceWriteError::unchanged(SyncError::Internal(
                    "SQLite sync workspace was not prepared before write_file".to_string(),
                )));
            };
            if !prepared.policy.contains_path(path.as_str()) {
                return Err(WorkspaceWriteError::unchanged(SyncError::InvalidData(
                    format!("Refused sync write outside selected datasets: {path}"),
                )));
            }
            // Phase E1-B: Stream incoming payload straight into a capability-bound disk staging
            // file opened via verified directory descriptors (eliminating ancestor-swap TOCTOU)
            // using bounded copy buffers rather than accumulating `Vec<u8>` in RAM.
            let staging = Arc::clone(&prepared.staging);
            let opened =
                tokio::task::spawn_blocking(move || staging.open_new_staged_file_blocking())
                    .await
                    .map_err(|error| {
                        WorkspaceWriteError::unchanged(SyncError::Internal(error.to_string()))
                    })?
                    .map_err(WorkspaceWriteError::unchanged)?;

            let mut file = tokio::fs::File::from_std(opened.file);
            let copy_res = async {
                tokio::io::copy(data, &mut file).await?;
                file.flush().await
            }
            .await;
            drop(file);
            if let Err(error) = copy_res {
                let staging_unlink = Arc::clone(&prepared.staging);
                let unlink_name = opened.file_name;
                let _ = tokio::task::spawn_blocking(move || {
                    staging_unlink.unlink_staged_file_blocking(&unlink_name);
                })
                .await;
                return Err(WorkspaceWriteError::unchanged(SyncError::Io(format!(
                    "Failed to stream incoming sync payload {path} to disk staging: {error}"
                ))));
            }

            let mut staged = prepared.staged_mutations.lock().map_err(|_| {
                prepared
                    .staging
                    .unlink_staged_file_blocking(&opened.file_name);
                WorkspaceWriteError::unchanged(SyncError::Internal(
                    "Sync projection staging lock poisoned".to_string(),
                ))
            })?;
            staged.push(SyncProjectedMutation::UpsertStaged {
                relative_path: path.as_str().to_owned(),
                staged_path: opened.staged_path,
                staged_reader: Some(opened.reader),
                modified_ms,
            });
            return Ok(());
        }

        if let Some(transfer) = &self.transfer
            && namespace_directory(path.as_str()).is_some()
        {
            return transfer
                .write_file(path, data, modified_ms)
                .await
                .map_err(WorkspaceWriteError::unchanged);
        }
        sync_fs::write_file_atomic(&self.resolve(path), data, modified_ms)
            .await
            .map_err(workspace_write_error)
    }

    async fn delete_file(&self, path: &SyncPath) -> Result<(), WorkspaceWriteError> {
        if is_retired_sync_path(path.as_str()) {
            return Ok(());
        }
        if self.is_sqlite_owned(path.as_str()) {
            let Some(prepared) = &self.prepared_projection else {
                return Err(WorkspaceWriteError::unchanged(SyncError::Internal(
                    "SQLite sync workspace was not prepared before delete_file".to_string(),
                )));
            };
            if !prepared.policy.contains_path(path.as_str()) {
                return Err(WorkspaceWriteError::unchanged(SyncError::InvalidData(
                    format!("Refused sync delete outside selected datasets: {path}"),
                )));
            }
            let mut staged = prepared.staged_mutations.lock().map_err(|_| {
                WorkspaceWriteError::unchanged(SyncError::Internal(
                    "Sync projection staging lock poisoned".to_string(),
                ))
            })?;
            staged.push(SyncProjectedMutation::Delete {
                relative_path: path.as_str().to_owned(),
            });
            return Ok(());
        }

        if self.transfer.is_some() && namespace_directory(path.as_str()).is_some() {
            return Ok(());
        }
        sync_fs::delete_sync_file(&self.sync_root, path)
            .await
            .map_err(workspace_write_error)
    }
}

// The LAN server uses the same storage lifetime and file rules as active Sync jobs.
impl ttsync_core::ports::ManifestStore for TauriTavernSyncWorkspace {
    async fn prepare(
        self: Arc<Self>,
        policy: ResolvedDatasetPolicy,
        receiving: bool,
    ) -> Result<Arc<Self>, SyncError> {
        ClientWorkspace::prepare(self, policy, receiving).await
    }
    fn set_plan(&self, plan: &ttsync_contract::plan::SyncPlan) {
        ClientWorkspace::set_plan(self, plan)
    }
    async fn commit(self: Arc<Self>) -> Result<(), SyncError> {
        ClientWorkspace::commit(self)
            .await
            .map_err(WorkspaceWriteError::into_error)
    }
    async fn scan(&self, policy: ResolvedDatasetPolicy) -> Result<ManifestV2, SyncError> {
        ClientWorkspace::scan(self, policy).await
    }
    async fn read_file(
        &self,
        path: &SyncPath,
    ) -> Result<Box<dyn AsyncRead + Send + Unpin>, SyncError> {
        ClientWorkspace::read_file(self, path).await
    }
    async fn write_file(
        &self,
        path: &SyncPath,
        data: &mut (dyn AsyncRead + Send + Unpin),
        modified_ms: u64,
    ) -> Result<(), SyncError> {
        ClientWorkspace::write_file(self, path, data, modified_ms)
            .await
            .map_err(WorkspaceWriteError::into_error)
    }
    async fn delete_file(&self, path: &SyncPath) -> Result<(), SyncError> {
        ClientWorkspace::delete_file(self, path)
            .await
            .map_err(WorkspaceWriteError::into_error)
    }
}

#[cfg(test)]
pub(crate) fn empty_database_access() -> Arc<dyn DatabaseFileAccess> {
    struct NoOpenDatabases;
    #[async_trait::async_trait]
    impl DatabaseFileAccess for NoOpenDatabases {
        async fn prepare_sync(
            &self,
            _: bool,
        ) -> Result<DatabaseMaintenanceGuard, tt_domain::errors::DomainError> {
            Ok(DatabaseMaintenanceGuard::new(vec![
                Arc::new(tokio::sync::RwLock::new(())).write_owned().await,
            ]))
        }
    }
    Arc::new(NoOpenDatabases)
}

fn final_deleted_paths(mutations: &[SyncProjectedMutation]) -> Vec<String> {
    let mut deleted = BTreeMap::<&str, bool>::new();
    for mutation in mutations {
        match mutation {
            SyncProjectedMutation::Upsert { relative_path, .. }
            | SyncProjectedMutation::UpsertStaged { relative_path, .. } => {
                deleted.insert(relative_path.as_str(), false);
            }
            SyncProjectedMutation::Delete { relative_path } => {
                deleted.insert(relative_path.as_str(), true);
            }
        }
    }
    deleted
        .into_iter()
        .filter(|&(_, is_deleted)| is_deleted)
        .map(|(path, _)| path.to_owned())
        .collect()
}

fn workspace_write_error(error: sync_fs::FileMutationError) -> WorkspaceWriteError {
    let target_changed = error.target_changed();
    let error = error.into_error();
    if target_changed {
        WorkspaceWriteError::changed(error)
    } else {
        WorkspaceWriteError::unchanged(error)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tokio::io::AsyncReadExt;
    use ttsync_client::ClientWorkspace;
    use ttsync_contract::path::SyncPath;

    use super::TauriTavernSyncWorkspace;

    #[tokio::test]
    async fn workspace_round_trips_file_operations_and_prunes_empty_parents() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let workspace = TauriTavernSyncWorkspace::new(
            temp.path().to_path_buf(),
            super::empty_database_access(),
        );
        let path = SyncPath::new("default-user/chats/thread/hello.json".to_string()).unwrap();
        let mut source = Cursor::new(br#"{"hello":true}"#.to_vec());

        workspace
            .write_file(&path, &mut source, 1_000)
            .await
            .unwrap();

        let mut reader = workspace.read_file(&path).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(&bytes, br#"{"hello":true}"#);

        workspace.delete_file(&path).await.unwrap();
        assert!(!temp.path().join("default-user/chats/thread").exists());
        assert!(temp.path().join("default-user/chats").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_prepare_and_commit_retain_maintenance_lock_until_blocking_projection_exits()
    {
        use std::sync::{Arc, Barrier, Mutex};
        use tokio::sync::RwLock;
        use tt_domain::errors::DomainError;
        use tt_ports::database::{DatabaseFileAccess, DatabaseMaintenanceGuard};
        use tt_ports::sync::{
            SyncPrimaryStorageProjection, SyncProjectedFile, SyncProjectedMutation,
        };
        use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
        use ttsync_core::dataset::ResolvedDatasetPolicy;

        struct SharedLockAccess(Arc<RwLock<()>>);
        #[async_trait::async_trait]
        impl DatabaseFileAccess for SharedLockAccess {
            async fn prepare_sync(&self, _: bool) -> Result<DatabaseMaintenanceGuard, DomainError> {
                let guard = self
                    .0
                    .clone()
                    .try_write_owned()
                    .map_err(|_| DomainError::InvalidData("busy".into()))?;
                Ok(DatabaseMaintenanceGuard::new(vec![guard]))
            }
        }

        struct BarrierProjection {
            prepare_barriers: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
            commit_barriers: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
        }
        impl SyncPrimaryStorageProjection for BarrierProjection {
            fn owns_sync_path(&self, relative_path: &str) -> bool {
                relative_path.starts_with("default-user/chats/")
            }
            fn project_selected(
                &self,
                _include_path: &(dyn Fn(&str) -> bool + Sync),
                holds_exclusive_lease: bool,
            ) -> Result<Vec<SyncProjectedFile>, DomainError> {
                assert!(holds_exclusive_lease);
                if let Some((entered, release)) = self.prepare_barriers.lock().unwrap().take() {
                    entered.wait();
                    release.wait();
                }
                Ok(Vec::new())
            }
            fn apply_mutations(
                &self,
                _mutations: &[SyncProjectedMutation],
                holds_exclusive_lease: bool,
            ) -> Result<(), DomainError> {
                assert!(holds_exclusive_lease);
                if let Some((entered, release)) = self.commit_barriers.lock().unwrap().take() {
                    entered.wait();
                    release.wait();
                }
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let lock = Arc::new(RwLock::new(()));
        let policy = ResolvedDatasetPolicy::from_selection(&DatasetSelection::new(
            DATASET_POLICY_VERSION,
            vec!["chat.character.history".to_string()],
        ))
        .unwrap();

        // 1. Cancelled `prepare(receiving=true)` keeps exclusive guard until blocking scan exits.
        let prep_entered = Arc::new(Barrier::new(2));
        let prep_release = Arc::new(Barrier::new(2));
        let projection = Arc::new(BarrierProjection {
            prepare_barriers: Mutex::new(Some((prep_entered.clone(), prep_release.clone()))),
            commit_barriers: Mutex::new(None),
        });
        let ws = Arc::new(
            TauriTavernSyncWorkspace::new(
                temp.path().to_path_buf(),
                Arc::new(SharedLockAccess(lock.clone())),
            )
            .with_projection(Some(projection.clone())),
        );

        let prep_task = tokio::spawn({
            let ws = ws.clone();
            let policy = policy.clone();
            async move { ws.prepare(policy, true).await }
        });
        prep_entered.wait();
        prep_task.abort();
        let _ = prep_task.await;
        assert!(
            lock.try_write().is_err(),
            "maintenance lock must stay held after prepare cancellation until blocking task exits"
        );
        prep_release.wait();
        // Blocking task releases the guard upon exiting.
        let _acquired = lock.write().await;
        drop(_acquired);

        // 2. Cancelled `commit()` (after dropping last external Arc<Workspace>) keeps exclusive
        // guard until blocking `apply_mutations` exits.
        let commit_entered = Arc::new(Barrier::new(2));
        let commit_release = Arc::new(Barrier::new(2));
        *projection.commit_barriers.lock().unwrap() =
            Some((commit_entered.clone(), commit_release.clone()));

        let prepared = ws.clone().prepare(policy, true).await.unwrap();
        let chat_path = SyncPath::new("default-user/chats/Alice/c1.jsonl".to_string()).unwrap();
        let mut payload = Cursor::new(b"{}\n".to_vec());
        prepared
            .write_file(&chat_path, &mut payload, 1_000)
            .await
            .unwrap();

        let commit_task = tokio::spawn(async move { prepared.commit().await });
        commit_entered.wait();
        commit_task.abort();
        let _ = commit_task.await;
        assert!(
            lock.try_write().is_err(),
            "maintenance lock must stay held after commit cancellation and workspace drop"
        );
        commit_release.wait();
        let _acquired_after_commit = lock.write().await;
    }

    #[tokio::test]
    async fn commit_removes_shadow_file_for_deleted_sqlite_owned_path_and_prunes_empty_parent() {
        use std::sync::{Arc, Mutex};
        use tt_domain::errors::DomainError;
        use tt_ports::sync::{
            SyncPrimaryStorageProjection, SyncProjectedFile, SyncProjectedMutation,
        };
        use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
        use ttsync_core::dataset::ResolvedDatasetPolicy;

        struct ManifestProjection(Mutex<Vec<String>>);
        impl SyncPrimaryStorageProjection for ManifestProjection {
            fn owns_sync_path(&self, relative_path: &str) -> bool {
                relative_path.ends_with("/manifest.json")
                    && relative_path.contains("/persistent-states/")
            }
            fn project_selected(
                &self,
                _include_path: &(dyn Fn(&str) -> bool + Sync),
                _holds_exclusive_lease: bool,
            ) -> Result<Vec<SyncProjectedFile>, DomainError> {
                Ok(Vec::new())
            }
            fn apply_mutations(
                &self,
                mutations: &[SyncProjectedMutation],
                _holds_exclusive_lease: bool,
            ) -> Result<(), DomainError> {
                let mut seen = self.0.lock().unwrap();
                for mutation in mutations {
                    if let SyncProjectedMutation::Delete { relative_path } = mutation {
                        seen.push(relative_path.clone());
                    }
                }
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let rel_del =
            "_tauritavern/agent-workspaces/chats/ws/persistent-states/s-del/manifest.json";
        let rel_keep =
            "_tauritavern/agent-workspaces/chats/ws/persistent-states/s-keep/manifest.json";
        for rel in [rel_del, rel_keep] {
            let full = temp.path().join(rel);
            tokio::fs::create_dir_all(full.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::write(&full, b"{}").await.unwrap();
        }

        let projection = Arc::new(ManifestProjection(Mutex::new(Vec::new())));
        let policy = ResolvedDatasetPolicy::from_selection(&DatasetSelection::new(
            DATASET_POLICY_VERSION,
            vec!["agent.persistent_state".to_string()],
        ))
        .unwrap();
        let ws = Arc::new(
            TauriTavernSyncWorkspace::new(
                temp.path().to_path_buf(),
                super::empty_database_access(),
            )
            .with_projection(Some(projection.clone())),
        );
        let prepared = ws.clone().prepare(policy.clone(), true).await.unwrap();

        // Shadow files must not be emitted when SQLite projection owns the path.
        assert!(
            prepared
                .scan(policy.clone())
                .await
                .unwrap()
                .entries
                .is_empty()
        );

        let path_del = SyncPath::new(rel_del.to_string()).unwrap();
        let path_keep = SyncPath::new(rel_keep.to_string()).unwrap();
        prepared.delete_file(&path_del).await.unwrap();
        prepared.delete_file(&path_keep).await.unwrap();
        let mut replacement = Cursor::new(b"{}".to_vec());
        prepared
            .write_file(&path_keep, &mut replacement, 2_000)
            .await
            .unwrap();

        // Before commit, neither shadow file is touched.
        assert!(temp.path().join(rel_del).exists());
        assert!(temp.path().join(rel_keep).exists());

        prepared.commit().await.unwrap();
        assert!(!temp.path().join(rel_del).exists());
        assert!(
            !temp
                .path()
                .join("_tauritavern/agent-workspaces/chats/ws/persistent-states/s-del")
                .exists()
        );
        assert!(temp.path().join(rel_keep).exists());

        // A shadow cleanup failure aborts before `apply_mutations` so SQLite stays retryable.
        projection.0.lock().unwrap().clear();
        let rel_blocked =
            "_tauritavern/agent-workspaces/chats/ws/persistent-states/s-blocked/manifest.json";
        tokio::fs::create_dir_all(temp.path().join(rel_blocked))
            .await
            .unwrap();
        let prepared_blocked = ws.prepare(policy, true).await.unwrap();
        let path_blocked = SyncPath::new(rel_blocked.to_string()).unwrap();
        prepared_blocked.delete_file(&path_blocked).await.unwrap();
        assert!(prepared_blocked.clone().commit().await.is_err());
        assert!(!prepared_blocked.is_applied(rel_blocked));
        assert!(projection.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn streaming_pull_staging_writes_to_disk_cleans_up_on_commit_drop_and_sweeps_orphans() {
        use std::sync::{Arc, Mutex};
        use tt_domain::errors::DomainError;
        use tt_ports::sync::{
            SyncPrimaryStorageProjection, SyncProjectedFile, SyncProjectedMutation,
        };
        use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
        use ttsync_core::dataset::ResolvedDatasetPolicy;

        struct StagedRecordingProjection(Mutex<Vec<(String, Vec<u8>, u64)>>);
        impl SyncPrimaryStorageProjection for StagedRecordingProjection {
            fn owns_sync_path(&self, relative_path: &str) -> bool {
                relative_path.starts_with("default-user/chats/")
            }
            fn project_selected(
                &self,
                _include_path: &(dyn Fn(&str) -> bool + Sync),
                _holds_exclusive_lease: bool,
            ) -> Result<Vec<SyncProjectedFile>, DomainError> {
                Ok(Vec::new())
            }
            fn apply_mutations(
                &self,
                mutations: &[SyncProjectedMutation],
                _holds_exclusive_lease: bool,
            ) -> Result<(), DomainError> {
                let mut recorded = self.0.lock().unwrap();
                for mutation in mutations {
                    match mutation {
                        SyncProjectedMutation::UpsertStaged {
                            relative_path,
                            staged_path: _,
                            staged_reader,
                            modified_ms,
                        } => {
                            let bytes = staged_reader
                                .as_ref()
                                .expect("TauriTavernSyncWorkspace must bind staged_reader")
                                .read_bytes()?;
                            recorded.push((relative_path.clone(), bytes, *modified_ms));
                        }
                        other => panic!("expected UpsertStaged, got {other:?}"),
                    }
                }
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let staging_parent = temp.path().join("_tauritavern").join(".staging");

        // 1. Seed a valid UUID orphan staging dir AND a non-UUID sibling sharing the same prefix
        // (P2-02: only valid `sync-pull-<uuid>` directories may be swept).
        let orphan_dir = staging_parent.join("sync-pull-11111111-2222-4333-8444-555555555555");
        let non_uuid_sibling = staging_parent.join("sync-pull-custom-keep");
        std::fs::create_dir_all(&orphan_dir).unwrap();
        std::fs::write(orphan_dir.join("00000001.bin"), b"stale orphan bytes").unwrap();
        std::fs::create_dir_all(&non_uuid_sibling).unwrap();
        std::fs::write(non_uuid_sibling.join("notes.txt"), b"keep me").unwrap();

        let projection = Arc::new(StagedRecordingProjection(Mutex::new(Vec::new())));
        let policy = ResolvedDatasetPolicy::from_selection(&DatasetSelection::new(
            DATASET_POLICY_VERSION,
            vec!["chat.character.history".to_string()],
        ))
        .unwrap();
        let ws = Arc::new(
            TauriTavernSyncWorkspace::new(
                temp.path().to_path_buf(),
                super::empty_database_access(),
            )
            .with_projection(Some(projection.clone())),
        );

        // `prepare(receiving = true)` sweeps valid UUID orphan dirs while preserving non-UUID siblings.
        let prepared = ws.clone().prepare(policy.clone(), true).await.unwrap();
        assert!(
            !orphan_dir.exists(),
            "prepare(receiving=true) must sweep leftover sync-pull-<uuid> staging dirs"
        );
        assert!(
            non_uuid_sibling.join("notes.txt").is_file(),
            "non-UUID directory sharing `sync-pull-` prefix MUST be preserved (P2-02)"
        );
        // Remove the test-created non-UUID dir so subsequent assertions can verify empty `.staging` pruning.
        std::fs::remove_dir_all(&non_uuid_sibling).unwrap();

        let path_a = SyncPath::new("default-user/chats/Alice/c1.jsonl".to_string()).unwrap();
        let path_b = SyncPath::new("default-user/chats/Alice/c2.jsonl".to_string()).unwrap();
        let payload_a = vec![b'A'; 128 * 1024];
        let payload_b = vec![b'B'; 64 * 1024];
        let mut reader_a = Cursor::new(payload_a.clone());
        let mut reader_b = Cursor::new(payload_b.clone());
        prepared
            .write_file(&path_a, &mut reader_a, 1001)
            .await
            .unwrap();
        prepared
            .write_file(&path_b, &mut reader_b, 1002)
            .await
            .unwrap();

        // While staged (before commit), files live on disk under `_tauritavern/.staging/sync-pull-*`
        // and are NEVER exposed by `scan()`.
        assert!(staging_parent.is_dir());
        assert!(
            prepared
                .scan(policy.clone())
                .await
                .unwrap()
                .entries
                .is_empty()
        );

        // On commit, projection streams staged files and staging directory is cleaned up completely.
        prepared.commit().await.unwrap();
        {
            let recorded = projection.0.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[0], (path_a.as_str().to_string(), payload_a, 1001));
            assert_eq!(recorded[1], (path_b.as_str().to_string(), payload_b, 1002));
        }
        assert!(
            !staging_parent.exists(),
            "staging directory must be removed after commit"
        );

        // 2. Dropping an uncommitted prepared workspace MUST also unconditionally clean up staging!
        {
            let prepared_aborted = ws.clone().prepare(policy.clone(), true).await.unwrap();
            let mut reader = Cursor::new(b"aborted pull payload".to_vec());
            prepared_aborted
                .write_file(&path_a, &mut reader, 2000)
                .await
                .unwrap();
            assert!(staging_parent.is_dir());
        }
        assert!(
            !staging_parent.exists(),
            "dropping an uncommitted pull workspace MUST remove its staged files"
        );

        // 3. Mid-stream reader I/O failure MUST remove the partial file and leave zero mutations!
        struct FailingReader;
        impl tokio::io::AsyncRead for FailingReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "network reset mid-stream",
                )))
            }
        }
        {
            let prepared_fail = ws.clone().prepare(policy.clone(), true).await.unwrap();
            let mut failing = FailingReader;
            assert!(
                prepared_fail
                    .write_file(&path_a, &mut failing, 3000)
                    .await
                    .is_err()
            );
            projection.0.lock().unwrap().clear();
            prepared_fail.commit().await.unwrap();
            assert!(projection.0.lock().unwrap().is_empty());
        }
        assert!(!staging_parent.exists());

        // 4. P1-03 Ancestor-directory swap protection: after staging file #1, replace `.staging`
        // with a symlink pointing outside `sync_root`. Subsequent `write_file` and `commit` MUST
        // fail closed, NO data may be written into the external victim directory, AND cleanup MUST
        // NOT delete anything inside the victim directory!
        #[cfg(unix)]
        {
            let outside_temp = tempfile::tempdir().unwrap();
            let victim_dir = outside_temp.path().join("victim-outside");
            std::fs::create_dir_all(&victim_dir).unwrap();
            let victim_file = victim_dir.join("do-not-touch.txt");
            std::fs::write(&victim_file, b"precious external file").unwrap();
            let moved_staging = outside_temp.path().join("moved-original-staging");

            {
                let prepared_swap = ws.clone().prepare(policy.clone(), true).await.unwrap();
                let mut r1 = Cursor::new(b"first staged payload".to_vec());
                prepared_swap
                    .write_file(&path_a, &mut r1, 4001)
                    .await
                    .unwrap();

                // Swap `_tauritavern/.staging` with a symlink to `victim_dir`.
                std::fs::rename(&staging_parent, &moved_staging).unwrap();
                std::os::unix::fs::symlink(&victim_dir, &staging_parent).unwrap();

                // Second write MUST detect ancestor replacement and refuse to write!
                let mut r2 = Cursor::new(b"must never reach victim".to_vec());
                let write_err = prepared_swap
                    .write_file(&path_b, &mut r2, 4002)
                    .await
                    .expect_err("ancestor symlink swap MUST reject subsequent staged write");
                let err_msg = write_err.into_error().to_string();
                assert!(
                    err_msg.contains("symlink") || err_msg.contains("replaced"),
                    "unexpected ancestor-swap rejection error: {err_msg}"
                );

                // Commit MUST also fail closed when verifying bound staging ancestors!
                assert!(
                    prepared_swap.commit().await.is_err(),
                    "commit MUST reject reading staged payload after ancestor swap"
                );
            }

            // External victim directory and its file MUST be completely untouched (no writes, no deletes).
            assert_eq!(
                std::fs::read(&victim_file).unwrap(),
                b"precious external file",
                "victim file outside sync_root MUST remain intact"
            );
            let victim_entries: Vec<_> = std::fs::read_dir(&victim_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(
                victim_entries.len(),
                1,
                "no staged files may ever leak into symlink-swapped victim dir"
            );
            // Bound cleanup still unlinked the original staged file inside `moved_staging` via its bound fd!
            let moved_remaining: Vec<_> = std::fs::read_dir(&moved_staging).unwrap().collect();
            assert!(
                moved_remaining.is_empty(),
                "bound cleanup should have cleanly unlinked original pull dir without touching symlink target"
            );
            // Restore clean `.staging` slot for subsequent test sections.
            std::fs::remove_file(&staging_parent).unwrap();

            // 5. P1-03-R Plain directory rename + same-name replacement (NO symlink involved!):
            // Renaming `sync-pull-<uuid>` and creating a new ordinary directory with the same name
            // and a forged `00000001.bin` MUST be rejected on write/commit AND cleanup MUST NOT
            // delete the forged directory!
            {
                let renamed_orig = outside_temp.path().join("renamed-plain-orig");
                let forged_dir_holder: std::path::PathBuf;
                {
                    let prepared_plain = ws.clone().prepare(policy.clone(), true).await.unwrap();
                    let mut r1 = Cursor::new(b"authentic payload".to_vec());
                    prepared_plain
                        .write_file(&path_a, &mut r1, 5001)
                        .await
                        .unwrap();

                    let pull_dir = std::fs::read_dir(&staging_parent)
                        .unwrap()
                        .map(|e| e.unwrap().path())
                        .find(|p| p.is_dir())
                        .expect("created pull staging dir");
                    forged_dir_holder = pull_dir.clone();

                    std::fs::rename(&pull_dir, &renamed_orig).unwrap();
                    std::fs::create_dir_all(&pull_dir).unwrap();
                    std::fs::write(pull_dir.join("00000001.bin"), b"forged payload").unwrap();
                    std::fs::write(pull_dir.join("innocent.txt"), b"keep innocent").unwrap();

                    let mut r2 = Cursor::new(b"blocked second write".to_vec());
                    assert!(
                        prepared_plain
                            .write_file(&path_b, &mut r2, 5002)
                            .await
                            .is_err(),
                        "plain directory replacement MUST reject subsequent staged write"
                    );
                    projection.0.lock().unwrap().clear();
                    assert!(
                        prepared_plain.commit().await.is_err(),
                        "plain directory replacement MUST reject forged payload on commit"
                    );
                    assert!(
                        projection.0.lock().unwrap().is_empty(),
                        "forged payload MUST never be applied to SQLite"
                    );
                }
                // Forged same-name ordinary directory MUST NOT be deleted by cleanup!
                assert_eq!(
                    std::fs::read(forged_dir_holder.join("innocent.txt")).unwrap(),
                    b"keep innocent",
                    "cleanup MUST NOT delete a replaced same-name ordinary directory"
                );
                // Meanwhile our originally bound directory's `00000001.bin` was unlinked via fd.
                assert!(
                    !renamed_orig.join("00000001.bin").exists(),
                    "bound fd cleanup should have removed our original staged file"
                );
                std::fs::remove_dir_all(&forged_dir_holder).unwrap();
                let _ = std::fs::remove_dir(&staging_parent);
            }

            // 6. P1-04 Unix FIFO replacement MUST fail immediately via O_NONBLOCK without hanging
            // commit or holding the maintenance lock indefinitely!
            {
                let prepared_fifo = ws.clone().prepare(policy.clone(), true).await.unwrap();
                let mut r1 = Cursor::new(b"regular payload before fifo swap".to_vec());
                prepared_fifo
                    .write_file(&path_a, &mut r1, 6001)
                    .await
                    .unwrap();

                let pull_dir = std::fs::read_dir(&staging_parent)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| p.is_dir())
                    .expect("created pull staging dir for fifo test");
                let staged_file = pull_dir.join("00000001.bin");
                std::fs::remove_file(&staged_file).unwrap();
                let c_fifo = std::ffi::CString::new(staged_file.to_str().unwrap()).unwrap();
                // SAFETY: `c_fifo` is NUL-terminated and targets the unlinked test file inside tempdir.
                assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

                projection.0.lock().unwrap().clear();
                let commit_outcome =
                    tokio::time::timeout(std::time::Duration::from_secs(3), prepared_fifo.commit())
                        .await
                        .expect("FIFO replacement MUST fail promptly instead of blocking forever");
                assert!(
                    commit_outcome.is_err(),
                    "FIFO replacement MUST be rejected on commit"
                );
                assert!(projection.0.lock().unwrap().is_empty());
            }
            // Subsequent prepare acquires maintenance lock cleanly and sees clean staging root.
            let _prepared_after_fifo = ws.prepare(policy, true).await.unwrap();
            assert!(!staging_parent.exists());
        }

        // 7. P1-03-R2 Windows same-dir / same-filename / different Win32 identity replacement:
        // Replacing `00000001.bin` inside the active pull dir with a new ordinary file MUST cause
        // `commit()` to reject it, active `cleanup()` to preserve (not recursively delete!) the
        // replaced file by quarantining the directory, AND subsequent orphan sweeps to leave the
        // preserved file untouched!
        #[cfg(windows)]
        {
            let pull_dir_name: String;
            {
                let prepared_win = ws.clone().prepare(policy.clone(), true).await.unwrap();
                let mut r1 = Cursor::new(b"authentic windows payload".to_vec());
                prepared_win
                    .write_file(&path_a, &mut r1, 7001)
                    .await
                    .unwrap();

                let pull_dir = std::fs::read_dir(&staging_parent)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| p.is_dir())
                    .expect("created Windows pull staging dir");
                pull_dir_name = pull_dir.file_name().unwrap().to_string_lossy().into_owned();

                // Replace `00000001.bin` with a brand-new ordinary file (different Win32 FileIndex)
                // inside the exact same directory!
                let staged_file = pull_dir.join("00000001.bin");
                let replacement_tmp = pull_dir.join("replacement-other-identity.bin");
                std::fs::write(&replacement_tmp, b"replaced external file").unwrap();
                std::fs::remove_file(&staged_file).unwrap();
                std::fs::rename(&replacement_tmp, &staged_file).unwrap();

                projection.0.lock().unwrap().clear();
                assert!(
                    prepared_win.commit().await.is_err(),
                    "Windows commit MUST reject same-name file whose Win32 identity changed"
                );
                assert!(
                    projection.0.lock().unwrap().is_empty(),
                    "replaced Windows file MUST NOT be applied to SQLite"
                );
            }

            // Active cleanup MUST have preserved the replaced file (quarantined to
            // `preserved-sync-pull-<uuid>` or protected by sibling `.preserve-<uuid>`).
            let uuid_suffix = pull_dir_name
                .strip_prefix("sync-pull-")
                .expect("pull_dir_name starts with sync-pull-");
            let preserved_dir = staging_parent.join(format!("preserved-sync-pull-{uuid_suffix}"));
            let orig_dir = staging_parent.join(&pull_dir_name);
            let surviving_dir = if preserved_dir.is_dir() {
                preserved_dir
            } else {
                orig_dir
            };
            assert_eq!(
                std::fs::read(surviving_dir.join("00000001.bin")).unwrap(),
                b"replaced external file",
                "active Windows cleanup MUST NOT delete an identity-mismatched file via recursion"
            );

            // Subsequent `prepare(receiving = true)` orphan sweep MUST ALSO leave the preserved
            // anomalous directory and its replaced file completely untouched!
            let _prepared_after_win = ws.prepare(policy, true).await.unwrap();
            assert_eq!(
                std::fs::read(surviving_dir.join("00000001.bin")).unwrap(),
                b"replaced external file",
                "subsequent orphan sweep MUST NOT delete a preserved anomalous staging directory"
            );
        }
    }

    #[tokio::test]
    async fn retired_script_sync_paths_are_ignored_on_scan_and_drained_without_writing_disk() {
        use std::sync::Arc;
        use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
        use ttsync_core::dataset::ResolvedDatasetPolicy;
        use ttsync_core::error::SyncError;

        let temp = tempfile::tempdir().expect("create tempdir");
        let policy = ResolvedDatasetPolicy::from_selection(&DatasetSelection::new(
            DATASET_POLICY_VERSION,
            vec!["extensions.store".to_string()],
        ))
        .expect("resolve extensions.store policy");

        let retired_path = SyncPath::new(
            "_tauritavern/extension-store/.tauritavern/scripts/global.json".to_string(),
        )
        .expect("valid retired path");
        let active_path =
            SyncPath::new("_tauritavern/extension-store/demo-ext/kv/state/main.json".to_string())
                .expect("valid active extension store path");

        let workspace = Arc::new(TauriTavernSyncWorkspace::new(
            temp.path().to_path_buf(),
            super::empty_database_access(),
        ));
        let prepared = workspace
            .clone()
            .prepare(policy.clone(), true)
            .await
            .expect("prepare receiving workspace");

        // Pulling a retired script path drains the incoming stream cleanly, writes NO file to disk,
        // and reports `is_applied == false`.
        let payload = b"{\"scripts\":[{\"id\":\"legacy\"}]}".to_vec();
        let mut cursor = Cursor::new(payload.clone());
        prepared
            .write_file(&retired_path, &mut cursor, 1_700_000_000_000)
            .await
            .expect("write_file must drain retired path cleanly");
        assert_eq!(
            cursor.position() as usize,
            payload.len(),
            "retired sync stream must be drained completely so bundle framing stays aligned"
        );
        assert!(
            !temp
                .path()
                .join("_tauritavern/extension-store/.tauritavern/scripts/global.json")
                .exists(),
            "retired script sync path must never be materialized as a loose disk file"
        );
        assert!(!prepared.is_applied(retired_path.as_str()));
        assert!(matches!(
            prepared.read_file(&retired_path).await,
            Err(SyncError::NotFound(_))
        ));
        prepared
            .delete_file(&retired_path)
            .await
            .expect("delete_file on retired path must be a clean no-op");

        // Active extension-store paths still work normally, while pre-existing retired disk files
        // are excluded from scan.
        let retired_disk = temp
            .path()
            .join("_tauritavern/extension-store/.tauritavern/scripts/character/Hero.json");
        std::fs::create_dir_all(retired_disk.parent().unwrap()).unwrap();
        std::fs::write(&retired_disk, b"{}").unwrap();
        let mut active_cursor = Cursor::new(b"{\"ok\":true}".to_vec());
        prepared
            .write_file(&active_path, &mut active_cursor, 1_700_000_000_000)
            .await
            .expect("write active extension store file");

        let manifest = prepared.scan(policy).await.expect("scan manifest");
        let paths: Vec<_> = manifest.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec![active_path.as_str()]);
    }

    #[tokio::test]
    async fn pull_prepare_releases_handoff_immediately_and_push_releases_on_drop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tt_domain::errors::DomainError;
        use tt_ports::sync::{
            SyncPrimaryStorageProjection, SyncProjectedFile, SyncProjectedMutation,
        };
        use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
        use ttsync_core::dataset::ResolvedDatasetPolicy;

        struct CountingProjection {
            finishes: AtomicUsize,
        }
        impl SyncPrimaryStorageProjection for CountingProjection {
            fn owns_sync_path(&self, _relative_path: &str) -> bool {
                false
            }
            fn project_selected(
                &self,
                _include_path: &(dyn Fn(&str) -> bool + Sync),
                _holds_exclusive_lease: bool,
            ) -> Result<Vec<SyncProjectedFile>, DomainError> {
                Ok(Vec::new())
            }
            fn apply_mutations(
                &self,
                _mutations: &[SyncProjectedMutation],
                _holds_exclusive_lease: bool,
            ) -> Result<(), DomainError> {
                Ok(())
            }
            fn finish_sync_session(&self) {
                self.finishes.fetch_add(1, Ordering::AcqRel);
            }
        }

        let temp = tempfile::tempdir().expect("create tempdir");
        let projection = Arc::new(CountingProjection {
            finishes: AtomicUsize::new(0),
        });
        let policy = ResolvedDatasetPolicy::from_selection(&DatasetSelection::new(
            DATASET_POLICY_VERSION,
            vec!["settings.core".to_string()],
        ))
        .expect("resolve settings.core policy");
        let ws = Arc::new(
            TauriTavernSyncWorkspace::new(
                temp.path().to_path_buf(),
                super::empty_database_access(),
            )
            .with_projection(Some(projection.clone())),
        );

        // Pull (`receiving = true`) must release transient handoff bytes before `prepare()` returns
        // so download sessions never retain cached projection payloads.
        let prepared_pull = ws
            .clone()
            .prepare(policy.clone(), true)
            .await
            .expect("prepare pull");
        assert_eq!(projection.finishes.load(Ordering::Acquire), 1);
        drop(prepared_pull);
        assert_eq!(projection.finishes.load(Ordering::Acquire), 2);

        // Push (`receiving = false`) must keep handoff intact across `prepare()` for `read_file`,
        // then clear it when the prepared workspace drops.
        let prepared_push = ws
            .clone()
            .prepare(policy, false)
            .await
            .expect("prepare push");
        assert_eq!(projection.finishes.load(Ordering::Acquire), 2);
        drop(prepared_push);
        assert_eq!(projection.finishes.load(Ordering::Acquire), 3);
    }
}
