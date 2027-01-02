use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use ttsync_contract::manifest::{ManifestEntryV2, ManifestV2};
use ttsync_contract::path::SyncPath;
use ttsync_core::dataset::ResolvedDatasetPolicy;

use tt_domain::errors::DomainError;

pub type SkipSyncPathFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub async fn scan_manifest_with_policy(
    sync_root: PathBuf,
    policy: ResolvedDatasetPolicy,
) -> Result<ManifestV2, DomainError> {
    scan_manifest_with_policy_skipping(sync_root, policy, None).await
}

pub async fn scan_manifest_with_policy_skipping(
    sync_root: PathBuf,
    policy: ResolvedDatasetPolicy,
    skip_file: Option<SkipSyncPathFn>,
) -> Result<ManifestV2, DomainError> {
    tokio::task::spawn_blocking(move || {
        scan_manifest_sync_with_skip(&sync_root, &policy, skip_file.as_deref())
    })
    .await
    .map_err(|error| DomainError::InternalError(error.to_string()))?
}

#[cfg(test)]
fn scan_manifest_sync(
    sync_root: &Path,
    policy: &ResolvedDatasetPolicy,
) -> Result<ManifestV2, DomainError> {
    scan_manifest_sync_with_skip(sync_root, policy, None)
}

fn scan_manifest_sync_with_skip(
    sync_root: &Path,
    policy: &ResolvedDatasetPolicy,
    skip_file: Option<&(dyn Fn(&str) -> bool + Send + Sync)>,
) -> Result<ManifestV2, DomainError> {
    let mut entries = Vec::new();

    for directory in policy.scan_roots() {
        if is_lumen_virtual_record_path(directory) {
            continue;
        }
        let root = sync_root.join(directory);
        if !root.exists() {
            continue;
        }
        if !root.is_dir() {
            return Err(DomainError::InvalidData(format!(
                "Sync scope root is not a directory: {}",
                root.display()
            )));
        }

        scan_dir_recursive(sync_root, &root, policy, skip_file, &mut entries)?;
    }

    for file in policy.files() {
        if is_lumen_virtual_record_path(file)
            || !policy.contains_path(file)
            || skip_file.is_some_and(|skip| skip(file))
        {
            continue;
        }

        let path = sync_root.join(file);
        if !path.exists() {
            continue;
        }
        if !path.is_file() {
            return Err(DomainError::InvalidData(format!(
                "Sync scope root is not a file: {}",
                path.display()
            )));
        }

        entries.push(make_entry(sync_root, &path)?);
    }

    entries.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
    Ok(ManifestV2 { entries })
}

fn scan_dir_recursive(
    sync_root: &Path,
    dir: &Path,
    policy: &ResolvedDatasetPolicy,
    skip_file: Option<&(dyn Fn(&str) -> bool + Send + Sync)>,
    entries: &mut Vec<ManifestEntryV2>,
) -> Result<(), DomainError> {
    for entry in std::fs::read_dir(dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read directory {}: {}",
            dir.display(),
            error
        ))
    })? {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read directory entry in {}: {}",
                dir.display(),
                error
            ))
        })?;

        let file_type = entry.file_type().map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read file type for {}: {}",
                entry.path().display(),
                error
            ))
        })?;

        let entry_path = entry.path();

        if file_type.is_symlink() {
            return Err(DomainError::InvalidData(format!(
                "Symlinks are not supported in sync scope: {}",
                entry_path.display()
            )));
        }

        let relative = entry_path
            .strip_prefix(sync_root)
            .map_err(|error| DomainError::InternalError(error.to_string()))?;
        let relative = normalize_relative_path(relative)?;

        if is_tauritavern_runtime_cache(&relative)
            || is_lumen_virtual_record_path(&relative)
            || ttsync_core::dataset::is_excluded(&relative)
        {
            continue;
        }

        if file_type.is_dir() {
            if !policy.should_descend_dir(&relative) {
                continue;
            }

            scan_dir_recursive(sync_root, &entry_path, policy, skip_file, entries)?;
            continue;
        }

        if file_type.is_file()
            && policy.contains_path(&relative)
            && !skip_file.is_some_and(|skip| skip(&relative))
        {
            entries.push(make_entry(sync_root, &entry_path)?);
        }
    }

    Ok(())
}

