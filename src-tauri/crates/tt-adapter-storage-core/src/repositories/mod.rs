pub mod chat_state;
use std::collections::BTreeSet;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;

use crate::file_system::{
    NoOverwritePublishOutcome, publish_file_no_overwrite_with_fallback_hook_blocking,
};
use crate::sqlite::migration::{files_have_identical_bytes, is_strict_file_prefix, sha256_hex};

mod file_asset_repository;
mod file_grant_repository;
mod file_launch_record_repository;
mod settings_fields;
mod sqlite_chat_repository;
mod sqlite_config_repositories;
mod sqlite_preset_repository;
mod sqlite_script_repository;
mod sqlite_settings_repository;

pub use file_asset_repository::FileAssetRepository;
pub use file_grant_repository::FileGrantRepository;
pub use file_launch_record_repository::FileLaunchRecordRepository;
pub use settings_fields::validate_user_settings_blocking;
pub use sqlite_chat_repository::SqliteChatRepository;
pub use sqlite_config_repositories::{
    SqliteExtensionStoreRepository, SqliteGroupRepository, SqliteLlmConnectionRepository,
    SqliteMcpServerRepository, SqlitePromptCacheRepository, SqliteQuickReplyRepository,
    SqliteSecretRepository, SqliteThemeRepository,
};
pub use sqlite_preset_repository::{
    ALL_PRESET_TYPES, ALL_SYNC_PRESET_BUCKETS, DefaultPresetAssetReader, SqlitePresetRepository,
    SyncPresetBucket, preset_type_db_key, sync_preset_bucket_from_db_type,
    sync_preset_bucket_from_dir_name, validate_preset_name,
};
pub use sqlite_script_repository::SqliteScriptRepository;
pub use sqlite_settings_repository::{
    META_LEGACY_MOVING_UI_MIGRATED, SqliteSettingsRepository, list_sorted_world_names,
    load_native_settings_from_sqlite, load_tauritavern_settings_for_data_root,
    load_tauritavern_settings_for_data_root_with_progress,
};

struct VecByteReader {
    data: Vec<u8>,
    offset: usize,
}

impl VecByteReader {
    fn new(data: Vec<u8>) -> Self {
        Self { data, offset: 0 }
    }
}

#[async_trait]
impl ByteReader for VecByteReader {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError> {
        if self.offset >= self.data.len() || max_bytes == 0 {
            return Ok(Vec::new());
        }
        let end = (self.offset + max_bytes).min(self.data.len());
        let chunk = self.data[self.offset..end].to_vec();
        self.offset = end;
        Ok(chunk)
    }
}

fn validate_store_identifier<'a>(
    raw: &'a str,
    scope: &str,
    label: &str,
) -> Result<&'a str, DomainError> {
    let value = raw.trim();
    if value.is_empty()
        || value.starts_with('.')
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(DomainError::InvalidData(format!(
            "Invalid {scope} store {label}: use [A-Za-z0-9_.-], without a leading dot"
        )));
    }
    Ok(value)
}

const LEGACY_CLEANUP_CLAIMS_DIR: &str = ".tauritavern-legacy-cleanup-claims";

#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyCleanupClaimMeta {
    relative_path: String,
}

/// Returns `true` ONLY when `path` is lexically below `protected_root` using strictly normal
/// path segments, NO intermediate ancestor directory between `protected_root` and `path` (nor
/// `path` itself) is a symlink, `path` is a regular file, AND the canonical parent directory
/// physically resolves strictly inside `canon_root`.
pub(crate) fn is_verified_contained_regular_file(
    protected_root: &Path,
    canon_root: &Path,
    path: &Path,
) -> bool {
    let Ok(rel) = path.strip_prefix(protected_root) else {
        return false;
    };
    let mut components = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(part) => components.push(part),
            _ => return false,
        }
    }
    if components.is_empty() {
        return false;
    }

    let mut cursor = protected_root.to_path_buf();
    for (idx, part) in components.iter().enumerate() {
        cursor.push(part);
        let Ok(meta) = std::fs::symlink_metadata(&cursor) else {
            return false;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            return false;
        }
        let is_last = idx + 1 == components.len();
        if is_last {
            if !ft.is_file() {
                return false;
            }
        } else if !ft.is_dir() {
            return false;
        }
    }

    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return false;
    };
    canon_parent.starts_with(canon_root)
}

