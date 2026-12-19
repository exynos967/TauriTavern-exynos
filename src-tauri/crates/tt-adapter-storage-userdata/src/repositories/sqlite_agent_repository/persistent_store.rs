use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_adapter_storage_core::sqlite::{exec, now_epoch_ms, query_optional};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::{
    AgentRun, WorkspaceManifest, WorkspacePersistentChange, WorkspacePersistentChangeSet,
    WorkspaceRootCommit, WorkspaceRootMount, WorkspaceRootScope,
};
use tt_domain::models::chat_state::compute_chat_state_digest;
use tt_ports::repositories::agent_run_repository::AgentRunRepository;
use tt_ports::repositories::workspace_repository::WorkspaceRepository;

use super::fs_tree::{copy_directory_contents, scan_workspace_tree};
use super::{SqliteAgentRepository, read_run_json_column, validate_workspace_root_path};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersistentSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_state_id: Option<String>,
    files: Vec<PersistentSnapshotFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directories: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersistentSnapshotFile {
    pub(super) path: String,
    pub(super) sha256: String,
    pub(super) bytes: u64,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct PersistentTree {
    pub(super) files: Vec<PersistentSnapshotFile>,
    pub(super) directories: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersistentStateManifest {
    version: u32,
    state_id: String,
    run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_state_id: Option<String>,
    created_at: DateTime<Utc>,
    files: Vec<PersistentSnapshotFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directories: Option<Vec<String>>,
    changes: Vec<WorkspacePersistentChange>,
}

impl SqliteAgentRepository {
    pub(super) async fn initialize_projected_roots(
        &self,
        run: &AgentRun,
        manifest: &WorkspaceManifest,
        run_dir: &Path,
    ) -> Result<PersistentSnapshot, DomainError> {
        let chat = run.chat_target()?;
        let base_state = match chat.persist_base_state_id.as_deref() {
            Some(state_id) => {
                self.resolve_persistent_state_disk_and_manifest(&run.workspace_id, state_id)
                    .await?
            }
            None => None,
        };
        let roots = persistent_roots(manifest)?;
        for root in &roots {
            let run_root = run_dir.join(root);
            fs::create_dir_all(&run_root)
                .await
                .map_err(|e| DomainError::file_io("initialize persist", root, e))?;
            if let Some((base_dir, state)) = &base_state {
                if !state_root_exists(base_dir, root, state).await? {
                    continue;
                }
                copy_directory_contents(&base_dir.join(root), &run_root).await?;
            }
        }
        let tree = scan_tree(run_dir, &roots).await?;
        Ok(PersistentSnapshot {
            base_state_id: chat.persist_base_state_id.clone(),
            files: tree.files,
            directories: Some(tree.directories),
        })
    }

    pub(super) async fn publish_persistent_state(
        &self,
        run_id: &str,
        previous_state_id: Option<&str>,
    ) -> Result<WorkspacePersistentChangeSet, DomainError> {
        let run = self.load_run(run_id).await?;
        run.chat_target()?;
        let run_dir = self.run_dir(&run)?;
        let roots = persistent_roots(&self.read_manifest(run_id).await?)?;

        let rid = run_id.to_owned();
        let snapshot: PersistentSnapshot = self
            .library
            .read_async(move |conn| {
                read_run_json_column(conn, "input_persist_json", &rid, "persist snapshot")?
                    .ok_or_else(|| {
                        DomainError::NotFound(format!(
                            "Persistent snapshot not found for run {rid}"
                        ))
                    })
            })
            .await?;

        let directories = match snapshot.directories {
            Some(directories) => directories,
            None => match snapshot.base_state_id.as_deref() {
                Some(id) => match self
                    .resolve_persistent_state_disk_and_manifest(&run.workspace_id, id)
                    .await?
                {
                    Some((dir, state)) => state_directories(&dir, &state, &roots).await?,
                    None => Vec::new(),
                },
                None => Vec::new(),
            },
        };
        let base = PersistentTree {
            files: snapshot.files,
            directories,
        };
        let current = scan_tree(&run_dir, &roots).await?;
        let computed_changes = persistent_changes(&base, &current);
        let normalized_previous_id = previous_state_id.map(str::trim).filter(|id| !id.is_empty());

        if let Some(id) = normalized_previous_id {
            // Case 1: Idempotent retry of a previously published persist state whose own manifest
            // directory (`previous.state_id == id`) matches the current `persist/` tree.
            if let Some((dir, previous)) = self
                .resolve_persistent_state_disk_and_manifest(&run.workspace_id, id)
                .await?
                && previous.state_id == id
                && snapshot.base_state_id == previous.base_state_id
                && current.files == previous.files
                && current.directories == state_directories(&dir, &previous, &roots).await?
            {
                return Ok(WorkspacePersistentChangeSet {
                    state_id: previous.state_id,
                    base_state_id: previous.base_state_id,
                    changes: previous.changes,
                });
            }

            // Case 2: This run already committed an intermediate branch state version (e.g. EJS
            // output side effects during `workspace_commit`) that inherited `base_state_id`'s
            // `persist_manifest_json`, and `persist/` files/directories did not change. Reuse
            // that run-owned state directly so branch variables and persistent `@INJECT`s are
            // preserved without creating a redundant state node.
            if computed_changes.is_empty()
                && current.files == base.files
                && current.directories == base.directories
            {
                let ws_key = run.workspace_id.clone();
                let candidate_id = id.to_owned();
                let candidate_run_id: Option<Option<String>> = self
                    .library
                    .read_async(move |conn| {
                        query_optional(
                            conn,
                            "SELECT run_id FROM chat_state_versions
                             WHERE workspace_key = ?1 AND state_id = ?2",
                            params![ws_key, candidate_id],
                            |r| r.get::<_, Option<String>>(0),
                            "Check previous chat_state_version owner before persist commit",
                        )
                    })
                    .await?;
                if matches!(candidate_run_id, Some(Some(ref owner)) if owner == &run.id) {
                    return Ok(WorkspacePersistentChangeSet {
                        state_id: id.to_owned(),
                        base_state_id: snapshot.base_state_id,
                        changes: Vec::new(),
                    });
                }
            }
        }

        let result = WorkspacePersistentChangeSet {
            state_id: Uuid::new_v4().to_string(),
            base_state_id: snapshot.base_state_id,
            changes: computed_changes,
        };
        let state_dir = self.persistent_state_dir(&run.workspace_id, &result.state_id)?;
        let states_dir = state_dir.parent().expect("state directory has a parent");
        fs::create_dir_all(states_dir)
            .await
            .map_err(|e| DomainError::file_io("create persistent states", run_id, e))?;
        let temp = states_dir.join(format!(
            ".{}.tmp-{}",
            result.state_id,
            Uuid::new_v4().simple()
        ));
        fs::create_dir(&temp)
            .await
            .map_err(|e| DomainError::file_io("stage persist", run_id, e))?;

        let manifest = PersistentStateManifest {
            version: 2,
            state_id: result.state_id.clone(),
            run_id: run.id.clone(),
            base_state_id: result.base_state_id.clone(),
            created_at: Utc::now(),
            files: current.files.clone(),
            directories: Some(current.directories.clone()),
            changes: result.changes.clone(),
        };
        let manifest_json = serde_json::to_string_pretty(&manifest).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize persistent manifest: {error}"))
        })?;

        let publication = async {
            copy_tree(&run_dir, &temp, &roots, &current).await?;
            fs::rename(&temp, &state_dir)
                .await
                .map_err(|e| DomainError::file_io("publish persist", &result.state_id, e))
        }
        .await;
        if let Err(error) = publication {
            let _ = fs::remove_dir_all(&temp).await;
            return Err(error);
        }

        let ws_key = run.workspace_id.clone();
        let st_id = result.state_id.clone();
        // Chain after any run-owned intermediate branch state (e.g. EJS output side effects) so
        // `variables_json` and `scene_working_set_json` committed during `workspace_commit` are
        // preserved alongside the new `persist/` snapshot.
        let effective_parent_id = normalized_previous_id
            .map(ToOwned::to_owned)
            .or_else(|| result.base_state_id.clone());
        let run_id_owned = run.id.clone();
        let now = now_epoch_ms();
        let db_res = self
            .library
            .tx_async(move |tx| {
                // Inherit branch variables and scene working set from effective parent state so
                // Agent `persist/` publications never reset branch state.
                let (variables_json, scene_working_set_json) =
                    if let Some(pid) = effective_parent_id.as_deref() {
                        query_optional(
                            tx,
                            "SELECT variables_json, scene_working_set_json
                         FROM chat_state_versions
                         WHERE workspace_key = ?1 AND state_id = ?2",
                            params![&ws_key, pid],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                            "Read parent chat_state_version for persist commit",
                        )?
                        .unwrap_or_else(|| ("{}".to_string(), "{}".to_string()))
                    } else {
                        ("{}".to_string(), "{}".to_string())
                    };
                let digest = compute_chat_state_digest(
                    &variables_json,
                    &scene_working_set_json,
                    Some(&manifest_json),
                );
                exec(
                    tx,
                    "INSERT INTO chat_state_versions
                        (workspace_key, state_id, parent_state_id, run_id,
                         variables_json, scene_working_set_json, persist_manifest_json,
                         content_digest, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        ws_key,
                        st_id,
                        effective_parent_id,
                        run_id_owned,
                        variables_json,
                        scene_working_set_json,
                        manifest_json,
                        digest,
                        now
                    ],
                    "Insert chat_state_version with persist manifest",
                )?;
                Ok(())
            })
            .await;

        if let Err(error) = db_res {
            let _ = fs::remove_dir_all(&state_dir).await;
            return Err(error);
        }

        Ok(result)
    }

    /// Resolves `(disk_state_dir, PersistentStateManifest)` for `state_id` in `chat_state_versions`.
    /// Returns `Ok(None)` when `state_id` exists in `chat_state_versions` with no `persist/` tree yet.
    /// Supports shared disk directories when a later non-Agent state version carries an earlier
    /// Agent state's `persist_manifest_json`.
    pub(super) async fn resolve_persistent_state_disk_and_manifest(
        &self,
        workspace_id: &str,
        state_id: &str,
    ) -> Result<Option<(PathBuf, PersistentStateManifest)>, DomainError> {
        let dir = self.persistent_state_dir(workspace_id, state_id)?;
        let ws_key = workspace_id.to_owned();
        let st_id = state_id.to_owned();
        let db_row: Option<Option<String>> = self
            .library
            .read_async(move |conn| {
                query_optional(
                    conn,
                    "SELECT persist_manifest_json FROM chat_state_versions
                     WHERE workspace_key = ?1 AND state_id = ?2",
                    params![ws_key, st_id],
                    |r| r.get::<_, Option<String>>(0),
                    "Load chat_state_version persist manifest",
                )
            })
            .await?;

        match db_row {
            Some(Some(raw)) => {
                let manifest = parse_and_validate_manifest(state_id, &raw, true)?;
                let disk_dir = self.persistent_state_dir(workspace_id, &manifest.state_id)?;
                let dir_exists = inspect_state_dir(&disk_dir, &manifest.state_id).await?;
                if !dir_exists && !manifest.files.is_empty() {
                    return Err(DomainError::NotFound(format!(
                        "agent.persistent_state_not_found: {}",
                        disk_dir.display()
                    )));
                }
                Ok(Some((disk_dir, manifest)))
            }
            Some(None) => Ok(None),
            None => {
                // Fallback to legacy on-disk manifest.json if a state directory was placed externally.
                let dir_exists = inspect_state_dir(&dir, state_id).await?;
                if !dir_exists {
                    return Err(DomainError::NotFound(format!(
                        "agent.persistent_state_not_found: {}",
                        dir.display()
                    )));
                }
                let fallback_path = dir.join("manifest.json");
                let raw = fs::read_to_string(&fallback_path).await.map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        DomainError::NotFound(format!(
                            "agent.persistent_state_not_found: {}",
                            dir.display()
                        ))
                    } else {
                        DomainError::file_io("read persistent state manifest", state_id, error)
                    }
                })?;
                let manifest = parse_and_validate_manifest(state_id, &raw, false)?;
                Ok(Some((dir, manifest)))
            }
        }
    }

    pub(super) async fn read_persistent_state_manifest(
        &self,
        workspace_id: &str,
        _dir: &Path,
        state_id: &str,
    ) -> Result<Option<PersistentStateManifest>, DomainError> {
        Ok(self
            .resolve_persistent_state_disk_and_manifest(workspace_id, state_id)
            .await?
            .map(|(_, manifest)| manifest))
    }
}