/// Virtual LT-Sync Policy v2 SQLite record tree (`_lumen/...`). Never scanned from local disk
/// even if stale files exist, because records are projected exclusively from SQLite.
pub(crate) fn is_lumen_virtual_record_path(relative: &str) -> bool {
    relative == "_lumen" || relative.starts_with("_lumen/")
}

fn is_tauritavern_runtime_cache(relative: &str) -> bool {
    relative.starts_with("default-user/user/cache/")
        || relative.starts_with("_tauritavern/.staging/")
        || relative.starts_with("_tauritavern/legacy-flat-backup-")
        || matches!(
            relative,
            "_tauritavern/library.db"
                | "_tauritavern/library.db-wal"
                | "_tauritavern/library.db-shm"
                | "_tauritavern/library.db-journal"
        )
}

fn make_entry(sync_root: &Path, file_path: &Path) -> Result<ManifestEntryV2, DomainError> {
    let relative = file_path
        .strip_prefix(sync_root)
        .map_err(|error| DomainError::InternalError(error.to_string()))?;
    let relative = normalize_relative_path(relative)?;
    let path =
        SyncPath::new(relative).map_err(|error| DomainError::InvalidData(error.to_string()))?;

    let metadata = std::fs::metadata(file_path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read metadata for {}: {}",
            file_path.display(),
            error
        ))
    })?;

    let modified_ms = metadata
        .modified()
        .map_err(|error| DomainError::InternalError(error.to_string()))?
        .duration_since(UNIX_EPOCH)
        .map_err(|error| DomainError::InternalError(error.to_string()))?
        .as_millis() as u64;

    Ok(ManifestEntryV2 {
        path,
        size_bytes: metadata.len(),
        modified_ms,
        content_hash: None,
    })
}