fn write_synced_legacy_copying_marker(path: &Path) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    if let Err(error) = file.write_all(b"restore").and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

fn restore_legacy_claim_no_overwrite(
    claim_path: &Path,
    target: &Path,
    copying_marker_path: &Path,
) -> std::io::Result<bool> {
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut wrote_marker = false;
    // Publish without clobbering any concurrently created target (atomic `hard_link`, or
    // kernel-enforced `O_CREAT | O_EXCL` copy when the filesystem disallows hard links).
    match publish_file_no_overwrite_with_fallback_hook_blocking(claim_path, target, || {
        write_synced_legacy_copying_marker(copying_marker_path)?;
        wrote_marker = true;
        Ok(())
    }) {
        Ok(NoOverwritePublishOutcome::Published) => {
            let _ = std::fs::remove_file(copying_marker_path);
            let _ = std::fs::remove_file(claim_path);
            Ok(true)
        }
        Ok(NoOverwritePublishOutcome::AlreadyExists) => {
            if wrote_marker {
                let _ = std::fs::remove_file(copying_marker_path);
            }
            Ok(false)
        }
        Err(error) => {
            if wrote_marker
                && matches!(
                    std::fs::symlink_metadata(target),
                    Err(ref e) if e.kind() == ErrorKind::NotFound
                )
            {
                let _ = std::fs::remove_file(copying_marker_path);
            }
            tracing::warn!(
                claim = %claim_path.display(),
                target = %target.display(),
                "Cannot restore legacy claim without risk of overwriting target; retaining claim intact: {error}"
            );
            Ok(false)
        }
    }
}