async fn inspect_state_dir(dir: &Path, state_id: &str) -> Result<bool, DomainError> {
    match fs::symlink_metadata(dir).await {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(DomainError::InvalidData(format!(
            "agent.persistent_state_invalid: {}",
            dir.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(DomainError::file_io(
            "read persistent state",
            state_id,
            error,
        )),
    }
}

fn parse_and_validate_manifest(
    expected_state_id: &str,
    raw: &str,
    allow_shared_ancestor_manifest: bool,
) -> Result<PersistentStateManifest, DomainError> {
    let manifest: PersistentStateManifest = serde_json::from_str(raw).map_err(|error| {
        DomainError::InvalidData(format!(
            "Invalid persistent state manifest {expected_state_id}: {error}"
        ))
    })?;
    if !matches!(manifest.version, 1 | 2) {
        return Err(DomainError::InvalidData(format!(
            "agent.persistent_state_version_unsupported: {}",
            manifest.version
        )));
    }
    if !allow_shared_ancestor_manifest && manifest.state_id != expected_state_id {
        return Err(DomainError::InvalidData(format!(
            "agent.persistent_state_manifest_mismatch: {} != {expected_state_id}",
            manifest.state_id
        )));
    }
    if manifest.version == 2 && manifest.directories.is_none() {
        return Err(DomainError::InvalidData(format!(
            "Persistent state {expected_state_id} is missing directories"
        )));
    }
    Ok(manifest)
}

async fn scan_tree(dir: &Path, roots: &[String]) -> Result<PersistentTree, DomainError> {
    let mut tree = PersistentTree::default();
    for root in roots {
        let entries = scan_workspace_tree(&dir.join(root), root, true).await?;
        tree.files.extend(entries.files);
        tree.directories.extend(entries.directories);
    }
    tree.files.sort_by(|a, b| a.path.cmp(&b.path));
    tree.directories.sort();
    Ok(tree)
}

async fn state_directories(
    dir: &Path,
    state: &PersistentStateManifest,
    roots: &[String],
) -> Result<Vec<String>, DomainError> {
    if let Some(directories) = &state.directories {
        return Ok(directories.clone());
    }
    let mut directories = Vec::new();
    for root in roots {
        if state_root_exists(dir, root, state).await? {
            directories.extend(
                scan_workspace_tree(&dir.join(root), root, false)
                    .await?
                    .directories,
            );
        }
    }
    directories.sort();
    Ok(directories)
}

async fn state_root_exists(
    dir: &Path,
    root: &str,
    state: &PersistentStateManifest,
) -> Result<bool, DomainError> {
    match fs::symlink_metadata(dir.join(root)).await {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(DomainError::InvalidData(format!(
            "agent.persistent_state_root_invalid: {root}"
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let root_prefix = format!("{root}/");
            let has_files = state
                .files
                .iter()
                .any(|file| file.path.starts_with(&root_prefix));
            let has_dirs = state.version == 2
                && state
                    .directories
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|entry| entry.starts_with(&root_prefix));
            if !has_files && !has_dirs {
                Ok(false)
            } else {
                Err(DomainError::InvalidData(format!(
                    "agent.persistent_state_root_missing: state `{}` is missing root `{root}`",
                    state.state_id
                )))
            }
        }
        Err(error) => Err(DomainError::file_io("read persistent root", root, error)),
    }
}

fn persistent_changes(
    base: &PersistentTree,
    current: &PersistentTree,
) -> Vec<WorkspacePersistentChange> {
    use WorkspacePersistentChange as Change;
    let old: BTreeMap<_, _> = base
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let new: BTreeMap<_, _> = current
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let old_dirs: BTreeSet<_> = base.directories.iter().collect();
    let new_dirs: BTreeSet<_> = current.directories.iter().collect();
    let mut changes = Vec::new();
    for path in old.keys().filter(|path| !new.contains_key(**path)) {
        changes.push(Change::Deleted {
            path: (*path).to_string(),
        });
    }
    for path in old_dirs.difference(&new_dirs) {
        changes.push(Change::DirectoryDeleted {
            path: (*path).clone(),
        });
    }
    for file in &current.files {
        match old.get(file.path.as_str()) {
            Some(previous) if *previous == file => {}
            Some(_) => changes.push(Change::Modified {
                path: file.path.clone(),
                sha256: file.sha256.clone(),
                bytes: file.bytes,
            }),
            None => changes.push(Change::Added {
                path: file.path.clone(),
                sha256: file.sha256.clone(),
                bytes: file.bytes,
            }),
        }
    }
    for path in new_dirs.difference(&old_dirs) {
        changes.push(Change::DirectoryAdded {
            path: (*path).clone(),
        });
    }
    changes.sort_by(|a, b| a.path().cmp(b.path()));
    changes
}

async fn copy_tree(
    source: &Path,
    target: &Path,
    roots: &[String],
    tree: &PersistentTree,
) -> Result<(), DomainError> {
    for directory in roots.iter().chain(&tree.directories) {
        fs::create_dir_all(target.join(directory))
            .await
            .map_err(|e| DomainError::file_io("copy persistent directory", directory, e))?;
    }
    for entry in &tree.files {
        let mut reader = fs::File::open(source.join(&entry.path))
            .await
            .map_err(|e| DomainError::file_io("copy persistent file", &entry.path, e))?;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target.join(&entry.path))
            .await
            .map_err(|e| DomainError::file_io("copy persistent file", &entry.path, e))?;
        tokio::io::copy(&mut reader, &mut writer)
            .await
            .map_err(|e| DomainError::file_io("copy persistent file", &entry.path, e))?;
        writer
            .flush()
            .await
            .map_err(|e| DomainError::file_io("flush persistent file", &entry.path, e))?;
        writer
            .sync_all()
            .await
            .map_err(|e| DomainError::file_io("sync persistent file", &entry.path, e))?;
    }
    Ok(())
}

pub(super) fn persistent_roots(manifest: &WorkspaceManifest) -> Result<Vec<String>, DomainError> {
    let mut roots = Vec::new();
    for root in &manifest.roots {
        if root.lifecycle != tt_domain::models::agent::WorkspaceRootLifecycle::Persistent {
            continue;
        }
        if root.scope != WorkspaceRootScope::Chat
            || root.mount != WorkspaceRootMount::ProjectedOverlay
            || root.commit != WorkspaceRootCommit::OnRunCompleted
        {
            return Err(DomainError::InvalidData(format!(
                "Unsupported persistent workspace root `{}`",
                root.path
            )));
        }
        roots.push(validate_workspace_root_path(&root.path)?);
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::{PersistentSnapshotFile, PersistentStateManifest, state_root_exists};

    #[tokio::test]
    async fn state_root_exists_allows_missing_empty_v2_root_and_rejects_missing_entries() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing_state_dir = temp.path().join("state-1");
        let empty = PersistentStateManifest {
            version: 2,
            state_id: "state-1".to_string(),
            run_id: "run-1".to_string(),
            base_state_id: None,
            created_at: Utc::now(),
            files: Vec::new(),
            directories: Some(Vec::new()),
            changes: Vec::new(),
        };
        assert!(
            !state_root_exists(&missing_state_dir, "persist", &empty)
                .await
                .unwrap()
        );

        let with_dir = PersistentStateManifest {
            directories: Some(vec!["persist/sub".to_string()]),
            ..empty.clone()
        };
        assert!(
            state_root_exists(&missing_state_dir, "persist", &with_dir)
                .await
                .unwrap_err()
                .to_string()
                .contains("agent.persistent_state_root_missing")
        );

        let with_file = PersistentStateManifest {
            files: vec![PersistentSnapshotFile {
                path: "persist/a.txt".to_string(),
                sha256: "abc".to_string(),
                bytes: 3,
            }],
            ..empty
        };
        assert!(
            state_root_exists(&missing_state_dir, "persist", &with_file)
                .await
                .unwrap_err()
                .to_string()
                .contains("agent.persistent_state_root_missing")
        );
    }
}