fn normalize_relative_path(path: &Path) -> Result<String, DomainError> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => parts.push(value.to_str().ok_or_else(|| {
                DomainError::InvalidData("Path contains non-UTF-8 components".to_string())
            })?),
            Component::CurDir => continue,
            other => {
                return Err(DomainError::InvalidData(format!(
                    "Path contains unsupported component: {:?}",
                    other
                )));
            }
        }
    }

    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
    use ttsync_core::dataset::ResolvedDatasetPolicy;

    use super::scan_manifest_sync;

    #[test]
    fn session_profile_index_history_and_workspace_remain_local_in_all_sync_presets() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let chat_output = "_tauritavern/agent-workspaces/chats/ws/runs/chat-run/output/main.md";
        for relative in [
            chat_output,
            "_tauritavern/agent-workspaces/index/session-runs/session-run.json",
            "_tauritavern/agent-workspaces/sessions/profile.json",
            "_tauritavern/agent-workspaces/sessions/session/session.json",
            "_tauritavern/agent-workspaces/sessions/session/history.jsonl",
            "_tauritavern/agent-workspaces/sessions/session/workspace/work/note.md",
            "_tauritavern/agent-workspaces/sessions/session/workspace/tmp/check.js",
            "_tauritavern/agent-workspaces/sessions/session/runs/session-run/run.json",
        ] {
            let path = temp.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"{}").unwrap();
        }
        let default_policy = ResolvedDatasetPolicy::from_selection(
            &ttsync_core::dataset::lumen_tavern_default_selection(),
        )
        .unwrap();
        assert!(
            scan_manifest_sync(temp.path(), &default_policy)
                .unwrap()
                .entries
                .is_empty(),
            "session artifacts and workspace outputs must not be in default selection"
        );

        let full_policy = ResolvedDatasetPolicy::from_selection(
            &ttsync_core::dataset::lumen_tavern_full_selection(),
        )
        .unwrap();
        let manifest = scan_manifest_sync(temp.path(), &full_policy).unwrap();
        let paths: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, [chat_output]);
    }

    #[test]
    fn sync_policy_covers_policy_v2_record_packs_and_excludes_staging() {
        let backups_policy = ResolvedDatasetPolicy::from_selection(&DatasetSelection::new(
            DATASET_POLICY_VERSION,
            vec!["backups".to_string()],
        ))
        .expect("resolve backups dataset");

        assert!(backups_policy.contains_path("_lumen/records/chat_backups/b1.lrec.zst"));
        assert!(backups_policy.contains_path("_lumen/records/settings_snapshots/s1.lrec.zst"));
        assert!(!backups_policy.contains_path(
            "_lumen/records/chat_backups/.tmp-chat-backup-00000000000000000000000000000000"
        ));
        assert!(ttsync_core::dataset::is_excluded(
            "default-user/.staging/chat-commits/session.partial"
        ));
        assert!(ttsync_core::dataset::is_excluded(
            "default-user/characters/Alice.png.ltsync.tmp"
        ));
    }

    #[test]
    fn scan_manifest_excludes_sync_state_and_lumen_virtual_record_files() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let lan_sync_dir = temp
            .path()
            .join("default-user")
            .join("user")
            .join("lan-sync");
        let user_cache_dir = temp.path().join("default-user").join("user").join("cache");

        for relative in [
            "default-user/characters/Alice.png",
            "default-user/user/files/note.txt",
            "default-user/image-metadata.json",
            "default-user/.staging/chat-commits/session.partial",
            "default-user/user/lan-sync/server-settings.json",
            "default-user/user/lan-sync/sync-preferences.json",
            "default-user/user/lan-sync/v2/identity.json",
            "default-user/user/lan-sync/v2/peers.json",
            "default-user/user/lan-sync/tt-sync-v2/identity.json",
            "default-user/user/lan-sync/tt-sync-v2/paired-servers.json",
            "default-user/user/cache/runtime-state.json",
            "_lumen/records/settings/core.lrec.zst",
            "_lumen/records/chats/character/alice__c1.lrec.zst",
            "_lumen/records/mcp/prod.lrec.zst",
            "_lumen/records/world_compiler_ir/book.lrec.zst",
            "_tauritavern/prompt-cache/cache.json",
            "_tauritavern/library.db",
            "_tauritavern/skills/installed/demo/SKILL.md",
            "_tauritavern/extension-store/demo-ext/kv.json",
            "_tauritavern/agent-workspaces/chats/workspace/runs/run-done/model-responses/round-001.json",
        ] {
            let full = temp.path().join(relative);
            std::fs::create_dir_all(full.parent().unwrap()).expect("create parent");
            std::fs::write(&full, b"payload").expect("write fixture");
        }
        assert!(lan_sync_dir.is_dir());
        assert!(user_cache_dir.is_dir());

        let policy = ResolvedDatasetPolicy::lumen_tavern_default();
        let manifest = scan_manifest_sync(temp.path(), &policy).expect("scan manifest");
        let paths = manifest
            .entries
            .into_iter()
            .map(|entry| entry.path.to_string())
            .collect::<Vec<_>>();

        for included in [
            "default-user/characters/Alice.png",
            "default-user/user/files/note.txt",
            "default-user/image-metadata.json",
            "_tauritavern/skills/installed/demo/SKILL.md",
            "_tauritavern/extension-store/demo-ext/kv.json",
        ] {
            assert!(
                paths.contains(&included.to_string()),
                "static Policy v2 disk file {included} must appear in manifest; got {paths:?}"
            );
        }

        for excluded in [
            "default-user/user/lan-sync/server-settings.json",
            "default-user/user/lan-sync/sync-preferences.json",
            "default-user/user/lan-sync/v2/identity.json",
            "default-user/user/lan-sync/v2/peers.json",
            "default-user/user/lan-sync/tt-sync-v2/identity.json",
            "default-user/user/lan-sync/tt-sync-v2/paired-servers.json",
            "default-user/user/cache/runtime-state.json",
            "default-user/.staging/chat-commits/session.partial",
            "_lumen/records/settings/core.lrec.zst",
            "_lumen/records/chats/character/alice__c1.lrec.zst",
            "_lumen/records/mcp/prod.lrec.zst",
            "_lumen/records/world_compiler_ir/book.lrec.zst",
            "_tauritavern/prompt-cache/cache.json",
            "_tauritavern/library.db",
            "_tauritavern/agent-workspaces/chats/workspace/runs/run-done/model-responses/round-001.json",
        ] {
            assert!(
                !paths.contains(&excluded.to_string()),
                "{excluded} must never be scanned from local disk"
            );
        }

        assert!(policy.contains_path("_lumen/records/world_books/lore.lrec.zst"));
        assert!(policy.contains_path("_lumen/records/world_compiler_ir/lore.lrec.zst"));
        assert!(policy.contains_path("_lumen/records/mcp/prod.lrec.zst"));
        assert!(policy.contains_path("_lumen/records/agent_persistent_states/state-1.lrec.zst"));
    }
}