/// Inspects `claims_dir` safely without following symlinks.
///
/// Returns:
/// - `Ok(true)` if `claims_dir` exists as a real non-symlink directory contained under `canon_root`.
/// - `Ok(false)` if `claims_dir` does not exist yet.
/// - `Err(())` if `claims_dir` is a symlink, non-directory, or escapes `canon_root` (caller MUST
///   refuse to touch or create it).
fn inspect_safe_claims_dir(canon_root: &Path, claims_dir: &Path) -> Result<bool, ()> {
    match std::fs::symlink_metadata(claims_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                tracing::warn!(
                    dir = %claims_dir.display(),
                    "Refusing to use legacy cleanup claims directory: path is a symlink or non-directory"
                );
                return Err(());
            }
            match std::fs::canonicalize(claims_dir) {
                Ok(canon_dir) if canon_dir.starts_with(canon_root) => Ok(true),
                _ => {
                    tracing::warn!(
                        dir = %claims_dir.display(),
                        "Refusing to use legacy cleanup claims directory: canonical path escapes protected root"
                    );
                    Err(())
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => {
            tracing::warn!(
                dir = %claims_dir.display(),
                "Refusing to use legacy cleanup claims directory; inspect failed: {error}"
            );
            Err(())
        }
    }
}

/// Independently recovers any leftover legacy cleanup claims from an interrupted run under
/// `protected_root`, even when no new cleanup candidates exist or migration already completed
/// (R2-P2-01). Fast-paths with a single `symlink_metadata` check when no claims directory exists.
pub(crate) async fn recover_interrupted_legacy_json_claims(protected_root: PathBuf) {
    let join_result = tokio::task::spawn_blocking(move || {
        let claims_dir = protected_root.join(LEGACY_CLEANUP_CLAIMS_DIR);
        let Ok(canon_root) = std::fs::canonicalize(&protected_root) else {
            return;
        };
        let Ok(true) = inspect_safe_claims_dir(&canon_root, &claims_dir) else {
            return;
        };
        recover_interrupted_legacy_claims(&protected_root, &canon_root, &claims_dir);
        let _ = std::fs::remove_dir(&claims_dir);
    })
    .await;
    if let Err(error) = join_result {
        tracing::warn!("Legacy cleanup claim recovery task panicked: {error}");
    }
}

fn recover_interrupted_legacy_claims(protected_root: &Path, canon_root: &Path, claims_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(claims_dir) else {
        return;
    };
    let mut meta_entries = Vec::new();
    let mut copying_stems = BTreeSet::<String>::new();
    for entry in entries.flatten() {
        let path = entry.path();
        match path.extension().and_then(|e| e.to_str()) {
            Some("json") => meta_entries.push(path),
            Some("copying") => {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    copying_stems.insert(stem.to_owned());
                }
            }
            _ => {}
        }
    }

    for meta_path in meta_entries {
        let Some(stem) = meta_path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let claim_path = claims_dir.join(format!("{stem}.claim"));
        let copying_path = claims_dir.join(format!("{stem}.copying"));
        let had_copying_marker = copying_stems.remove(stem);
        let Ok(raw_meta) = std::fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<LegacyCleanupClaimMeta>(&raw_meta) else {
            continue;
        };
        let rel = Path::new(&meta.relative_path);
        if rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
            || rel.as_os_str().is_empty()
        {
            continue;
        }
        let target = protected_root.join(rel);
        // Verify parent chain has no symlinks and resolves inside `canon_root`.
        let mut parent_ok = true;
        if let Some(parent) = target.parent() {
            if let Ok(rel_parent) = parent.strip_prefix(protected_root) {
                let mut cur = protected_root.to_path_buf();
                for part in rel_parent.components() {
                    if let std::path::Component::Normal(p) = part {
                        cur.push(p);
                        if let Ok(m) = std::fs::symlink_metadata(&cur)
                            && (m.file_type().is_symlink() || !m.file_type().is_dir())
                        {
                            parent_ok = false;
                            break;
                        }
                    } else {
                        parent_ok = false;
                        break;
                    }
                }
            } else {
                parent_ok = false;
            }
            if parent_ok
                && parent.exists()
                && !std::fs::canonicalize(parent).is_ok_and(|cp| cp.starts_with(canon_root))
            {
                parent_ok = false;
            }
        }
        if !parent_ok {
            continue;
        }
        if claim_path.exists() {
            if matches!(
                restore_legacy_claim_no_overwrite(&claim_path, &target, &copying_path),
                Ok(true)
            ) {
                let _ = std::fs::remove_file(&meta_path);
            } else if files_have_identical_bytes(&claim_path, &target) {
                // Handles a crash between publishing `claim` to `target` and `remove_file(claim)`.
                let _ = std::fs::remove_file(&copying_path);
                let _ = std::fs::remove_file(&claim_path);
                let _ = std::fs::remove_file(&meta_path);
            } else if had_copying_marker
                && copying_path.exists()
                && is_verified_contained_regular_file(protected_root, canon_root, &target)
                && is_strict_file_prefix(&target, &claim_path)
            {
                // Handles a crash mid-copy on filesystems without hard links (e.g. Android FUSE):
                // `target` is provably our own truncated fallback copy, never an external file.
                if std::fs::remove_file(&target).is_ok() {
                    let _ = std::fs::remove_file(&copying_path);
                    if matches!(
                        restore_legacy_claim_no_overwrite(&claim_path, &target, &copying_path),
                        Ok(true)
                    ) {
                        let _ = std::fs::remove_file(&meta_path);
                    }
                }
            }
        } else {
            let _ = std::fs::remove_file(&copying_path);
            let _ = std::fs::remove_file(&meta_path);
        }
    }

    for stem in copying_stems {
        if !claims_dir.join(format!("{stem}.claim")).exists() {
            let _ = std::fs::remove_file(claims_dir.join(format!("{stem}.copying")));
        }
    }
}

