use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tt_ports::database::{DatabaseFileAccess, DatabaseMaintenanceGuard};
use tt_ports::sync::{SyncPrimaryStorageProjection, SyncProjectedEntry, SyncProjectedMutation};
use ttsync_core::database::namespace_directory;
use ttsync_fs::databases::DatabaseTransfer;

use tokio::io::{AsyncRead, AsyncReadExt};
use ttsync_client::{ClientWorkspace, WorkspaceWriteError};
use ttsync_contract::manifest::{ManifestEntryV2, ManifestV2};
use ttsync_contract::path::SyncPath;
use ttsync_core::dataset::ResolvedDatasetPolicy;
use ttsync_core::error::SyncError;

use crate::sync::http_client::domain_error_to_sync;
use crate::tt_sync::fs::scan_manifest_with_policy;
use crate::{sync_fs, sync_transfer};

struct PreparedProjectionState {
    policy: ResolvedDatasetPolicy,
    snapshot: BTreeMap<String, SyncProjectedEntry>,
    staged_mutations: Mutex<Vec<SyncProjectedMutation>>,
    committed: AtomicBool,
}

pub struct TauriTavernSyncWorkspace {
    sync_root: PathBuf,
    database: Arc<dyn DatabaseFileAccess>,
    projection: Option<Arc<dyn SyncPrimaryStorageProjection>>,
    prepared_projection: Option<PreparedProjectionState>,
    transfer: Option<DatabaseTransfer>,
    _guard: Option<Arc<DatabaseMaintenanceGuard>>,
}

impl TauriTavernSyncWorkspace {
    pub fn new(sync_root: PathBuf, database: Arc<dyn DatabaseFileAccess>) -> Self {
        Self {
            sync_root,
            database,
            projection: None,
            prepared_projection: None,
            transfer: None,
            _guard: None,
        }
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
            let scan_policy = policy.clone();
            let holds_exclusive_lease = guard.is_some();
            let blocking_guard = guard.clone();
            let projected_entries = tokio::task::spawn_blocking(move || {
                // Keep the exclusive guard alive inside the blocking task even if `prepare` is cancelled.
                let _guard = blocking_guard;
                projection.scan_selected_metadata(
                    &|rel| scan_policy.contains_path(rel),
                    holds_exclusive_lease,
                )
            })
            .await
            .map_err(|error| SyncError::Internal(error.to_string()))?
            .map_err(domain_error_to_sync)?;

            let mut snapshot = BTreeMap::new();
            for entry in projected_entries {
                snapshot.insert(entry.relative_path.clone(), entry);
            }
            Some(PreparedProjectionState {
                policy,
                snapshot,
                staged_mutations: Mutex::new(Vec::new()),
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
            _guard: guard,
        }))
    }

    fn set_plan(&self, plan: &ttsync_contract::plan::SyncPlan) {
        if let Some(transfer) = &self.transfer {
            transfer.set_plan(plan);
        }
    }

    fn is_applied(&self, path: &str) -> bool {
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
                let sync_path = SyncPath::new(relative_path).map_err(|error| {
                    commit_error(SyncError::InvalidData(error.to_string()), shadow_changed)
                })?;
                let full_path = self.resolve(&sync_path);
                match tokio::fs::symlink_metadata(&full_path).await {
                    Ok(_) => {
                        if let Err(error) =
                            sync_fs::delete_sync_file(&self.sync_root, &sync_path).await
                        {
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
                        return Err(commit_error(
                            SyncError::Io(format!("inspect shadow sync file {sync_path}: {error}")),
                            shadow_changed,
                        ));
                    }
                }
            }

            if !mutations.is_empty() {
                let blocking_guard = self._guard.clone();
                let holds_exclusive_lease = blocking_guard.is_some();
                let apply_result = tokio::task::spawn_blocking(move || {
                    // Keep the exclusive guard alive inside the blocking task even if `commit`
                    // is cancelled and the last external Arc<TauriTavernSyncWorkspace> is dropped.
                    let _guard = blocking_guard;
                    projection.apply_mutations(&mutations, holds_exclusive_lease)
                })
                .await
                .map_err(|error| SyncError::Internal(error.to_string()))
                .and_then(|res| res.map_err(domain_error_to_sync));
                if let Err(error) = apply_result {
                    return Err(commit_error(error, shadow_changed));
                }
            }
            prepared.committed.store(true, Ordering::Release);
        }

        Ok(())
    }

    async fn scan(&self, policy: ResolvedDatasetPolicy) -> Result<ManifestV2, SyncError> {
        let mut manifest = scan_manifest_with_policy(self.sync_root.clone(), policy.clone())
            .await
            .map_err(domain_error_to_sync)?;

        if let Some(prepared) = &self.prepared_projection {
            // SQLite is authoritative for SQLite-owned paths; never double-emit shadow files.
            manifest
                .entries
                .retain(|entry| !self.is_sqlite_owned(entry.path.as_str()));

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
            return Ok(Box::new(Cursor::new(file.bytes)));
        }

        let file = tokio::fs::File::open(self.resolve(path))
            .await
            .map_err(|error| SyncError::Io(error.to_string()))?;
        Ok(Box::new(file))
    }

    async fn write_file(
        &self,
        path: &SyncPath,
        data: &mut (dyn AsyncRead + Send + Unpin),
        modified_ms: u64,
    ) -> Result<(), WorkspaceWriteError> {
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
            let mut bytes = Vec::new();
            data.read_to_end(&mut bytes).await.map_err(|error| {
                WorkspaceWriteError::unchanged(SyncError::Io(format!(
                    "Failed to buffer incoming sync payload {path}: {error}"
                )))
            })?;
            let mut staged = prepared.staged_mutations.lock().map_err(|_| {
                WorkspaceWriteError::unchanged(SyncError::Internal(
                    "Sync projection staging lock poisoned".to_string(),
                ))
            })?;
            staged.push(SyncProjectedMutation::Upsert {
                relative_path: path.as_str().to_owned(),
                bytes,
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
            SyncProjectedMutation::Upsert { relative_path, .. } => {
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
}