/// Removes ONLY verified-migrated regular legacy JSON files strictly physically contained
/// below `protected_root` after a SQLite migration transaction has committed.
///
/// Security & TOCTOU guarantees (P1-04):
/// - Rejects any path where any ancestor directory or the file itself is a symlink, or whose
///   canonical parent escapes `protected_root`.
/// - Atomically claims each candidate via same-volume `rename` into a private claim directory
///   under `protected_root`, verifies `(byte_len, sha256)` on the claimed object itself, and
///   unlinks ONLY the claimed object. If the file was concurrently modified or replaced, the
///   claimed object is restored without overwriting any newer file at the original path.
pub(crate) async fn cleanup_verified_legacy_json_files(
    protected_root: PathBuf,
    files: Vec<(PathBuf, u64, String)>,
) {
    cleanup_verified_legacy_json_files_blocking_hook(protected_root, files, None).await;
}

type AfterPrecheckHook = Box<dyn FnMut(&Path) + Send + 'static>;

async fn cleanup_verified_legacy_json_files_blocking_hook(
    protected_root: PathBuf,
    files: Vec<(PathBuf, u64, String)>,
    after_precheck_hook: Option<AfterPrecheckHook>,
) {
    let join_result = tokio::task::spawn_blocking(move || {
        let mut after_precheck_hook = after_precheck_hook;
        let claims_dir = protected_root.join(LEGACY_CLEANUP_CLAIMS_DIR);
        let Ok(canon_root) = std::fs::canonicalize(&protected_root) else {
            if !files.is_empty() {
                tracing::warn!(
                    root = %protected_root.display(),
                    "Skipping post-migration cleanup; failed to canonicalize protected root"
                );
            }
            return;
        };

        // Always inspect and recover leftover claims BEFORE returning early on empty `files`,
        // and refuse to use `claims_dir` if it is a symlink or non-directory (R2-P2-01).
        let Ok(claims_dir_existed) = inspect_safe_claims_dir(&canon_root, &claims_dir) else {
            return;
        };
        if claims_dir_existed {
            recover_interrupted_legacy_claims(&protected_root, &canon_root, &claims_dir);
        }
        if files.is_empty() {
            if claims_dir_existed {
                let _ = std::fs::remove_dir(&claims_dir);
            }
            return;
        }

        let mut ensured_claims_dir = claims_dir_existed;
        let mut candidate_dirs = BTreeSet::<PathBuf>::new();

        for (path, expected_len, expected_sha256) in files {
            if !is_verified_contained_regular_file(&protected_root, &canon_root, &path) {
                tracing::warn!(
                    path = %path.display(),
                    root = %protected_root.display(),
                    "Skipping post-migration cleanup; path is outside protected root or traverses a symlink"
                );
                continue;
            }

            // Non-destructive pre-check so concurrently modified files are never moved at all.
            match std::fs::read(&path) {
                Ok(pre_bytes) => {
                    if pre_bytes.len() as u64 != expected_len
                        || sha256_hex(&pre_bytes) != expected_sha256
                    {
                        tracing::warn!(
                            path = %path.display(),
                            "Skipping post-migration cleanup; legacy file changed after migration read"
                        );
                        continue;
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        "Skipping post-migration cleanup; failed to read file: {error}"
                    );
                    continue;
                }
            }

            if let Some(hook) = after_precheck_hook.as_mut() {
                hook(&path);
            }

            // Re-verify containment immediately before atomic claim.
            if !is_verified_contained_regular_file(&protected_root, &canon_root, &path) {
                tracing::warn!(
                    path = %path.display(),
                    "Skipping post-migration cleanup; path became symlink or escaped root before claim"
                );
                continue;
            }

            if !ensured_claims_dir {
                match std::fs::create_dir(&claims_dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        tracing::warn!(
                            dir = %claims_dir.display(),
                            "Skipping post-migration cleanup; failed to create claims dir: {error}"
                        );
                        break;
                    }
                }
                if !matches!(inspect_safe_claims_dir(&canon_root, &claims_dir), Ok(true)) {
                    break;
                }
                ensured_claims_dir = true;
            }

            let Ok(rel) = path.strip_prefix(&protected_root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let claim_id = uuid::Uuid::new_v4().simple().to_string();
            let claim_path = claims_dir.join(format!("{claim_id}.claim"));
            let meta_path = claims_dir.join(format!("{claim_id}.json"));
            let copying_path = claims_dir.join(format!("{claim_id}.copying"));
            let Ok(meta_json) = serde_json::to_vec(&LegacyCleanupClaimMeta {
                relative_path: rel_str,
            }) else {
                continue;
            };
            if let Err(error) = std::fs::write(&meta_path, &meta_json) {
                tracing::warn!(
                    path = %meta_path.display(),
                    "Skipping post-migration cleanup; failed to persist claim metadata: {error}"
                );
                continue;
            }

            match std::fs::rename(&path, &claim_path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    let _ = std::fs::remove_file(&meta_path);
                    continue;
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&meta_path);
                    tracing::warn!(
                        path = %path.display(),
                        "Skipping post-migration cleanup; failed to atomically claim file: {error}"
                    );
                    continue;
                }
            }

            // Verify `(byte_len, sha256)` strictly on the atomically claimed file object.
            let claimed_bytes = match std::fs::read(&claim_path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    if matches!(
                        restore_legacy_claim_no_overwrite(&claim_path, &path, &copying_path),
                        Ok(true)
                    ) {
                        let _ = std::fs::remove_file(&meta_path);
                    }
                    tracing::warn!(
                        path = %path.display(),
                        "Skipping post-migration cleanup; failed to read claimed file: {error}"
                    );
                    continue;
                }
            };

            if claimed_bytes.len() as u64 == expected_len
                && sha256_hex(&claimed_bytes) == expected_sha256
            {
                match std::fs::remove_file(&claim_path) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&meta_path);
                        if let Some(parent) = path.parent()
                            && parent != protected_root
                            && parent.starts_with(&protected_root)
                        {
                            candidate_dirs.insert(parent.to_path_buf());
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        let _ = std::fs::remove_file(&meta_path);
                    }
                    Err(error) => {
                        tracing::warn!(
                            path = %claim_path.display(),
                            "Failed to remove verified claimed legacy file: {error}"
                        );
                    }
                }
            } else {
                tracing::warn!(
                    path = %path.display(),
                    "Refused to delete legacy file replaced between hash check and claim; restoring without overwrite"
                );
                if matches!(
                    restore_legacy_claim_no_overwrite(&claim_path, &path, &copying_path),
                    Ok(true)
                ) {
                    let _ = std::fs::remove_file(&meta_path);
                }
            }
        }

        for dir in candidate_dirs {
            if let Ok(meta) = std::fs::symlink_metadata(&dir)
                && !meta.file_type().is_symlink()
                && meta.file_type().is_dir()
                && let Ok(canon_dir) = std::fs::canonicalize(&dir)
                && canon_dir != canon_root
                && canon_dir.starts_with(&canon_root)
            {
                let _ = std::fs::remove_dir(&dir);
            }
        }
        if ensured_claims_dir {
            let _ = std::fs::remove_dir(&claims_dir);
        }
    })
    .await;

    if let Err(error) = join_result {
        tracing::warn!("Post-migration legacy file cleanup task panicked: {error}");
    }
}

#[cfg(test)]
mod legacy_cleanup_safety_tests {
    use super::*;

    #[tokio::test]
    async fn refuses_to_delete_files_when_parent_directory_is_symlink_outside_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("default-user");
        let outside = temp.path().join("external-moving-ui");
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::create_dir_all(&outside).expect("create outside dir");

        let external_file = outside.join("custom.json");
        let payload = br#"{"panel":{"top":10}}"#;
        std::fs::write(&external_file, payload).expect("write external file");

        let symlink_dir = root.join("movingUI");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &symlink_dir).expect("create dir symlink");
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&outside, &symlink_dir).expect("create dir symlink");

        let aliased_path = symlink_dir.join("custom.json");
        cleanup_verified_legacy_json_files(
            root.clone(),
            vec![(aliased_path, payload.len() as u64, sha256_hex(payload))],
        )
        .await;

        assert!(
            external_file.is_file(),
            "file reached through parent directory symlink MUST NOT be deleted"
        );
        assert_eq!(
            std::fs::read(&external_file).expect("read external file"),
            payload
        );
    }

    #[tokio::test]
    async fn does_not_delete_replacement_file_swapped_after_hash_precheck() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("default-user");
        let moving_dir = root.join("movingUI");
        std::fs::create_dir_all(&moving_dir).expect("create movingUI");

        let target = moving_dir.join("layout.json");
        let old_payload = br#"{"layout":"old"}"#;
        let new_payload = br#"{"layout":"fresh-user-edit"}"#;
        std::fs::write(&target, old_payload).expect("write old payload");

        let hook_target = target.clone();
        let hook_new = new_payload.to_vec();
        cleanup_verified_legacy_json_files_blocking_hook(
            root.clone(),
            vec![(
                target.clone(),
                old_payload.len() as u64,
                sha256_hex(old_payload),
            )],
            Some(Box::new(move |path| {
                assert_eq!(path, hook_target.as_path());
                // Simulate concurrent external process replacing the file after hash pre-check
                // and right before deletion/claim!
                std::fs::write(path, &hook_new).expect("replace file concurrently");
            })),
        )
        .await;

        assert!(
            target.is_file(),
            "file replaced after hash verification MUST survive cleanup"
        );
        assert_eq!(
            std::fs::read(&target).expect("read surviving file"),
            new_payload,
            "surviving file must preserve the newer replacement contents intact"
        );
    }

    #[tokio::test]
    async fn recovers_interrupted_claims_even_with_zero_new_candidates() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("default-user");
        let moving_dir = root.join("movingUI");
        let claims_dir = root.join(LEGACY_CLEANUP_CLAIMS_DIR);
        std::fs::create_dir_all(&moving_dir).expect("create movingUI");
        std::fs::create_dir_all(&claims_dir).expect("create claims dir");

        let original_payload = br#"{"recovered":true}"#;
        std::fs::write(claims_dir.join("abc123.claim"), original_payload).unwrap();
        std::fs::write(
            claims_dir.join("abc123.json"),
            serde_json::to_vec(&LegacyCleanupClaimMeta {
                relative_path: "movingUI/Recovered.json".to_string(),
            })
            .unwrap(),
        )
        .unwrap();

        cleanup_verified_legacy_json_files(root.clone(), Vec::new()).await;

        let restored = moving_dir.join("Recovered.json");
        assert!(
            restored.is_file(),
            "interrupted claim MUST be restored even when candidate list is empty"
        );
        assert_eq!(std::fs::read(&restored).unwrap(), original_payload);
        assert!(
            !claims_dir.exists(),
            "empty claims dir should be pruned after recovery"
        );
    }

    #[tokio::test]
    async fn refuses_to_use_symlinked_claims_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("default-user");
        let moving_dir = root.join("movingUI");
        let external_claims = temp.path().join("external-claims");
        std::fs::create_dir_all(&moving_dir).expect("create movingUI");
        std::fs::create_dir_all(&external_claims).expect("create external claims");

        let symlink_claims = root.join(LEGACY_CLEANUP_CLAIMS_DIR);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external_claims, &symlink_claims).expect("symlink claims");
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&external_claims, &symlink_claims)
            .expect("symlink claims");

        let target = moving_dir.join("Layout.json");
        let payload = br#"{"layout":"keep"}"#;
        std::fs::write(&target, payload).unwrap();

        cleanup_verified_legacy_json_files(
            root.clone(),
            vec![(target.clone(), payload.len() as u64, sha256_hex(payload))],
        )
        .await;

        assert!(
            target.is_file(),
            "cleanup MUST refuse to proceed when claims dir is a symlink"
        );
        assert!(
            std::fs::read_dir(&external_claims)
                .unwrap()
                .next()
                .is_none(),
            "no claim metadata or files may be written into symlinked external directory"
        );
    }

    #[tokio::test]
    async fn recovers_duplicate_restored_and_interrupted_copying_claims_while_preserving_external()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("default-user");
        let moving_dir = root.join("movingUI");
        let claims_dir = root.join(LEGACY_CLEANUP_CLAIMS_DIR);
        std::fs::create_dir_all(&moving_dir).expect("create movingUI");
        std::fs::create_dir_all(&claims_dir).expect("create claims dir");

        // 1. Crash between publish and `remove_file(claim)` -> identical bytes at target.
        let identical_payload = br#"{"layout":"already-restored"}"#;
        let identical_target = moving_dir.join("Identical.json");
        std::fs::write(&identical_target, identical_payload).unwrap();
        std::fs::write(claims_dir.join("same.claim"), identical_payload).unwrap();
        std::fs::write(
            claims_dir.join("same.json"),
            serde_json::to_vec(&LegacyCleanupClaimMeta {
                relative_path: "movingUI/Identical.json".to_string(),
            })
            .unwrap(),
        )
        .unwrap();

        // 2. Interrupted fallback copy -> `.copying` marker + truncated prefix at target.
        let trunc_payload = br#"{"layout":"full-restored-payload-from-fuse"}"#;
        let trunc_target = moving_dir.join("Truncated.json");
        std::fs::write(&trunc_target, &trunc_payload[..10]).unwrap();
        std::fs::write(claims_dir.join("trunc.claim"), trunc_payload).unwrap();
        std::fs::write(
            claims_dir.join("trunc.json"),
            serde_json::to_vec(&LegacyCleanupClaimMeta {
                relative_path: "movingUI/Truncated.json".to_string(),
            })
            .unwrap(),
        )
        .unwrap();
        write_synced_legacy_copying_marker(&claims_dir.join("trunc.copying")).unwrap();

        // 3. External non-prefix replacement with `.copying` marker -> MUST be preserved untouched!
        let ext_claim_payload = br#"{"layout":"old-claimed-file-payload"}"#;
        let ext_new_payload = br#"{"new":1}"#;
        let ext_target = moving_dir.join("External.json");
        std::fs::write(&ext_target, ext_new_payload).unwrap();
        std::fs::write(claims_dir.join("ext.claim"), ext_claim_payload).unwrap();
        std::fs::write(
            claims_dir.join("ext.json"),
            serde_json::to_vec(&LegacyCleanupClaimMeta {
                relative_path: "movingUI/External.json".to_string(),
            })
            .unwrap(),
        )
        .unwrap();
        write_synced_legacy_copying_marker(&claims_dir.join("ext.copying")).unwrap();

        // 4. Orphan metadata + copying without claim -> cleaned up.
        std::fs::write(
            claims_dir.join("orphan.json"),
            serde_json::to_vec(&LegacyCleanupClaimMeta {
                relative_path: "movingUI/Gone.json".to_string(),
            })
            .unwrap(),
        )
        .unwrap();
        write_synced_legacy_copying_marker(&claims_dir.join("orphan.copying")).unwrap();

        recover_interrupted_legacy_json_claims(root.clone()).await;

        assert_eq!(std::fs::read(&identical_target).unwrap(), identical_payload);
        assert!(!claims_dir.join("same.claim").exists());
        assert!(!claims_dir.join("same.json").exists());

        assert_eq!(std::fs::read(&trunc_target).unwrap(), trunc_payload);
        assert!(!claims_dir.join("trunc.claim").exists());
        assert!(!claims_dir.join("trunc.json").exists());
        assert!(!claims_dir.join("trunc.copying").exists());

        assert!(!claims_dir.join("orphan.json").exists());
        assert!(!claims_dir.join("orphan.copying").exists());

        assert_eq!(std::fs::read(&ext_target).unwrap(), ext_new_payload);
        assert_eq!(
            std::fs::read(claims_dir.join("ext.claim")).unwrap(),
            ext_claim_payload
        );
        assert!(claims_dir.join("ext.json").exists());
    }
}
