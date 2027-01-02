use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tt_adapter_storage_core::file_system::{
    NoOverwritePublishOutcome, persist_bytes_file_blocking,
    publish_file_no_overwrite_with_fallback_hook_blocking, replace_file_blocking, unique_temp_path,
};
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Transaction, params};
use tt_adapter_storage_core::sqlite::{
    SqliteLibrary, exec, next_monotonic_revision_in_tx, query_optional,
    raise_revision_watermark_in_tx,
};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_domain::errors::DomainError;

const CHARACTER_AVATAR_OUTBOX_SEQ_KEY: &str = "character_avatar_outbox_seq";
const CHARACTER_ROW_REVISION_KEY: &str = "character_row_revision_seq";
const MIGRATION_CLAIMS_DIR: &str = ".tauritavern-migration-claims";

static MIGRATION_CLAIM_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
struct MigrationAvatarClaimMeta {
    source_file_name: String,
    canonical_avatar: String,
    expected_source_sha256: String,
    expected_published_sha256: String,
    op_seq: i64,
}

struct MigrationClaimCleanup {
    claim_path: PathBuf,
    meta_path: PathBuf,
    copying_path: PathBuf,
    claims_dir: PathBuf,
}

impl MigrationClaimCleanup {
    fn cleanup(self) {
        remove_claim_artifacts(&self.claim_path, &self.meta_path, &self.copying_path);
        let _ = std::fs::remove_dir(&self.claims_dir);
    }
}

fn remove_claim_artifacts(claim_path: &Path, meta_path: &Path, copying_path: &Path) {
    let _ = std::fs::remove_file(copying_path);
    let _ = std::fs::remove_file(claim_path);
    let _ = std::fs::remove_file(meta_path);
}

fn write_synced_copying_marker(path: &Path, mode: &str) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    if let Err(error) = file
        .write_all(mode.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

/// Allocates a strictly monotonic internal `characters.revision` inside the caller's `IMMEDIATE`
/// SQLite transaction so CAS checks detect ANY character update — including Sync updates with
/// identical JSON, identical `modified_ms`, and different avatar pixels — even after the outbox
/// has been completely drained (R4-P1-02, R4-P1-03).
pub(crate) fn next_character_revision_in_tx(
    tx: &Transaction<'_>,
    existing_revision: i64,
) -> Result<i64, DomainError> {
    next_monotonic_revision_in_tx(tx, CHARACTER_ROW_REVISION_KEY, existing_revision.max(1))
}

/// Raises the monotonic character revision watermark on delete paths so deleting and recreating
/// a character under the same name can never reuse an earlier revision (R4-P1-03).
pub(crate) fn raise_character_revision_watermark_in_tx(
    tx: &Transaction<'_>,
    existing_revision: i64,
) -> Result<i64, DomainError> {
    raise_revision_watermark_in_tx(tx, CHARACTER_ROW_REVISION_KEY, existing_revision.max(1))
}

/// Strips an ASCII case-insensitive `.png` suffix from `file_name` without ever panicking
/// on multi-byte UTF-8 characters (R2-P1-03).
///
/// Matches the trailing 4 raw bytes against ASCII `b".png"` first: because every ASCII byte
/// has leading bit 0, a matching suffix guarantees `bytes.len() - 4` is a valid UTF-8
/// character boundary, and `str::get` provides an additional panic-free check.
pub(crate) fn strip_png_extension_ci(file_name: &str) -> Option<&str> {
    let bytes = file_name.as_bytes();
    if bytes.len() <= 4 || !bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".png") {
        return None;
    }
    file_name.get(..bytes.len() - 4)
}

/// Returns the character stem after stripping any ASCII case-insensitive `.png` suffix.
pub(crate) fn avatar_stem(avatar: &str) -> &str {
    strip_png_extension_ci(avatar).unwrap_or(avatar)
}

/// Returns the canonical lowercase-extension avatar key (`<stem>.png`).
pub(crate) fn canonical_character_avatar(stem: &str) -> String {
    format!("{stem}.png")
}

/// Returns `true` ONLY when `file_name` has the EXACT same stem (case-sensitive!) as
/// `canonical_avatar`, differing solely in `.png` extension casing (e.g. `Alice.PNG` vs
/// `Alice.png`). Distinct stems differing in case (such as `alice.png` vs `Alice.png` on a
/// case-sensitive filesystem) MUST return `false` so one character can never touch another
/// character's avatar (R2-P1-02).
pub(crate) fn is_same_stem_extension_case_variant(file_name: &str, canonical_avatar: &str) -> bool {
    if file_name == canonical_avatar {
        return false;
    }
    let Some(canonical_stem) = canonical_avatar.strip_suffix(".png") else {
        return false;
    };
    let Some(candidate_stem) = strip_png_extension_ci(file_name) else {
        return false;
    };
    candidate_stem == canonical_stem
}

/// Normalizes a `characters_dir` path into a stable process-wide lock key by canonicalizing
/// its deepest existing ancestor and re-appending remaining path components so callers
/// targeting the same directory always share the exact same publish mutex even before the
/// directory is created.
fn normalize_lock_dir_key(dir: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(dir) {
        return canon;
    }
    let mut existing = dir.to_path_buf();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(ToOwned::to_owned) else {
            break;
        };
        suffix.push(name);
        if !existing.pop() {
            break;
        }
    }
    let mut base = std::fs::canonicalize(&existing).unwrap_or(existing);
    for comp in suffix.into_iter().rev() {
        base.push(comp);
    }
    base
}

/// Process-wide shared mutex per `characters_dir` coordinating ALL outbox publishers and
/// consistent avatar readers (`SqliteCharacterRepository`, `SqliteSyncProjection`, archive
/// export, and migrations) so concurrent reconcilers can NEVER publish an older `op_seq`
/// over a newer one, and readers never observe an in-flight publish race (R2-P1-01, R2-P1-04).
fn outbox_publish_mutex_for_dir(characters_dir: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = normalize_lock_dir_key(characters_dir);
    let table = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|p| p.into_inner());
    Arc::clone(guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
}

/// Enumerates top-level PNG files under `dir` using ASCII case-insensitive `.png` matching,
/// rejecting exact-stem extension-case collisions (e.g. both `Alice.png` and `Alice.PNG` in
/// the same directory) instead of silently overwriting one with the other (P2-02, R2-P1-03).
pub(crate) fn list_character_png_files_ci_blocking(
    dir: &Path,
) -> Result<Vec<(String, PathBuf)>, DomainError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read characters directory {}: {error}",
                dir.display()
            )));
        }
    };

    let mut by_canonical = BTreeMap::<String, (String, PathBuf)>::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to enumerate characters directory {}: {error}",
                dir.display()
            ))
        })?;
        let path = entry.path();
        // Check entry file type BEFORE inspecting filenames so sprite subdirectories (including
        // Unicode directory names like `角色`) are skipped immediately.
        let file_type = entry.file_type().map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to inspect character entry {}: {error}",
                path.display()
            ))
        })?;
        let is_file = if file_type.is_file() {
            true
        } else if file_type.is_symlink() {
            std::fs::metadata(&path)
                .map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to inspect symlink character entry {}: {error}",
                        path.display()
                    ))
                })?
                .is_file()
        } else {
            false
        };
        if !is_file {
            continue;
        }

        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = strip_png_extension_ci(file_name) else {
            continue;
        };
        if stem.is_empty() || !validate_path_segment(stem) {
            continue;
        }

        let canonical = canonical_character_avatar(stem);
        if let Some((_, existing_path)) = by_canonical.get(&canonical) {
            return Err(DomainError::Conflict(format!(
                "Conflicting character PNG filenames map to canonical avatar `{canonical}`: '{}' and '{}'",
                existing_path.display(),
                path.display()
            )));
        }
        by_canonical.insert(canonical, (stem.to_owned(), path));
    }

    Ok(by_canonical.into_values().collect())
}

/// Records a durable pending pure-avatar write in SQLite inside the SAME transaction as the
/// `characters` row mutation, returning its strictly monotonic unique `op_seq` (R2-P1-01).
pub(crate) fn enqueue_pending_avatar_write_in_tx(
    tx: &Transaction<'_>,
    avatar: &str,
    pure_avatar_bytes: &[u8],
    created_at_ms: i64,
) -> Result<i64, DomainError> {
    enqueue_pending_avatar_write_verified_in_tx(tx, avatar, pure_avatar_bytes, None, created_at_ms)
}

/// Records a durable pending pure-avatar write with an optional `expected_source_sha256`
/// precondition (used by v9 migration strip so an externally modified disk card is NEVER
/// overwritten or stripped if its bytes changed since the single-snapshot migration read,
/// R3-P1-03).
pub(crate) fn enqueue_pending_avatar_write_verified_in_tx(
    tx: &Transaction<'_>,
    avatar: &str,
    pure_avatar_bytes: &[u8],
    expected_source_sha256: Option<&str>,
    created_at_ms: i64,
) -> Result<i64, DomainError> {
    let op_seq = next_monotonic_revision_in_tx(tx, CHARACTER_AVATAR_OUTBOX_SEQ_KEY, 0)?;
    exec(
        tx,
        "INSERT OR REPLACE INTO pending_character_avatar_ops
            (avatar, op_seq, op_kind, avatar_bytes, expected_source_sha256, created_at_ms)
         VALUES (?1, ?2, 'write', ?3, ?4, ?5)",
        params![
            avatar,
            op_seq,
            pure_avatar_bytes,
            expected_source_sha256,
            created_at_ms
        ],
        "Enqueue pending character avatar write",
    )?;
    Ok(op_seq)
}

/// Records a durable pending avatar delete in SQLite inside the SAME transaction as the
/// `characters` row deletion, returning its strictly monotonic unique `op_seq` (R2-P1-01).
pub(crate) fn enqueue_pending_avatar_delete_in_tx(
    tx: &Transaction<'_>,
    avatar: &str,
    created_at_ms: i64,
) -> Result<i64, DomainError> {
    let op_seq = next_monotonic_revision_in_tx(tx, CHARACTER_AVATAR_OUTBOX_SEQ_KEY, 0)?;
    exec(
        tx,
        "INSERT OR REPLACE INTO pending_character_avatar_ops
            (avatar, op_seq, op_kind, avatar_bytes, expected_source_sha256, created_at_ms)
         VALUES (?1, ?2, 'delete', NULL, NULL, ?3)",
        params![avatar, op_seq, created_at_ms],
        "Enqueue pending character avatar delete",
    )?;
    Ok(op_seq)
}

/// Returns `true` if ANY character avatar publish/delete operation is still pending recovery.
pub(crate) fn has_pending_character_avatar_ops(conn: &Connection) -> Result<bool, DomainError> {
    let found: Option<i64> = query_optional(
        conn,
        "SELECT 1 FROM pending_character_avatar_ops LIMIT 1",
        [],
        |r| r.get(0),
        "Check pending_character_avatar_ops existence",
    )?;
    Ok(found.is_some())
}

/// Returns `true` if the specific canonical `avatar` has an unpublished disk avatar operation.
pub(crate) fn has_pending_character_avatar_op_for(
    conn: &Connection,
    avatar: &str,
) -> Result<bool, DomainError> {
    let found: Option<i64> = query_optional(
        conn,
        "SELECT 1 FROM pending_character_avatar_ops WHERE avatar = ?1 LIMIT 1",
        [avatar],
        |r| r.get(0),
        "Check pending character avatar op for avatar",
    )?;
    Ok(found.is_some())
}

/// Fails closed when unpublished avatar operations remain in SQLite so neither Sync nor
/// archive export nor copy/rename can emit a mixed `(new SQLite metadata + stale disk avatar)`
/// or placeholder projection before disk recovery completes (P1-02, P1-03, R2-P1-04).
pub(crate) fn ensure_no_pending_character_avatars_in_conn(
    conn: &Connection,
    specific_avatar: Option<&str>,
) -> Result<(), DomainError> {
    let has_pending = match specific_avatar {
        Some(avatar) => has_pending_character_avatar_op_for(conn, avatar)?,
        None => has_pending_character_avatar_ops(conn)?,
    };
    if has_pending {
        return Err(DomainError::InternalError(match specific_avatar {
            Some(avatar) => format!(
                "Character avatar `{avatar}` has an unpublished disk avatar change pending recovery; refusing to project potentially stale avatar"
            ),
            None => "One or more character avatars have unpublished disk avatar changes pending recovery; refusing to project potentially stale avatars".to_owned(),
        }));
    }
    Ok(())
}

/// Stages pure avatar PNG bytes into a sibling temporary file inside `characters_dir` BEFORE
/// committing the SQLite transaction, so read-only directories or ENOSPC fail early with zero
/// database mutation.
pub(crate) fn stage_avatar_temp_file_blocking(
    characters_dir: &Path,
    avatar: &str,
    pure_bytes: &[u8],
) -> Result<PathBuf, DomainError> {
    std::fs::create_dir_all(characters_dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to create characters directory {}: {error}",
            characters_dir.display()
        ))
    })?;
    let target = characters_dir.join(avatar);
    let temp_path = unique_temp_path(&target);
    let mut file = std::fs::File::create(&temp_path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to create staged character avatar temp file {}: {error}",
            temp_path.display()
        ))
    })?;
    use std::io::Write as _;
    if let Err(error) = file.write_all(pure_bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&temp_path);
        return Err(DomainError::InternalError(format!(
            "Failed to write staged character avatar temp file {}: {error}",
            temp_path.display()
        )));
    }
    Ok(temp_path)
}

pub(crate) async fn stage_avatar_temp_file_async(
    characters_dir: PathBuf,
    avatar: String,
    pure_bytes: Vec<u8>,
) -> Result<PathBuf, DomainError> {
    tokio::task::spawn_blocking(move || {
        stage_avatar_temp_file_blocking(&characters_dir, &avatar, &pure_bytes)
    })
    .await
    .map_err(|error| {
        DomainError::InternalError(format!("Avatar temp staging task failed: {error}"))
    })?
}

struct CharacterDirAvatarIndex {
    canonical_files: HashSet<String>,
    extension_variants: HashMap<String, Vec<PathBuf>>,
}

/// Scans `characters_dir` ONCE and indexes both exact canonical `.png` files and regular files
/// whose filename has a non-lowercase `.png` extension (e.g. `Alice.PNG`, `Alice.Png`) keyed by
/// their exact-stem canonical name (`Alice.png`).
///
/// - Directories and symlinks are NEVER included (R2-P1-02).
/// - Distinct stems differing in case (e.g. `alice.png` vs `Alice.png`) map to distinct keys
///   (`alice.png` vs `Alice.png`) and can NEVER collide or delete each other (R2-P1-02).
/// - Tracking exact canonical filenames from `read_dir` distinguishes a true case-sensitive
///   collision (`Alice.png` + `Alice.PNG`) from a single `Alice.PNG` file on case-insensitive
///   filesystems (macOS APFS / Windows NTFS).
/// - Performing this scan once per reconciliation batch reduces O(N × M) directory scans to
///   O(M) (R2-P2-03).
fn index_extension_case_variants_once(
    characters_dir: &Path,
) -> Result<CharacterDirAvatarIndex, DomainError> {
    #[cfg(test)]
    test_hooks::record_dir_scan(characters_dir);

    let entries = match std::fs::read_dir(characters_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(CharacterDirAvatarIndex {
                canonical_files: HashSet::new(),
                extension_variants: HashMap::new(),
            });
        }
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to scan characters directory {}: {error}",
                characters_dir.display()
            )));
        }
    };
    let mut canonical_files = HashSet::<String>::new();
    let mut extension_variants = HashMap::<String, Vec<PathBuf>>::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read entry in characters directory {}: {error}",
                characters_dir.display()
            ))
        })?;
        let file_type = entry.file_type().map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to inspect entry type in characters directory {}: {error}",
                characters_dir.display()
            ))
        })?;
        // Strictly regular files only: never move directories or symlinks!
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = strip_png_extension_ci(name) else {
            continue;
        };
        let canonical = canonical_character_avatar(stem);
        if name == canonical {
            canonical_files.insert(canonical);
        } else if is_same_stem_extension_case_variant(name, &canonical) {
            extension_variants.entry(canonical).or_default().push(path);
        }
    }
    Ok(CharacterDirAvatarIndex {
        canonical_files,
        extension_variants,
    })
}

/// Safely publishes `pure_bytes` to `characters_dir/<canonical_avatar>`, normalizing ONLY
/// exact-stem extension-case variant regular files (such as `Alice.PNG` -> `Alice.png`)
/// without ever touching distinct-case stems (`alice.png`) or directories (R2-P1-02).
pub(crate) fn publish_avatar_write_blocking(
    characters_dir: &Path,
    canonical_avatar: &str,
    pure_bytes: &[u8],
    staged_tmp: Option<&Path>,
) -> Result<(), DomainError> {
    let mut index = index_extension_case_variants_once(characters_dir)?;
    let variants = index
        .extension_variants
        .remove(canonical_avatar)
        .unwrap_or_default();
    publish_avatar_write_with_variants_blocking(
        characters_dir,
        canonical_avatar,
        pure_bytes,
        staged_tmp,
        variants,
        None,
    )
}

/// Ensures `target_path` (if it already exists) is a plain regular file — NEVER a symlink,
/// directory, or special file — unifying canonical path safety with extension-variant safety
/// (R3-P2-01).
fn ensure_canonical_target_is_regular_or_absent(target_path: &Path) -> Result<bool, DomainError> {
    match std::fs::symlink_metadata(target_path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(DomainError::InvalidData(format!(
            "Refusing to modify non-regular character avatar path (symlink or directory): {}",
            target_path.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to inspect character avatar path {}: {error}",
            target_path.display()
        ))),
    }
}

/// Inspects `characters_dir/.tauritavern-migration-claims` without following symlinks.
///
/// Returns `Ok(true)` if it exists as a safe contained directory, `Ok(false)` if absent,
/// or `Err(InvalidData)` if it is a symlink, non-directory, or escapes `characters_dir`.
fn inspect_safe_migration_claims_dir(
    characters_dir: &Path,
    claims_dir: &Path,
) -> Result<bool, DomainError> {
    match std::fs::symlink_metadata(claims_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(DomainError::InvalidData(format!(
                    "Refusing to use character migration claims directory {}: path is a symlink or non-directory",
                    claims_dir.display()
                )));
            }
            let canon_root = std::fs::canonicalize(characters_dir).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to canonicalize characters directory {}: {error}",
                    characters_dir.display()
                ))
            })?;
            let canon_dir = std::fs::canonicalize(claims_dir).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to canonicalize migration claims directory {}: {error}",
                    claims_dir.display()
                ))
            })?;
            if !canon_dir.starts_with(&canon_root) {
                return Err(DomainError::InvalidData(format!(
                    "Refusing to use character migration claims directory {}: canonical path escapes characters directory",
                    claims_dir.display()
                )));
            }
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to inspect character migration claims directory {}: {error}",
            claims_dir.display()
        ))),
    }
}

fn ensure_safe_migration_claims_dir(characters_dir: &Path) -> Result<PathBuf, DomainError> {
    let claims_dir = characters_dir.join(MIGRATION_CLAIMS_DIR);
    if !inspect_safe_migration_claims_dir(characters_dir, &claims_dir)? {
        std::fs::create_dir_all(&claims_dir).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create character migration claims directory {}: {error}",
                claims_dir.display()
            ))
        })?;
        // Re-verify immediately after creation so a symlink race cannot redirect writes.
        let _ = inspect_safe_migration_claims_dir(characters_dir, &claims_dir)?;
    }
    Ok(claims_dir)
}

fn write_synced_claim_meta_file(
    path: &Path,
    meta: &MigrationAvatarClaimMeta,
) -> Result<(), DomainError> {
    let json = serde_json::to_vec(meta).map_err(|error| {
        DomainError::InternalError(format!("Failed to serialize migration claim meta: {error}"))
    })?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create migration claim meta {}: {error}",
                path.display()
            ))
        })?;
    if let Err(error) = file.write_all(&json).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(DomainError::InternalError(format!(
            "Failed to write migration claim meta {}: {error}",
            path.display()
        )));
    }
    Ok(())
}

/// Lists exact top-level entry filenames directly inside `characters_dir` without case folding,
/// so recovery distinguishes `"Alice.png"` from `"Alice.PNG"` consistently on both case-sensitive
/// (Linux) and case-insensitive (macOS APFS / Windows NTFS) filesystems (R5-P1-01).
fn list_exact_dir_entry_names_blocking(
    characters_dir: &Path,
) -> Result<HashSet<String>, DomainError> {
    let entries = match std::fs::read_dir(characters_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read characters directory {}: {error}",
                characters_dir.display()
            )));
        }
    };
    let mut names = HashSet::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to iterate characters directory {}: {error}",
                characters_dir.display()
            ))
        })?;
        if let Some(name) = entry.file_name().to_str() {
            names.insert(name.to_owned());
        }
    }
    Ok(names)
}

/// Recovers any leftover atomic migration claims created before an unexpected process crash
/// (R4-P1-04, R5-P1-01). Fast-paths with a single `symlink_metadata` check when no claims
/// directory exists.
///
/// Explicitly distinguishes all three post-crash disk states for `(original_source, canonical)`:
/// 1. Neither `original_source` nor `canonical` exists on disk (crashed after claim, before
///    publish): restores `claim` back to `original_source` without overwrite and removes
///    claim metadata so the outbox cleanly replays the strip.
/// 2. `canonical` exists AND is cryptographically proven to be our exact published pure avatar
///    (`sha256(canonical) == meta.expected_published_sha256`, `sha256(claim) ==
///    meta.expected_source_sha256`, matching any unconfirmed outbox row for `(canonical, op_seq)`):
///    clears the exact `(canonical, op_seq)` pending op and deletes `claim` + `meta` WITHOUT
///    recreating `original_source` (preventing dual-file `Alice.png` + `Alice.PNG` collisions on
///    case-sensitive filesystems!).
/// 3. `canonical` (or `original_source`) exists with unprovable/conflicting contents (e.g. an
///    external program created a newer card while crashed): preserves BOTH the disk file AND the
///    claim untouched (never overwriting, recreating collisions, or silently deleting) and returns
///    `DomainError::Conflict`.
fn recover_interrupted_migration_claims_blocking(
    library: &SqliteLibrary,
    characters_dir: &Path,
) -> Result<(), DomainError> {
    let claims_dir = characters_dir.join(MIGRATION_CLAIMS_DIR);
    if !inspect_safe_migration_claims_dir(characters_dir, &claims_dir)? {
        return Ok(());
    }
    let entries = match std::fs::read_dir(&claims_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read migration claims directory {}: {error}",
                claims_dir.display()
            )));
        }
    };

    let mut exact_entries = list_exact_dir_entry_names_blocking(characters_dir)?;
    let mut meta_entries = Vec::new();
    let mut claim_ids = HashSet::<String>::new();
    let mut copying_ids = HashSet::<String>::new();

    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to iterate migration claims directory {}: {error}",
                claims_dir.display()
            ))
        })?;
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(claim_id) = file_name.strip_suffix(".meta.json") {
            meta_entries.push((claim_id.to_owned(), path));
        } else if let Some(claim_id) = file_name.strip_suffix(".claim") {
            claim_ids.insert(claim_id.to_owned());
        } else if let Some(claim_id) = file_name.strip_suffix(".copying") {
            copying_ids.insert(claim_id.to_owned());
        }
    }

    for (claim_id, meta_path) in meta_entries {
        copying_ids.remove(&claim_id);
        let claim_path = claims_dir.join(format!("{claim_id}.claim"));
        let copying_path = claims_dir.join(format!("{claim_id}.copying"));
        let Ok(raw_meta) = std::fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<MigrationAvatarClaimMeta>(&raw_meta) else {
            continue;
        };
        if !validate_path_segment(&meta.source_file_name)
            || strip_png_extension_ci(&meta.source_file_name).is_none()
            || !validate_path_segment(&meta.canonical_avatar)
            || !meta.canonical_avatar.ends_with(".png")
            || (meta.source_file_name != meta.canonical_avatar
                && !is_same_stem_extension_case_variant(
                    &meta.source_file_name,
                    &meta.canonical_avatar,
                ))
        {
            continue;
        }
        let claim_meta = match std::fs::symlink_metadata(&claim_path) {
            Ok(m) => m,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // Process crashed before `rename(source, claim)` or after SQLite outbox deletion
                // and `remove_file(claim_path)`: safe to remove orphan meta and copying marker.
                let _ = std::fs::remove_file(&copying_path);
                let _ = std::fs::remove_file(&meta_path);
                continue;
            }
            Err(_) => continue,
        };
        if !claim_meta.file_type().is_file() {
            continue;
        }

        let copying_mode = match std::fs::symlink_metadata(&copying_path) {
            Ok(m) if m.file_type().is_file() => std::fs::read_to_string(&copying_path)
                .ok()
                .map(|s| s.trim().to_string()),
            _ => None,
        };

        let original_source_path = characters_dir.join(&meta.source_file_name);
        let canonical_target_path = characters_dir.join(&meta.canonical_avatar);
        let canonical_exists_exact = exact_entries.contains(&meta.canonical_avatar);
        let original_exists_exact = exact_entries.contains(&meta.source_file_name);

        if canonical_exists_exact {
            // Canonical path exists: inspect both `canonical_target_path` and `claim_path` to
            // distinguish complete publish, complete restore, interrupted fallback copy, and
            // unprovable/external replacement conflicts.
            let target_meta = std::fs::symlink_metadata(&canonical_target_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to inspect canonical character avatar {} during claim recovery: {error}",
                    canonical_target_path.display()
                ))
            })?;
            if !target_meta.file_type().is_file() {
                return Err(DomainError::InvalidData(format!(
                    "Refusing to recover migration claim over non-regular character avatar path: {}",
                    canonical_target_path.display()
                )));
            }
            let canonical_bytes = std::fs::read(&canonical_target_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to read canonical character avatar {} during claim recovery: {error}",
                    canonical_target_path.display()
                ))
            })?;
            let claim_bytes = std::fs::read(&claim_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to read migration claim {} during recovery: {error}",
                    claim_path.display()
                ))
            })?;

            let canonical_sha = sha256_hex(&canonical_bytes);
            let canonical_matches = canonical_sha == meta.expected_published_sha256;
            let claim_matches = sha256_hex(&claim_bytes) == meta.expected_source_sha256;

            // Cross-check unconfirmed outbox row (if still present for this exact `(avatar, op_seq)`)
            // so claim metadata and SQLite outbox state strictly agree.
            let avatar_key = meta.canonical_avatar.clone();
            let op_seq = meta.op_seq;
            let (outbox_matches, pending_bytes): (bool, Option<Vec<u8>>) =
                library.with_read(|conn| {
                    let row: Option<(Option<Vec<u8>>, Option<String>)> = query_optional(
                        conn,
                        "SELECT avatar_bytes, expected_source_sha256
                         FROM pending_character_avatar_ops
                         WHERE avatar = ?1 AND op_seq = ?2",
                        params![&avatar_key, op_seq],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                        "Verify pending avatar op during migration claim recovery",
                    )?;
                    Ok(match row {
                        None => (true, None),
                        Some((Some(pending_bytes), Some(pending_expected_src))) => {
                            let matches = sha256_hex(&pending_bytes)
                                == meta.expected_published_sha256
                                && pending_expected_src == meta.expected_source_sha256;
                            (matches, Some(pending_bytes))
                        }
                        Some(_) => (false, None),
                    })
                })?;

            // Subcase A1: complete publish before SQLite outbox deletion / claim cleanup.
            if canonical_matches && claim_matches && outbox_matches {
                let avatar_del = meta.canonical_avatar.clone();
                library.with_write(|conn| {
                    exec(
                        conn,
                        "DELETE FROM pending_character_avatar_ops
                         WHERE avatar = ?1 AND op_seq = ?2",
                        params![avatar_del, op_seq],
                        "Confirm already-published migration avatar op during claim recovery",
                    )?;
                    Ok(())
                })?;
                remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
                continue;
            }

            // Subcase A2 (P1-1 / R10-P1): claimed source (either original legacy card OR a newer
            // externally replaced card rolled back after SHA mismatch) was already completely
            // restored before `remove_file(claim_path)`. Leave the pending outbox row intact so
            // the normal pass strips or reconciles SHA mismatch cleanly.
            if meta.source_file_name == meta.canonical_avatar && canonical_bytes == claim_bytes {
                remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
                continue;
            }

            // Subcase A3 (P1-2): interrupted fallback publish copy (e.g. Android FUSE) left a
            // strict prefix of our pending pure avatar at `canonical_target_path`.
            if copying_mode.as_deref() == Some("publish")
                && claim_matches
                && outbox_matches
                && let Some(expected_published) = pending_bytes.as_deref()
                && canonical_bytes.len() < expected_published.len()
                && expected_published.starts_with(&canonical_bytes)
            {
                std::fs::remove_file(&canonical_target_path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to remove partial published character avatar {} during claim recovery: {error}",
                        canonical_target_path.display()
                    ))
                })?;
                let _ = std::fs::remove_file(&copying_path);
                exact_entries.remove(&meta.canonical_avatar);
                finish_recovery_restore_blocking(
                    &claim_path,
                    &meta_path,
                    &copying_path,
                    &original_source_path,
                    meta.source_file_name,
                    &mut exact_entries,
                )?;
                continue;
            }

            // Subcase A4 (P1-2 / R10-P1): interrupted fallback restore copy for same-name source
            // (including external-replacement mismatch rollbacks) left a strict prefix of
            // `claim_bytes` at `canonical_target_path`.
            if copying_mode.as_deref() == Some("restore")
                && meta.source_file_name == meta.canonical_avatar
                && canonical_bytes.len() < claim_bytes.len()
                && claim_bytes.starts_with(&canonical_bytes)
            {
                std::fs::remove_file(&canonical_target_path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to remove partial restored character avatar {} during claim recovery: {error}",
                        canonical_target_path.display()
                    ))
                })?;
                let _ = std::fs::remove_file(&copying_path);
                exact_entries.remove(&meta.canonical_avatar);
                finish_recovery_restore_blocking(
                    &claim_path,
                    &meta_path,
                    &copying_path,
                    &original_source_path,
                    meta.source_file_name,
                    &mut exact_entries,
                )?;
                continue;
            }

            // Cannot prove canonical file belongs to this publish or restore (e.g. external
            // process created a newer card at `Alice.png`, or claim held an unverified file):
            // preserve BOTH the disk file AND the claim untouched and surface an explicit Conflict!
            tracing::warn!(
                claim = %claim_path.display(),
                canonical = %canonical_target_path.display(),
                "Preserving interrupted character migration claim because existing canonical file cannot be proven to match this publish"
            );
            return Err(DomainError::Conflict(format!(
                "Interrupted character migration claim {} conflicts with existing canonical file {} (preserving both untouched)",
                claim_path.display(),
                canonical_target_path.display()
            )));
        }

        if original_exists_exact {
            // `original_source_path` (e.g. `Alice.PNG`, distinct from `canonical_avatar`) exists
            // on disk while canonical is absent: check whether it is a complete restore (P1-1) or
            // provably our own interrupted fallback restore copy (P1-2).
            let orig_meta = std::fs::symlink_metadata(&original_source_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to inspect original character avatar {} during claim recovery: {error}",
                    original_source_path.display()
                ))
            })?;
            if orig_meta.file_type().is_file() {
                let original_bytes = std::fs::read(&original_source_path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to read original character avatar {} during claim recovery: {error}",
                        original_source_path.display()
                    ))
                })?;
                let claim_bytes = std::fs::read(&claim_path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to read migration claim {} during recovery: {error}",
                        claim_path.display()
                    ))
                })?;

                // Subcase B1 (P1-1 / R10-P1): complete restore before `remove_file(claim_path)`
                // (covers both legacy sources and external-replacement mismatch rollbacks).
                if original_bytes == claim_bytes {
                    remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
                    continue;
                }

                // Subcase B2 (P1-2 / R10-P1): interrupted fallback restore copy left a strict
                // prefix of `claim_bytes` at `original_source_path`.
                if copying_mode.as_deref() == Some("restore")
                    && original_bytes.len() < claim_bytes.len()
                    && claim_bytes.starts_with(&original_bytes)
                {
                    std::fs::remove_file(&original_source_path).map_err(|error| {
                        DomainError::InternalError(format!(
                            "Failed to remove partial restored character avatar {} during claim recovery: {error}",
                            original_source_path.display()
                        ))
                    })?;
                    let _ = std::fs::remove_file(&copying_path);
                    exact_entries.remove(&meta.source_file_name);
                    finish_recovery_restore_blocking(
                        &claim_path,
                        &meta_path,
                        &copying_path,
                        &original_source_path,
                        meta.source_file_name,
                        &mut exact_entries,
                    )?;
                    continue;
                }
            }

            // Unprovable or conflicting contents at `original_source_path`: preserve BOTH untouched
            // and report Conflict!
            tracing::warn!(
                claim = %claim_path.display(),
                target = %original_source_path.display(),
                "Preserving interrupted character migration claim because original source path already exists"
            );
            return Err(DomainError::Conflict(format!(
                "Interrupted character migration claim {} conflicts with existing source file {} (preserving both untouched)",
                claim_path.display(),
                original_source_path.display()
            )));
        }

        // Neither `original_source_path` nor `canonical_target_path` exists on disk (crashed after
        // atomic claim and BEFORE publish): safely restore `claim_path` back to
        // `original_source_path` without overwriting any concurrently created entry.
        finish_recovery_restore_blocking(
            &claim_path,
            &meta_path,
            &copying_path,
            &original_source_path,
            meta.source_file_name,
            &mut exact_entries,
        )?;
    }
    // Remove orphaned `.copying` markers whose `.meta.json` and `.claim` are both gone so empty
    // `claims_dir` can be pruned cleanly (R10-P2-4).
    for orphan_id in copying_ids {
        if !claim_ids.contains(&orphan_id) {
            let _ = std::fs::remove_file(claims_dir.join(format!("{orphan_id}.copying")));
        }
    }
    let _ = std::fs::remove_dir(&claims_dir);
    Ok(())
}

fn finish_recovery_restore_blocking(
    claim_path: &Path,
    meta_path: &Path,
    copying_path: &Path,
    original_source_path: &Path,
    source_file_name: String,
    exact_entries: &mut HashSet<String>,
) -> Result<(), DomainError> {
    match restore_claim_to_source_with_marker(claim_path, original_source_path, copying_path) {
        Ok(NoOverwritePublishOutcome::Published) => {
            exact_entries.insert(source_file_name);
            remove_claim_artifacts(claim_path, meta_path, copying_path);
            Ok(())
        }
        Ok(NoOverwritePublishOutcome::AlreadyExists) => {
            tracing::warn!(
                claim = %claim_path.display(),
                target = %original_source_path.display(),
                "Interrupted character migration claim could not restore without overwrite; preserving both untouched"
            );
            Err(DomainError::Conflict(format!(
                "Interrupted character migration claim {} conflicts with concurrently created {} (preserving both untouched)",
                claim_path.display(),
                original_source_path.display()
            )))
        }
        Err(error) => {
            tracing::warn!(
                claim = %claim_path.display(),
                target = %original_source_path.display(),
                "Cannot restore interrupted character migration claim without overwrite; preserving claim intact: {error}"
            );
            Err(DomainError::InternalError(format!(
                "Failed to restore interrupted character migration claim {}: {error}",
                claim_path.display()
            )))
        }
    }
}

fn restore_claim_to_source_with_marker(
    claim_path: &Path,
    source_path: &Path,
    copying_path: &Path,
) -> std::io::Result<NoOverwritePublishOutcome> {
    let mut wrote_marker = false;
    let result =
        publish_file_no_overwrite_with_fallback_hook_blocking(claim_path, source_path, || {
            write_synced_copying_marker(copying_path, "restore")?;
            wrote_marker = true;
            Ok(())
        });
    match &result {
        Ok(NoOverwritePublishOutcome::Published) => {
            let _ = std::fs::remove_file(copying_path);
        }
        Ok(NoOverwritePublishOutcome::AlreadyExists) => {
            if wrote_marker {
                let _ = std::fs::remove_file(copying_path);
            }
        }
        Err(_) => {
            if wrote_marker
                && matches!(
                    std::fs::symlink_metadata(source_path),
                    Err(ref e) if e.kind() == ErrorKind::NotFound
                )
            {
                let _ = std::fs::remove_file(copying_path);
            }
        }
    }
    result
}

fn try_restore_claim_to_source_with_marker(
    claim_path: &Path,
    source_path: &Path,
    copying_path: &Path,
) -> bool {
    matches!(
        restore_claim_to_source_with_marker(claim_path, source_path, copying_path),
        Ok(NoOverwritePublishOutcome::Published)
    )
}

/// Atomically strips a legacy migration source PNG to `pure_bytes` with ZERO external-process
/// TOCTOU overwrite window (R4-P1-04, R5-P1-01):
///
/// 1. Pre-stages `pure_bytes` to a private synced temporary file before touching the source.
/// 2. Persists claim metadata (including `expected_published_sha256` and `op_seq`) and atomically
///    claims `source_path` via `rename` into a verified non-symlink `.tauritavern-migration-claims/`
///    directory so the claimed inode is frozen.
/// 3. Verifies `symlink_metadata(claim_path).is_file()` AND `sha256(claim_path) == expected_sha`.
///    On mismatch, restores `claim_path` back to `source_path` without overwrite and returns
///    `DomainError::Conflict`.
/// 4. Publishes `staged_pure_path` to `target_path` via
///    `publish_file_no_overwrite_with_fallback_hook_blocking`, which tries `hard_link` first and
///    falls back to kernel-enforced `O_CREAT | O_EXCL` copy (recording a synced `"publish"` marker
///    first) when the filesystem disallows hard links, returning `AlreadyExists` if an external
///    process created a newer card at `target_path` after claim — NEVER overwriting an unmigrated
///    newer file!
/// 5. Returns `MigrationClaimCleanup` so the caller deletes `claim_path` and `meta_path` STRICTLY
///    AFTER SQLite deletes the confirmed `pending_character_avatar_ops` row, making every post-
///    publish crash state provably recoverable without recreating old extension variants.
fn publish_migration_strip_blocking(
    characters_dir: &Path,
    canonical_avatar: &str,
    op_seq: i64,
    pure_bytes: &[u8],
    canonical_exists_exact: bool,
    extension_variants: Vec<PathBuf>,
    expected_source_sha256: &str,
) -> Result<MigrationClaimCleanup, DomainError> {
    let target_path = characters_dir.join(canonical_avatar);

    #[cfg(test)]
    test_hooks::maybe_inject_publish_failure(&target_path)?;

    std::fs::create_dir_all(characters_dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to create characters directory {}: {error}",
            characters_dir.display()
        ))
    })?;

    // R3-P2-01: Never replace a symlink or directory at the canonical target path.
    let target_exists = ensure_canonical_target_is_regular_or_absent(&target_path)?;

    let source_path = if canonical_exists_exact && !extension_variants.is_empty() {
        return Err(DomainError::Conflict(format!(
            "Refusing to strip character PNG {}: conflicting extension-case variants exist alongside canonical file",
            target_path.display()
        )));
    } else if extension_variants.len() > 1 {
        return Err(DomainError::Conflict(format!(
            "Refusing to strip character PNG {}: multiple conflicting extension-case variants exist",
            target_path.display()
        )));
    } else if extension_variants.len() == 1 {
        let variant = extension_variants.into_iter().next().unwrap();
        match std::fs::symlink_metadata(&variant) {
            Ok(meta) if meta.file_type().is_file() => variant,
            Ok(_) => {
                return Err(DomainError::InvalidData(format!(
                    "Refusing to strip non-regular extension-variant character avatar path: {}",
                    variant.display()
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(DomainError::Conflict(format!(
                    "Migration source character PNG {} vanished before pure-avatar strip",
                    variant.display()
                )));
            }
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to inspect extension-variant character avatar {}: {error}",
                    variant.display()
                )));
            }
        }
    } else if target_exists {
        target_path.clone()
    } else {
        return Err(DomainError::Conflict(format!(
            "Migration source character PNG {} vanished before pure-avatar strip",
            target_path.display()
        )));
    };

    let source_file_name = source_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            DomainError::InvalidData(format!(
                "Invalid UTF-8 filename for migration source {}",
                source_path.display()
            ))
        })?
        .to_owned();

    // 1. Pre-stage synced pure avatar bytes BEFORE claiming the source file so ENOSPC / EACCES
    //    fails early without ever moving the user's original PNG.
    let staged_pure_path =
        stage_avatar_temp_file_blocking(characters_dir, canonical_avatar, pure_bytes)?;

    // 2. Ensure safe claims directory & persist durable claim metadata before atomic claim.
    let claims_dir = match ensure_safe_migration_claims_dir(characters_dir) {
        Ok(dir) => dir,
        Err(error) => {
            let _ = std::fs::remove_file(&staged_pure_path);
            return Err(error);
        }
    };
    let claim_id = format!(
        "{}-{}",
        std::process::id(),
        MIGRATION_CLAIM_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
    );
    let meta_path = claims_dir.join(format!("{claim_id}.meta.json"));
    let claim_path = claims_dir.join(format!("{claim_id}.claim"));
    let copying_path = claims_dir.join(format!("{claim_id}.copying"));
    let claim_meta = MigrationAvatarClaimMeta {
        source_file_name,
        canonical_avatar: canonical_avatar.to_owned(),
        expected_source_sha256: expected_source_sha256.to_owned(),
        expected_published_sha256: sha256_hex(pure_bytes),
        op_seq,
    };
    if let Err(error) = write_synced_claim_meta_file(&meta_path, &claim_meta) {
        let _ = std::fs::remove_file(&staged_pure_path);
        return Err(error);
    }

    // 3. Atomically claim `source_path` out of the public directory into `claim_path`.
    match std::fs::rename(&source_path, &claim_path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&meta_path);
            let _ = std::fs::remove_file(&staged_pure_path);
            let _ = std::fs::remove_dir(&claims_dir);
            return Err(DomainError::Conflict(format!(
                "Migration source character PNG {} vanished before atomic claim",
                source_path.display()
            )));
        }
        Err(error) => {
            let _ = std::fs::remove_file(&meta_path);
            let _ = std::fs::remove_file(&staged_pure_path);
            return Err(DomainError::InternalError(format!(
                "Failed to atomically claim migration source {}: {error}",
                source_path.display()
            )));
        }
    }

    // 4. Verify the claimed inode itself is a regular file AND matches `expected_source_sha256`.
    let claimed_meta = match std::fs::symlink_metadata(&claim_path) {
        Ok(meta) => meta,
        Err(error) => {
            let _ = std::fs::remove_file(&staged_pure_path);
            return Err(DomainError::InternalError(format!(
                "Failed to inspect claimed migration source {}: {error}",
                claim_path.display()
            )));
        }
    };
    if !claimed_meta.file_type().is_file() {
        let _ = std::fs::remove_file(&staged_pure_path);
        if try_restore_claim_to_source_with_marker(&claim_path, &source_path, &copying_path) {
            remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
            let _ = std::fs::remove_dir(&claims_dir);
        }
        return Err(DomainError::InvalidData(format!(
            "Refusing to strip non-regular claimed character avatar path: {}",
            source_path.display()
        )));
    }

    let claimed_bytes = match std::fs::read(&claim_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = std::fs::remove_file(&staged_pure_path);
            if try_restore_claim_to_source_with_marker(&claim_path, &source_path, &copying_path) {
                remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
                let _ = std::fs::remove_dir(&claims_dir);
            }
            return Err(DomainError::InternalError(format!(
                "Failed to verify claimed migration source {}: {error}",
                source_path.display()
            )));
        }
    };
    if sha256_hex(&claimed_bytes) != expected_source_sha256 {
        // External process replaced `source_path` BEFORE our atomic claim: restore it back without
        // overwriting any newer entry so the newer file is preserved intact.
        let _ = std::fs::remove_file(&staged_pure_path);
        match restore_claim_to_source_with_marker(&claim_path, &source_path, &copying_path) {
            Ok(NoOverwritePublishOutcome::Published) => {
                remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
                let _ = std::fs::remove_dir(&claims_dir);
            }
            Ok(NoOverwritePublishOutcome::AlreadyExists) => {
                tracing::warn!(
                    claim = %claim_path.display(),
                    target = %source_path.display(),
                    "External replacement detected on claimed migration PNG; retaining claim intact because target already exists"
                );
            }
            Err(error) => {
                tracing::warn!(
                    claim = %claim_path.display(),
                    target = %source_path.display(),
                    "External replacement detected on claimed migration PNG; retaining claim intact because target cannot be restored without overwrite: {error}"
                );
            }
        }
        return Err(DomainError::Conflict(format!(
            "Refusing to strip character PNG {}: file contents changed on disk since migration read (preserving newer file untouched)",
            source_path.display()
        )));
    }

    #[cfg(test)]
    test_hooks::maybe_invoke_after_migration_verify_hook(&target_path);

    // If `source_path` was a non-canonical extension variant (e.g. `Alice.PNG` on case-sensitive FS)
    // and an external program created a brand-new `Alice.PNG` after our claim, abort with Conflict
    // without touching the new file!
    if source_path != target_path {
        match std::fs::symlink_metadata(&source_path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Ok(_) => {
                let _ = std::fs::remove_file(&staged_pure_path);
                remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
                let _ = std::fs::remove_dir(&claims_dir);
                return Err(DomainError::Conflict(format!(
                    "Refusing to strip character PNG {}: a newer file appeared at {} after claim (preserving newer file untouched)",
                    target_path.display(),
                    source_path.display()
                )));
            }
            Err(error) => {
                let _ = std::fs::remove_file(&staged_pure_path);
                if try_restore_claim_to_source_with_marker(&claim_path, &source_path, &copying_path)
                {
                    remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
                    let _ = std::fs::remove_dir(&claims_dir);
                }
                return Err(DomainError::InternalError(format!(
                    "Failed to re-check migration source path {}: {error}",
                    source_path.display()
                )));
            }
        }
    }

    // 5. No-overwrite publish via `publish_file_no_overwrite_with_fallback_hook_blocking`.
    //    Uses `hard_link` first and falls back to kernel-enforced `O_CREAT | O_EXCL` copy when
    //    the filesystem disallows hard links (e.g. Android external storage FUSE/sdcardfs), first
    //    persisting a synced `"publish"` marker so any crash mid-copy is provably recoverable.
    //    If ANY external process created a brand-new file at `target_path` between step 3 and
    //    step 5, it returns `AlreadyExists`, preserving the unmigrated newer file 100% untouched!
    match publish_file_no_overwrite_with_fallback_hook_blocking(
        &staged_pure_path,
        &target_path,
        || write_synced_copying_marker(&copying_path, "publish"),
    ) {
        Ok(NoOverwritePublishOutcome::Published) => {
            let _ = std::fs::remove_file(&copying_path);
            let _ = std::fs::remove_file(&staged_pure_path);
            // Defer deleting `claim_path` & `meta_path` until AFTER SQLite confirms deletion of
            // `pending_character_avatar_ops` so any crash in between remains provably recoverable
            // without recreating old extension variants (R5-P1-01).
            Ok(MigrationClaimCleanup {
                claim_path,
                meta_path,
                copying_path,
                claims_dir,
            })
        }
        Ok(NoOverwritePublishOutcome::AlreadyExists) => {
            let _ = std::fs::remove_file(&staged_pure_path);
            // `claim_path` was already verified to be the old legacy card persisted in SQLite,
            // while `target_path` now holds a newer externally created file.
            remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
            let _ = std::fs::remove_dir(&claims_dir);
            Err(DomainError::Conflict(format!(
                "Refusing to overwrite concurrently created character PNG {} during migration strip (preserving newer file untouched)",
                target_path.display()
            )))
        }
        Err(error) => {
            let _ = std::fs::remove_file(&staged_pure_path);
            // Only restore if target is confirmed absent; if removing a partial fallback copy
            // itself failed or metadata inspection errored transiently, leave the `"publish"`
            // marker + claim intact for startup recovery (R10-P2-2).
            if matches!(
                std::fs::symlink_metadata(&target_path),
                Err(ref e) if e.kind() == ErrorKind::NotFound
            ) {
                let _ = std::fs::remove_file(&copying_path);
                if try_restore_claim_to_source_with_marker(&claim_path, &source_path, &copying_path)
                {
                    remove_claim_artifacts(&claim_path, &meta_path, &copying_path);
                    let _ = std::fs::remove_dir(&claims_dir);
                }
            }
            Err(DomainError::InternalError(format!(
                "Failed to publish stripped character avatar {} without overwrite: {error}",
                target_path.display()
            )))
        }
    }
}

fn apply_file_modified_ms(
    file: &std::fs::File,
    path: &Path,
    modified_ms: i64,
) -> Result<(), DomainError> {
    if modified_ms <= 0 {
        return Ok(());
    }
    let target_time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(modified_ms as u64);
    file.set_modified(target_time).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to set modified time ({modified_ms} ms) on {}: {error}",
            path.display()
        ))
    })
}

fn set_file_modified_ms_blocking(path: &Path, modified_ms: i64) -> Result<(), DomainError> {
    if modified_ms <= 0 {
        return Ok(());
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to open staged avatar {} to set modified time: {error}",
                path.display()
            ))
        })?;
    apply_file_modified_ms(&file, path, modified_ms)
}

fn persist_bytes_with_mtime_blocking(
    target_path: &Path,
    bytes: &[u8],
    modified_ms: Option<i64>,
) -> Result<(), DomainError> {
    let Some(ms) = modified_ms.filter(|&ms| ms > 0) else {
        return persist_bytes_file_blocking(target_path, bytes);
    };
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            DomainError::InternalError(format!("Failed to create {}: {error}", parent.display()))
        })?;
    }
    let temp_path = unique_temp_path(target_path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create staged avatar {}: {error}",
                temp_path.display()
            ))
        })?;
    let result = (|| -> Result<(), DomainError> {
        file.write_all(bytes).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to write staged avatar {}: {error}",
                temp_path.display()
            ))
        })?;
        apply_file_modified_ms(&file, &temp_path, ms)?;
        file.sync_all().map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to sync staged avatar {} for {}: {error}",
                temp_path.display(),
                target_path.display()
            ))
        })?;
        drop(file);
        replace_file_blocking(&temp_path, target_path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

fn publish_avatar_write_with_variants_blocking(
    characters_dir: &Path,
    canonical_avatar: &str,
    pure_bytes: &[u8],
    staged_tmp: Option<&Path>,
    extension_variants: Vec<PathBuf>,
    modified_ms: Option<i64>,
) -> Result<(), DomainError> {
    let target_path = characters_dir.join(canonical_avatar);

    #[cfg(test)]
    test_hooks::maybe_inject_publish_failure(&target_path)?;

    std::fs::create_dir_all(characters_dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to create characters directory {}: {error}",
            characters_dir.display()
        ))
    })?;

    // R3-P2-01: Never replace a symlink or directory at the canonical target path.
    let _ = ensure_canonical_target_is_regular_or_absent(&target_path)?;

    let mut moved_variants = Vec::<(PathBuf, PathBuf)>::with_capacity(extension_variants.len());
    for variant_path in extension_variants {
        // Re-check `symlink_metadata` right before rename so we never move a directory/symlink.
        match std::fs::symlink_metadata(&variant_path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                for (orig, tmp) in moved_variants {
                    let _ = std::fs::rename(&tmp, &orig);
                }
                return Err(DomainError::InternalError(format!(
                    "Failed to inspect extension-variant avatar {}: {error}",
                    variant_path.display()
                )));
            }
        }
        let backup_tmp = unique_temp_path(&variant_path);
        match std::fs::rename(&variant_path, &backup_tmp) {
            Ok(()) => moved_variants.push((variant_path, backup_tmp)),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                for (orig, tmp) in moved_variants {
                    let _ = std::fs::rename(&tmp, &orig);
                }
                return Err(DomainError::InternalError(format!(
                    "Failed to move extension-variant avatar {} before canonical write: {error}",
                    variant_path.display()
                )));
            }
        }
    }

    let write_res = match staged_tmp {
        Some(tmp_path) => {
            let mtime_res = match modified_ms.filter(|&ms| ms > 0) {
                Some(ms) => set_file_modified_ms_blocking(tmp_path, ms),
                None => Ok(()),
            };
            mtime_res.and_then(|()| replace_file_blocking(tmp_path, &target_path))
        }
        None => persist_bytes_with_mtime_blocking(&target_path, pure_bytes, modified_ms),
    };

    match write_res {
        Ok(()) => {
            for (_, backup_tmp) in moved_variants {
                let _ = std::fs::remove_file(&backup_tmp);
            }
            Ok(())
        }
        Err(error) => {
            if let Some(tmp_path) = staged_tmp {
                let _ = std::fs::remove_file(tmp_path);
            }
            for (orig, backup_tmp) in moved_variants {
                let _ = std::fs::rename(&backup_tmp, &orig);
            }
            Err(error)
        }
    }
}

fn publish_avatar_delete_with_variants_blocking(
    characters_dir: &Path,
    canonical_avatar: &str,
    extension_variants: Vec<PathBuf>,
) -> Result<(), DomainError> {
    let target_path = characters_dir.join(canonical_avatar);

    #[cfg(test)]
    test_hooks::maybe_inject_publish_failure(&target_path)?;

    // R3-P2-01: Refuse to unlink symlinks or directories at the canonical target path.
    if ensure_canonical_target_is_regular_or_absent(&target_path)? {
        match std::fs::remove_file(&target_path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to remove character avatar {}: {error}",
                    target_path.display()
                )));
            }
        }
    }
    // Remove ONLY exact-stem extension-case variant regular files (e.g. `Alice.PNG`),
    // NEVER distinct-case stems (`alice.png`) or directories (R2-P1-02).
    for variant_path in extension_variants {
        match std::fs::symlink_metadata(&variant_path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to inspect extension-variant character avatar {}: {error}",
                    variant_path.display()
                )));
            }
        }
        match std::fs::remove_file(&variant_path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to remove extension-variant character avatar {}: {error}",
                    variant_path.display()
                )));
            }
        }
    }
    Ok(())
}

struct PendingAvatarOpRow {
    avatar: String,
    op_seq: i64,
    op_kind: String,
    avatar_bytes: Option<Vec<u8>>,
    expected_source_sha256: Option<String>,
    created_at_ms: i64,
}

/// Version-bound staged temporary file created before the SQLite transaction commit so a
/// staged file can ONLY ever be published for the exact `(avatar, op_seq)` that created it
/// (R2-P1-01).
pub(crate) struct StagedAvatarFile {
    pub(crate) avatar: String,
    pub(crate) op_seq: i64,
    pub(crate) path: PathBuf,
}

fn cleanup_staged_file(staged: Option<&StagedAvatarFile>) {
    if let Some(staged) = staged {
        let _ = std::fs::remove_file(&staged.path);
    }
}

/// Internal implementation executed strictly while holding `outbox_publish_mutex_for_dir`.
///
/// Guarantees:
/// - **Linearizable ordering (R2-P1-01)**: All reads from `pending_character_avatar_ops`,
///   disk writes/deletes, and conditional `DELETE WHERE avatar = ?1 AND op_seq = ?2` happen
///   exclusively inside the directory-wide publish lock. If a newer SQLite transaction
///   overwrote the row with a higher `op_seq` during disk publish, `deleted == 0` is detected
///   and the loop immediately pulls and publishes that newer `op_seq` before releasing the lock.
/// - **O(1) BLOB memory & O(M) directory scan (R2-P2-03)**: Streams strictly ONE row at a
///   time (`LIMIT 1`), dropping each BLOB immediately after publish, and scans `characters_dir`
///   at most ONCE for the entire drain batch (0 times when the outbox is empty).
fn reconcile_pending_character_avatars_locked(
    library: &SqliteLibrary,
    characters_dir: &Path,
    staged_file: Option<&StagedAvatarFile>,
) -> Result<usize, DomainError> {
    // R4-P1-04 / R5-P1-01: Always recover any interrupted atomic migration claims BEFORE
    // early-returning on an empty outbox (fast-paths via single `symlink_metadata` when no claims
    // dir exists).
    recover_interrupted_migration_claims_blocking(library, characters_dir)?;

    let has_any = library.with_read(has_pending_character_avatar_ops)?;
    if !has_any {
        cleanup_staged_file(staged_file);
        return Ok(0);
    }

    let mut dir_index = index_extension_case_variants_once(characters_dir)?;
    let mut staged_consumed = false;
    let mut published = 0usize;

    loop {
        let next_op: Option<PendingAvatarOpRow> = library.with_read(|conn| {
            query_optional(
                conn,
                "SELECT avatar, op_seq, op_kind, avatar_bytes, expected_source_sha256, created_at_ms
                 FROM pending_character_avatar_ops
                 ORDER BY op_seq ASC, avatar ASC
                 LIMIT 1",
                [],
                |r| {
                    Ok(PendingAvatarOpRow {
                        avatar: r.get(0)?,
                        op_seq: r.get(1)?,
                        op_kind: r.get(2)?,
                        avatar_bytes: r.get(3)?,
                        expected_source_sha256: r.get(4)?,
                        created_at_ms: r.get(5)?,
                    })
                },
                "Fetch next pending character avatar op",
            )
        })?;

        let Some(op) = next_op else {
            break;
        };

        #[cfg(test)]
        if let Some(bytes) = op.avatar_bytes.as_deref() {
            test_hooks::record_live_blob_bytes(characters_dir, bytes.len());
        }

        let stem = avatar_stem(&op.avatar);
        if stem.is_empty() || !validate_path_segment(stem) {
            if !staged_consumed {
                cleanup_staged_file(staged_file);
            }
            return Err(DomainError::InvalidData(format!(
                "Invalid avatar name in pending_character_avatar_ops: `{}`",
                op.avatar
            )));
        }

        #[cfg(test)]
        test_hooks::maybe_invoke_before_publish_hook(&characters_dir.join(&op.avatar), op.op_seq);

        let matched_staged_tmp = staged_file
            .filter(|s| !staged_consumed && s.avatar == op.avatar && s.op_seq == op.op_seq)
            .map(|s| s.path.as_path());
        let canonical_exists_exact = dir_index.canonical_files.remove(&op.avatar);
        let variants = dir_index
            .extension_variants
            .remove(&op.avatar)
            .unwrap_or_default();

        let result: Result<Option<MigrationClaimCleanup>, DomainError> = match op.op_kind.as_str() {
            "write" => {
                let Some(bytes) = op.avatar_bytes.as_deref() else {
                    if !staged_consumed {
                        cleanup_staged_file(staged_file);
                    }
                    return Err(DomainError::InvalidData(format!(
                        "Pending avatar write op for `{}` is missing avatar_bytes",
                        op.avatar
                    )));
                };
                if let Some(expected_sha) = op.expected_source_sha256.as_deref() {
                    publish_migration_strip_blocking(
                        characters_dir,
                        &op.avatar,
                        op.op_seq,
                        bytes,
                        canonical_exists_exact,
                        variants,
                        expected_sha,
                    )
                    .map(Some)
                } else {
                    if matched_staged_tmp.is_some() {
                        staged_consumed = true;
                    }
                    publish_avatar_write_with_variants_blocking(
                        characters_dir,
                        &op.avatar,
                        bytes,
                        matched_staged_tmp,
                        variants,
                        Some(op.created_at_ms).filter(|&ms| ms > 0),
                    )
                    .map(|()| None)
                }
            }
            "delete" => {
                publish_avatar_delete_with_variants_blocking(characters_dir, &op.avatar, variants)
                    .map(|()| None)
            }
            other => {
                if !staged_consumed {
                    cleanup_staged_file(staged_file);
                }
                return Err(DomainError::InvalidData(format!(
                    "Unsupported pending character avatar op_kind `{other}` for `{}`",
                    op.avatar
                )));
            }
        };

        let claim_cleanup = match result {
            Ok(cleanup) => cleanup,
            Err(error) => {
                if !staged_consumed {
                    cleanup_staged_file(staged_file);
                }
                // R3-P1-03: If a migration-strip precondition failed because the disk file changed
                // externally (`expected_source_sha256` mismatch -> `DomainError::Conflict`), clear
                // ONLY that stale migration-strip outbox entry so the newer untouched disk file is
                // preserved and future unrelated operations are not permanently wedged, while still
                // surfacing the explicit `Conflict` error to the caller!
                if op.expected_source_sha256.is_some() && matches!(error, DomainError::Conflict(_))
                {
                    let avatar = op.avatar;
                    let op_seq = op.op_seq;
                    let _ = library.with_write(|conn| {
                        exec(
                            conn,
                            "DELETE FROM pending_character_avatar_ops
                             WHERE avatar = ?1 AND op_seq = ?2",
                            params![avatar, op_seq],
                            "Clear conflicted stale migration-strip outbox op",
                        )?;
                        Ok(())
                    });
                }
                return Err(error);
            }
        };

        #[cfg(test)]
        if claim_cleanup.is_some() {
            test_hooks::maybe_inject_post_publish_crash(&characters_dir.join(&op.avatar))?;
        }

        let avatar = op.avatar;
        let op_seq = op.op_seq;
        let deleted = library.with_write(|conn| {
            exec(
                conn,
                "DELETE FROM pending_character_avatar_ops
                 WHERE avatar = ?1 AND op_seq = ?2",
                params![avatar, op_seq],
                "Clear published pending character avatar op",
            )
        })?;

        // R5-P1-01: Remove the migration claim proof STRICTLY AFTER SQLite commits outbox deletion!
        if let Some(cleanup) = claim_cleanup {
            cleanup.cleanup();
        }

        if deleted > 0 {
            published += 1;
        }
        // If `deleted == 0`, a concurrent SQLite transaction superseded this avatar with a
        // strictly higher `op_seq` while we were writing disk; the next loop iteration will
        // immediately fetch and publish that newer `op_seq` before releasing the publish lock!
        // `op.avatar_bytes` is dropped here at the end of the loop iteration (O(1) peak RAM).
    }

    if !staged_consumed {
        cleanup_staged_file(staged_file);
    }
    Ok(published)
}

/// Acquires the process-wide shared publish lock for `characters_dir`, replays & clears all
/// pending avatar operations in strictly monotonic `op_seq` order, and returns the number
/// of completed entries.
pub(crate) fn reconcile_pending_character_avatars_blocking(
    library: &SqliteLibrary,
    characters_dir: &Path,
    staged_file: Option<&StagedAvatarFile>,
) -> Result<usize, DomainError> {
    let lock = outbox_publish_mutex_for_dir(characters_dir);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    reconcile_pending_character_avatars_locked(library, characters_dir, staged_file)
}

pub(crate) async fn reconcile_pending_character_avatars_async(
    library: &Arc<SqliteLibrary>,
    characters_dir: &Path,
    staged_file: Option<StagedAvatarFile>,
) -> Result<usize, DomainError> {
    let lib = Arc::clone(library);
    let dir = characters_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        reconcile_pending_character_avatars_blocking(&lib, &dir, staged_file.as_ref())
    })
    .await
    .map_err(|error| {
        DomainError::InternalError(format!("Avatar outbox reconciliation task failed: {error}"))
    })?
}

/// Executes `f` under the process-wide shared publish mutex for `characters_dir` AFTER
/// reconciling all pending avatar operations and asserting the outbox is clean — eliminating
/// any check-then-read race between concurrent publishes and readers (R2-P1-04).
pub(crate) fn with_consistent_character_avatars_blocking<T>(
    library: &SqliteLibrary,
    characters_dir: &Path,
    specific_avatar: Option<&str>,
    f: impl FnOnce() -> Result<T, DomainError>,
) -> Result<T, DomainError> {
    let lock = outbox_publish_mutex_for_dir(characters_dir);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    reconcile_pending_character_avatars_locked(library, characters_dir, None)?;
    library.with_read(|conn| ensure_no_pending_character_avatars_in_conn(conn, specific_avatar))?;
    f()
}

/// Coherent single-version snapshot of a character's SQLite metadata, monotonic internal
/// revision, and physical pure avatar read together while holding
/// `outbox_publish_mutex_for_dir` (R3-P1-01, R4-P1-02, R4-P1-03).
pub(crate) struct ConsistentCharacterSnapshot {
    pub(crate) full_card_json: String,
    pub(crate) png_size: i64,
    pub(crate) png_ctime_ms: i64,
    pub(crate) updated_at_ms: i64,
    pub(crate) revision: i64,
    pub(crate) avatar_bytes: Option<Vec<u8>>,
}

/// Atomically reads a guaranteed same-version `(SQLite character row, physical avatar PNG)`
/// snapshot for `stem` while holding `outbox_publish_mutex_for_dir(characters_dir)` (R3-P1-01).
///
/// Proof of version coherence:
/// - Because the caller holds `outbox_publish_mutex_for_dir`, no concurrent Sync or local
///   reconciler can publish a newer avatar onto disk during steps 2..4.
/// - Inside a single SQLite read connection, we verify `pending_character_avatar_ops` has NO
///   pending entry for `canonical` AND read the `characters` row.
/// - If a concurrent SQLite commit just queued a new outbox entry between reconcile and read,
///   we immediately drain it inside the same held mutex and retry, guaranteeing the returned
///   `(full_card_json, avatar_bytes)` strictly belong to the exact same committed version
///   (either all A or all B, NEVER mixed A+B).
pub(crate) fn read_consistent_character_snapshot_blocking(
    library: &SqliteLibrary,
    characters_dir: &Path,
    stem: &str,
) -> Result<Option<ConsistentCharacterSnapshot>, DomainError> {
    let lock = outbox_publish_mutex_for_dir(characters_dir);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    let canonical = canonical_character_avatar(stem);

    for _ in 0..8 {
        reconcile_pending_character_avatars_locked(library, characters_dir, None)?;
        let snapshot_row = library.with_read(|conn| {
            if has_pending_character_avatar_op_for(conn, &canonical)? {
                return Ok(None);
            }
            let row = query_optional(
                conn,
                "SELECT full_card_json, png_size, png_ctime_ms, updated_at_ms, revision
                 FROM characters
                 WHERE avatar = ?1",
                [&canonical],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
                "Read consistent character snapshot row",
            )?;
            Ok(Some(row))
        })?;

        let Some(maybe_row) = snapshot_row else {
            // A concurrent SQLite transaction committed a newer outbox row right before our read;
            // loop and publish it under the held mutex so we observe a clean same-version snapshot.
            continue;
        };
        let Some((full_card_json, png_size, png_ctime_ms, updated_at_ms, revision)) = maybe_row
        else {
            return Ok(None);
        };

        let path = characters_dir.join(&canonical);
        let avatar_bytes = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => match std::fs::read(&path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(DomainError::InternalError(format!(
                        "Failed to read character avatar {}: {error}",
                        path.display()
                    )));
                }
            },
            Ok(_) => {
                return Err(DomainError::InvalidData(format!(
                    "Refusing to read non-regular character avatar path (symlink or directory): {}",
                    path.display()
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to inspect character avatar {}: {error}",
                    path.display()
                )));
            }
        };

        return Ok(Some(ConsistentCharacterSnapshot {
            full_card_json,
            png_size,
            png_ctime_ms,
            updated_at_ms,
            revision,
            avatar_bytes,
        }));
    }

    Err(DomainError::Conflict(format!(
        "Character `{stem}` changed continuously while acquiring a consistent metadata/avatar snapshot"
    )))
}

pub(crate) async fn read_consistent_character_snapshot_async(
    library: &Arc<SqliteLibrary>,
    characters_dir: &Path,
    stem: &str,
) -> Result<Option<ConsistentCharacterSnapshot>, DomainError> {
    let lib = Arc::clone(library);
    let dir = characters_dir.to_path_buf();
    let stem_owned = stem.to_owned();
    tokio::task::spawn_blocking(move || {
        read_consistent_character_snapshot_blocking(&lib, &dir, &stem_owned)
    })
    .await
    .map_err(|error| {
        DomainError::InternalError(format!(
            "Consistent character snapshot task failed: {error}"
        ))
    })?
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, OnceLock};

    use tt_domain::errors::DomainError;

    #[derive(Clone)]
    struct FailureRule {
        reason: String,
    }

    type BeforePublishCallback = Arc<dyn Fn(i64) + Send + Sync + 'static>;
    type AfterMigrationVerifyCallback = Arc<dyn Fn() + Send + Sync + 'static>;

    fn failure_rules() -> &'static Mutex<HashMap<PathBuf, FailureRule>> {
        static RULES: OnceLock<Mutex<HashMap<PathBuf, FailureRule>>> = OnceLock::new();
        RULES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn before_publish_hooks() -> &'static Mutex<HashMap<PathBuf, BeforePublishCallback>> {
        static HOOKS: OnceLock<Mutex<HashMap<PathBuf, BeforePublishCallback>>> = OnceLock::new();
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn after_migration_verify_hooks()
    -> &'static Mutex<HashMap<PathBuf, AfterMigrationVerifyCallback>> {
        static HOOKS: OnceLock<Mutex<HashMap<PathBuf, AfterMigrationVerifyCallback>>> =
            OnceLock::new();
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn post_publish_crash_rules() -> &'static Mutex<HashMap<PathBuf, String>> {
        static RULES: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
        RULES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    #[derive(Default, Clone, Copy, Debug)]
    pub(crate) struct ReconcileMetrics {
        pub(crate) dir_scans: usize,
        pub(crate) max_single_blob_bytes: usize,
    }

    fn metrics_table() -> &'static Mutex<HashMap<PathBuf, ReconcileMetrics>> {
        static METRICS: OnceLock<Mutex<HashMap<PathBuf, ReconcileMetrics>>> = OnceLock::new();
        METRICS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Injects a persistent publish failure for exact `target_path` until dropped.
    pub(crate) struct ScopedAvatarPublishFailure {
        path: PathBuf,
    }

    impl ScopedAvatarPublishFailure {
        pub(crate) fn persistent(path: PathBuf, reason: impl Into<String>) -> Self {
            failure_rules()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(
                    path.clone(),
                    FailureRule {
                        reason: reason.into(),
                    },
                );
            Self { path }
        }
    }

    impl Drop for ScopedAvatarPublishFailure {
        fn drop(&mut self) {
            failure_rules()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.path);
        }
    }

    /// Injects a callback invoked right after fetching a pending op and before publishing
    /// `target_path`, allowing deterministic concurrency & superseding-version tests.
    pub(crate) struct ScopedBeforePublishHook {
        path: PathBuf,
    }

    impl ScopedBeforePublishHook {
        pub(crate) fn install(
            path: PathBuf,
            callback: impl Fn(i64) + Send + Sync + 'static,
        ) -> Self {
            before_publish_hooks()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(path.clone(), Arc::new(callback));
            Self { path }
        }
    }

    impl Drop for ScopedBeforePublishHook {
        fn drop(&mut self) {
            before_publish_hooks()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.path);
        }
    }

    pub(crate) fn reset_metrics(dir: &Path) {
        let key = super::normalize_lock_dir_key(dir);
        metrics_table()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, ReconcileMetrics::default());
    }

    pub(crate) fn snapshot_metrics(dir: &Path) -> ReconcileMetrics {
        let key = super::normalize_lock_dir_key(dir);
        metrics_table()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn record_dir_scan(dir: &Path) {
        let key = super::normalize_lock_dir_key(dir);
        if let Some(entry) = metrics_table()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(&key)
        {
            entry.dir_scans += 1;
        }
    }

    pub(crate) fn record_live_blob_bytes(dir: &Path, bytes: usize) {
        let key = super::normalize_lock_dir_key(dir);
        if let Some(entry) = metrics_table()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(&key)
        {
            entry.max_single_blob_bytes = entry.max_single_blob_bytes.max(bytes);
        }
    }

    pub(crate) fn maybe_inject_publish_failure(target_path: &Path) -> Result<(), DomainError> {
        let guard = failure_rules().lock().unwrap_or_else(|p| p.into_inner());
        let Some(rule) = guard.get(target_path) else {
            return Ok(());
        };
        Err(DomainError::InternalError(format!(
            "Injected character avatar publish failure for {}: {}",
            target_path.display(),
            rule.reason
        )))
    }

    /// Injects a simulated crash strictly AFTER `publish_file_no_overwrite_blocking` publishes the
    /// canonical pure avatar and BEFORE SQLite clears `pending_character_avatar_ops` or removes the
    /// migration claim files (D3-R6-01).
    pub(crate) struct ScopedPostPublishCrashHook {
        path: PathBuf,
    }

    impl ScopedPostPublishCrashHook {
        pub(crate) fn install(path: PathBuf, reason: impl Into<String>) -> Self {
            post_publish_crash_rules()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(path.clone(), reason.into());
            Self { path }
        }
    }

    impl Drop for ScopedPostPublishCrashHook {
        fn drop(&mut self) {
            post_publish_crash_rules()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.path);
        }
    }

    pub(crate) fn maybe_inject_post_publish_crash(target_path: &Path) -> Result<(), DomainError> {
        let reason = post_publish_crash_rules()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(target_path)
            .cloned();
        let Some(reason) = reason else {
            return Ok(());
        };
        Err(DomainError::InternalError(format!(
            "Simulated post-publish crash for {}: {}",
            target_path.display(),
            reason
        )))
    }

    /// Injects a callback invoked strictly AFTER migration SHA-256 verification on the claimed
    /// source file succeeds and BEFORE atomic no-overwrite publish to `target_path` (D3-R5-04).
    pub(crate) struct ScopedAfterMigrationVerifyHook {
        path: PathBuf,
    }

    impl ScopedAfterMigrationVerifyHook {
        pub(crate) fn install(path: PathBuf, callback: impl Fn() + Send + Sync + 'static) -> Self {
            after_migration_verify_hooks()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(path.clone(), Arc::new(callback));
            Self { path }
        }
    }

    impl Drop for ScopedAfterMigrationVerifyHook {
        fn drop(&mut self) {
            after_migration_verify_hooks()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.path);
        }
    }

    pub(crate) fn maybe_invoke_before_publish_hook(target_path: &Path, op_seq: i64) {
        let hook = before_publish_hooks()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(target_path)
            .cloned();
        if let Some(cb) = hook {
            cb(op_seq);
        }
    }

    pub(crate) fn maybe_invoke_after_migration_verify_hook(target_path: &Path) {
        let hook = after_migration_verify_hooks()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(target_path)
            .cloned();
        if let Some(cb) = hook {
            cb();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::png_card_metadata::write_character_data_to_png;
    use crate::repositories::character_card_codec::PLACEHOLDER_AVATAR_PNG;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
    use tt_ports::sync::SyncPrimaryStorageProjection;

    fn make_png(w: u32, h: u32, seed: u8) -> Vec<u8> {
        let mut img = image::RgbaImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([
                seed.wrapping_add((x * 7) as u8),
                seed.wrapping_mul(3).wrapping_add((y * 11) as u8),
                seed.wrapping_add(((x ^ y) * 5) as u8),
                255,
            ]);
        }
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode png");
        out
    }

    #[test]
    fn concurrent_reconcilers_and_superseding_op_seq_never_overwrite_newer_avatar() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        std::fs::create_dir_all(&chars_dir).unwrap();

        let avatar_a = make_png(4, 4, 11);
        let avatar_b = make_png(4, 4, 222);
        assert_ne!(avatar_a, avatar_b);

        // Enqueue version A (`op_seq = 1`) and create a version-bound staged temp file for it.
        let op_seq_a = lib
            .with_tx(|tx| enqueue_pending_avatar_write_in_tx(tx, "RaceHero.png", &avatar_a, 1_000))
            .unwrap();
        let staged_a = stage_avatar_temp_file_blocking(&chars_dir, "RaceHero.png", &avatar_a)
            .expect("stage A");

        let target = chars_dir.join("RaceHero.png");
        let triggered = Arc::new(AtomicBool::new(false));
        let concurrent_handle: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(Mutex::new(None));

        // Right after Reconciler A fetches `op_seq = 1` (and BEFORE writing disk), simulate a
        // superseding SQLite commit for `op_seq = 2` (avatar B) PLUS a second concurrent
        // reconciler B racing on the same `characters_dir`!
        let lib_hook = Arc::clone(&lib);
        let dir_hook = chars_dir.clone();
        let avatar_b_hook = avatar_b.clone();
        let triggered_hook = Arc::clone(&triggered);
        let handle_hook = Arc::clone(&concurrent_handle);
        let _hook = test_hooks::ScopedBeforePublishHook::install(target.clone(), move |seq| {
            if seq == op_seq_a && !triggered_hook.swap(true, Ordering::SeqCst) {
                let op_seq_b = lib_hook
                    .with_tx(|tx| {
                        enqueue_pending_avatar_write_in_tx(
                            tx,
                            "RaceHero.png",
                            &avatar_b_hook,
                            1_000, // Even identical millisecond timestamp!
                        )
                    })
                    .expect("commit superseding op_seq B");
                assert!(op_seq_b > op_seq_a);

                let lib_t2 = Arc::clone(&lib_hook);
                let dir_t2 = dir_hook.clone();
                let jh = std::thread::spawn(move || {
                    reconcile_pending_character_avatars_blocking(&lib_t2, &dir_t2, None)
                        .expect("concurrent reconciler B succeeds");
                });
                *handle_hook.lock().unwrap() = Some(jh);
                // Give thread B time to contend on the shared publish mutex while A publishes A.
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        });

        let staged_for_a = StagedAvatarFile {
            avatar: "RaceHero.png".to_string(),
            op_seq: op_seq_a,
            path: staged_a,
        };
        reconcile_pending_character_avatars_blocking(&lib, &chars_dir, Some(&staged_for_a))
            .expect("reconciler A finishes cleanly");

        if let Some(jh) = concurrent_handle.lock().unwrap().take() {
            jh.join().expect("join reconciler B");
        }

        // Final invariant: disk MUST hold newer Avatar B (NEVER reverted to A!) and outbox empty.
        assert_eq!(
            std::fs::read(&target).unwrap(),
            avatar_b,
            "older op_seq A MUST NEVER overwrite newer op_seq B under concurrent reconciliation"
        );
        let remaining: i64 = lib
            .with_read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM pending_character_avatar_ops",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count outbox", e))
            })
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn same_millisecond_writes_get_distinct_monotonic_op_seq_and_old_delete_cannot_clear_new() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        std::fs::create_dir_all(&chars_dir).unwrap();

        let avatar_1 = make_png(2, 2, 10);
        let avatar_2 = make_png(2, 2, 90);
        let same_ms = 1_700_000_000_000i64;

        let seq1 = lib
            .with_tx(|tx| enqueue_pending_avatar_write_in_tx(tx, "SameMs.png", &avatar_1, same_ms))
            .unwrap();
        let seq2 = lib
            .with_tx(|tx| enqueue_pending_avatar_write_in_tx(tx, "SameMs.png", &avatar_2, same_ms))
            .unwrap();
        assert!(
            seq2 > seq1,
            "same-millisecond writes MUST receive strictly increasing op_seq"
        );

        // Attempting to delete the old `seq1` MUST affect 0 rows and preserve the `seq2` outbox entry.
        let deleted_stale = lib
            .with_write(|conn| {
                exec(
                    conn,
                    "DELETE FROM pending_character_avatar_ops WHERE avatar = ?1 AND op_seq = ?2",
                    params!["SameMs.png", seq1],
                    "Attempt stale seq1 delete",
                )
            })
            .unwrap();
        assert_eq!(
            deleted_stale, 0,
            "old op_seq MUST NOT delete newer outbox row"
        );

        // Even passing a staged temp file bound to stale `seq1` MUST NOT publish stale bytes for `seq2`!
        let stale_tmp =
            stage_avatar_temp_file_blocking(&chars_dir, "SameMs.png", &avatar_1).unwrap();
        let stale_staged = StagedAvatarFile {
            avatar: "SameMs.png".to_string(),
            op_seq: seq1,
            path: stale_tmp.clone(),
        };
        reconcile_pending_character_avatars_blocking(&lib, &chars_dir, Some(&stale_staged))
            .expect("reconcile publishes seq2");
        assert_eq!(
            std::fs::read(chars_dir.join("SameMs.png")).unwrap(),
            avatar_2,
            "version-mismatched staged file for seq1 MUST NOT overwrite seq2 bytes"
        );
        assert!(
            !stale_tmp.exists(),
            "unused stale staged temp file must be cleaned up"
        );
    }

    #[test]
    fn same_stem_extension_normalization_never_deletes_distinct_case_stem_or_directory() {
        // Pure contract assertions (platform-independent):
        assert!(is_same_stem_extension_case_variant(
            "Alice.PNG",
            "Alice.png"
        ));
        assert!(is_same_stem_extension_case_variant(
            "Alice.Png",
            "Alice.png"
        ));
        assert!(
            !is_same_stem_extension_case_variant("alice.png", "Alice.png"),
            "distinct-case stem `alice.png` MUST NEVER be classified as extension variant of `Alice.png`"
        );
        assert!(
            !is_same_stem_extension_case_variant("ALICE.PNG", "Alice.png"),
            "distinct-case stem `ALICE.PNG` MUST NEVER match `Alice.png`"
        );
        assert!(!is_same_stem_extension_case_variant(
            "Alice.png",
            "Alice.png"
        ));

        // Verify a directory named `Hero.PNG` is never touched when publishing/deleting `Hero.png`.
        let temp = tempfile::tempdir().expect("tempdir");
        let chars_dir = temp.path().join("characters");
        std::fs::create_dir_all(&chars_dir).unwrap();
        let dir_probe_a = chars_dir.join("CaseProbe.txt");
        let dir_probe_b = chars_dir.join("caseprobe.txt");
        std::fs::write(&dir_probe_a, b"a").unwrap();
        std::fs::write(&dir_probe_b, b"b").unwrap();
        let is_case_sensitive_fs = std::fs::read(&dir_probe_a).unwrap() == b"a";
        let _ = std::fs::remove_file(&dir_probe_a);
        let _ = std::fs::remove_file(&dir_probe_b);

        if is_case_sensitive_fs {
            let alice_upper = make_png(2, 2, 10);
            let alice_lower = make_png(2, 2, 200);
            let alice_new = make_png(2, 2, 77);
            std::fs::write(chars_dir.join("Alice.png"), &alice_upper).unwrap();
            std::fs::write(chars_dir.join("alice.png"), &alice_lower).unwrap();

            publish_avatar_write_blocking(&chars_dir, "Alice.png", &alice_new, None).unwrap();
            assert_eq!(
                std::fs::read(chars_dir.join("Alice.png")).unwrap(),
                alice_new
            );
            assert_eq!(
                std::fs::read(chars_dir.join("alice.png")).unwrap(),
                alice_lower,
                "publishing `Alice.png` MUST NOT delete or modify `alice.png`"
            );

            let mut idx = index_extension_case_variants_once(&chars_dir).unwrap();
            let variants = idx
                .extension_variants
                .remove("Alice.png")
                .unwrap_or_default();
            publish_avatar_delete_with_variants_blocking(&chars_dir, "Alice.png", variants)
                .unwrap();
            assert!(!chars_dir.join("Alice.png").exists());
            assert_eq!(
                std::fs::read(chars_dir.join("alice.png")).unwrap(),
                alice_lower,
                "deleting `Alice.png` MUST NOT delete `alice.png`"
            );

            // Directory with extension-case name `DirHero.PNG/` MUST NOT be moved or deleted.
            let fake_dir = chars_dir.join("DirHero.PNG");
            std::fs::create_dir_all(&fake_dir).unwrap();
            std::fs::write(fake_dir.join("keep.txt"), b"ok").unwrap();
            publish_avatar_write_blocking(&chars_dir, "DirHero.png", &alice_new, None).unwrap();
            assert!(
                fake_dir.is_dir(),
                "directory `DirHero.PNG/` MUST NOT be moved/removed"
            );
        } else {
            // Even on case-insensitive filesystems, verify `index_extension_case_variants_once`
            // ignores directories and only indexes exact-stem non-lowercase `.png` regular files.
            let sprite_dir = chars_dir.join("SpriteDir.PNG");
            std::fs::create_dir_all(&sprite_dir).unwrap();
            std::fs::write(chars_dir.join("Upper.PNG"), PLACEHOLDER_AVATAR_PNG).unwrap();
            let index = index_extension_case_variants_once(&chars_dir).unwrap();
            assert!(
                !index.extension_variants.contains_key("SpriteDir.png"),
                "directories must never be indexed"
            );
            assert_eq!(
                index.extension_variants.get("Upper.png").map(Vec::len),
                Some(1)
            );
        }
    }

    #[test]
    fn unicode_filenames_and_sprite_dirs_never_panic_in_ci_strip_or_sync_targets() {
        // Every one of these inputs previously risked slicing mid-UTF-8-char on `len() - 4`!
        assert_eq!(strip_png_extension_ci("角色"), None);
        assert_eq!(strip_png_extension_ci("爱丽丝"), None);
        assert_eq!(strip_png_extension_ci("角色.PNG"), Some("角色"));
        assert_eq!(strip_png_extension_ci("角色.Png"), Some("角色"));
        assert_eq!(strip_png_extension_ci("爱丽丝.png"), Some("爱丽丝"));
        assert_eq!(strip_png_extension_ci("角色说明.txt"), None);
        assert_eq!(strip_png_extension_ci("a"), None);
        assert_eq!(strip_png_extension_ci(""), None);
        assert_eq!(strip_png_extension_ci(".png"), None);

        // Real filesystem directory with Unicode sprite folder `角色/`, Unicode non-PNG files,
        // and uppercase Unicode `.PNG` character card.
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        std::fs::create_dir_all(chars_dir.join("角色")).unwrap();
        std::fs::create_dir_all(chars_dir.join("爱丽丝")).unwrap();
        std::fs::write(
            chars_dir.join("角色").join("happy.png"),
            PLACEHOLDER_AVATAR_PNG,
        )
        .unwrap();
        std::fs::write(chars_dir.join("说明.txt"), b"notes").unwrap();
        std::fs::write(chars_dir.join("角色"), b"").ok(); // no-op when directory exists

        let card_json = serde_json::json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": "角色",
            "data": { "name": "角色", "description": "Unicode card" }
        })
        .to_string();
        let card_png = write_character_data_to_png(PLACEHOLDER_AVATAR_PNG, &card_json).unwrap();
        std::fs::write(chars_dir.join("角色.PNG"), &card_png).unwrap();

        let listed = list_character_png_files_ci_blocking(&chars_dir).expect("list without panic");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "角色");

        // Sync target ownership & path parsing also handle Unicode inputs with zero panics.
        // Top-level character avatar PNGs under `default-user/characters/` ARE owned (when
        // `characters_dir` is configured) for transactional pure-PNG outbox commit, while
        // sprite subdirectories like `角色/happy.png` are NOT owned. Malformed `_lumen/records/`
        // paths ARE owned fail-closed so they can never fall back to plain disk writes.
        let proj =
            crate::SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir);
        assert!(!proj.owns_sync_path("default-user/characters/角色"));
        assert!(!proj.owns_sync_path("default-user/characters/爱丽丝"));
        assert!(!proj.owns_sync_path("default-user/characters/角色/happy.png"));
        assert!(!proj.owns_sync_path("default-user/characters/角色说明.txt"));
        assert!(proj.owns_sync_path("default-user/characters/角色.PNG"));
        assert!(proj.owns_sync_path("default-user/characters/角色.Png"));
        assert!(proj.owns_sync_path("default-user/characters/角色.png"));
        assert!(proj.owns_sync_path("_lumen/records/characters/角色.png"));
        assert!(matches!(
            proj.read_projected_file("_lumen/records/characters/角色.png", true),
            Err(DomainError::InvalidData(_))
        ));
        assert!(
            proj.owns_sync_path(&crate::sqlite_sync_projection::encode_character_sync_path(
                "角色.png"
            ))
        );
    }

    #[test]
    fn bulk_outbox_reconcile_streams_single_blob_and_scans_directory_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        std::fs::create_dir_all(&chars_dir).unwrap();

        // Populate 20 unrelated files in `characters_dir` to ensure directory enumeration cost
        // is O(M) (1 scan) rather than O(N * M) (20 scans).
        for i in 0..20 {
            std::fs::write(chars_dir.join(format!("unrelated_{i}.txt")), b"x").unwrap();
        }

        let mut total_queued_bytes = 0usize;
        let mut max_single_expected = 0usize;
        lib.with_tx(|tx| {
            for i in 0..20u8 {
                let png = make_png(96, 96, i.wrapping_mul(13));
                total_queued_bytes += png.len();
                max_single_expected = max_single_expected.max(png.len());
                let avatar = format!("BulkHero_{i:02}.png");
                let _ = enqueue_pending_avatar_write_in_tx(tx, &avatar, &png, 5_000)?;
            }
            Ok(())
        })
        .unwrap();

        test_hooks::reset_metrics(&chars_dir);
        let published = reconcile_pending_character_avatars_blocking(&lib, &chars_dir, None)
            .expect("bulk reconcile succeeds");
        let metrics = test_hooks::snapshot_metrics(&chars_dir);

        assert_eq!(published, 20);
        assert_eq!(
            metrics.dir_scans, 1,
            "bulk recovery of 20 avatars MUST scan characters_dir at most ONCE, not N times"
        );
        assert_eq!(
            metrics.max_single_blob_bytes, max_single_expected,
            "streamed LIMIT 1 recovery must only hold a single BLOB at a time"
        );
        assert!(
            metrics.max_single_blob_bytes * 10 < total_queued_bytes,
            "single live BLOB ({}) must be far smaller than total batch size ({})",
            metrics.max_single_blob_bytes,
            total_queued_bytes
        );

        // R3-P2-02: Verify SQLite uses `idx_pending_character_avatar_ops_seq` without TEMP B-TREE.
        let plan_details: Vec<String> = lib
            .with_read(|conn| {
                let mut stmt = conn
                    .prepare(
                        "EXPLAIN QUERY PLAN
                         SELECT avatar, op_seq, op_kind, avatar_bytes, expected_source_sha256, created_at_ms
                         FROM pending_character_avatar_ops
                         ORDER BY op_seq ASC, avatar ASC
                         LIMIT 1",
                    )
                    .map_err(|e| map_sqlite_error("prepare explain query plan", e))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(3))
                    .map_err(|e| map_sqlite_error("query explain query plan", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("read explain query plan", e))
            })
            .unwrap();
        let joined_plan = plan_details.join(" | ");
        assert!(
            joined_plan.contains("idx_pending_character_avatar_ops_seq"),
            "Outbox LIMIT 1 query MUST use idx_pending_character_avatar_ops_seq, got: {joined_plan}"
        );
        assert!(
            !joined_plan.contains("TEMP B-TREE"),
            "Outbox LIMIT 1 query MUST NOT use TEMP B-TREE sorting, got: {joined_plan}"
        );
    }

    #[test]
    fn canonical_symlink_target_is_refused_for_write_and_delete() {
        let temp = tempfile::tempdir().expect("tempdir");
        let chars_dir = temp.path().join("characters");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_file = outside.join("precious.png");
        let original = make_png(2, 2, 42);
        std::fs::write(&outside_file, &original).unwrap();

        let symlink_avatar = chars_dir.join("SymHero.png");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_file, &symlink_avatar).expect("symlink file");
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside_file, &symlink_avatar).expect("symlink file");

        let write_err =
            publish_avatar_write_blocking(&chars_dir, "SymHero.png", &make_png(2, 2, 99), None)
                .expect_err("write to canonical symlink path MUST be refused");
        assert!(
            matches!(write_err, DomainError::InvalidData(_)),
            "{write_err:?}"
        );

        let del_err =
            publish_avatar_delete_with_variants_blocking(&chars_dir, "SymHero.png", Vec::new())
                .expect_err("delete on canonical symlink path MUST be refused");
        assert!(
            matches!(del_err, DomainError::InvalidData(_)),
            "{del_err:?}"
        );

        assert!(
            std::fs::symlink_metadata(&symlink_avatar)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "canonical symlink itself must remain untouched"
        );
        assert_eq!(
            std::fs::read(&outside_file).unwrap(),
            original,
            "external symlink target must remain untouched"
        );
    }

    fn make_migration_card_pair(name: &str, seed: u8) -> (Vec<u8>, Vec<u8>) {
        let pure_png = make_png(12, 12, seed);
        let card_json = serde_json::json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": name,
            "data": { "name": name, "description": "Migration crash recovery test card" }
        })
        .to_string();
        let source_card_png =
            write_character_data_to_png(&pure_png, &card_json).expect("embed card metadata");
        assert_ne!(source_card_png, pure_png);
        (pure_png, source_card_png)
    }

    #[test]
    fn recovery_completes_when_same_name_restore_crashed_before_removing_claim() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let claims_dir = chars_dir.join(MIGRATION_CLAIMS_DIR);
        std::fs::create_dir_all(&claims_dir).unwrap();

        let (pure_png, source_card_png) = make_migration_card_pair("Alice", 31);
        let source_sha = sha256_hex(&source_card_png);
        let op_seq = lib
            .with_tx(|tx| {
                enqueue_pending_avatar_write_verified_in_tx(
                    tx,
                    "Alice.png",
                    &pure_png,
                    Some(&source_sha),
                    1_000,
                )
            })
            .unwrap();

        // Simulate crash AFTER restoring `Alice.png` back to the full source card and BEFORE
        // deleting `.claim` + `.meta.json`.
        std::fs::write(chars_dir.join("Alice.png"), &source_card_png).unwrap();
        std::fs::write(claims_dir.join("c1.claim"), &source_card_png).unwrap();
        write_synced_claim_meta_file(
            &claims_dir.join("c1.meta.json"),
            &MigrationAvatarClaimMeta {
                source_file_name: "Alice.png".to_string(),
                canonical_avatar: "Alice.png".to_string(),
                expected_source_sha256: source_sha,
                expected_published_sha256: sha256_hex(&pure_png),
                op_seq,
            },
        )
        .unwrap();

        let published = reconcile_pending_character_avatars_blocking(&lib, &chars_dir, None)
            .expect("P1-1 same-name complete restore must recover cleanly and strip");
        assert_eq!(published, 1);
        assert_eq!(
            std::fs::read(chars_dir.join("Alice.png")).unwrap(),
            pure_png
        );
        assert!(!claims_dir.exists());
        assert!(!lib.with_read(has_pending_character_avatar_ops).unwrap());
    }

    #[test]
    fn recovery_completes_when_case_variant_restore_crashed_before_removing_claim() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let claims_dir = chars_dir.join(MIGRATION_CLAIMS_DIR);
        std::fs::create_dir_all(&claims_dir).unwrap();

        let (pure_png, source_card_png) = make_migration_card_pair("Alice", 41);
        let source_sha = sha256_hex(&source_card_png);
        let op_seq = lib
            .with_tx(|tx| {
                enqueue_pending_avatar_write_verified_in_tx(
                    tx,
                    "Alice.png",
                    &pure_png,
                    Some(&source_sha),
                    1_000,
                )
            })
            .unwrap();

        // Simulate crash AFTER restoring `Alice.PNG` back to the full source card and BEFORE
        // deleting `.claim` + `.meta.json`.
        std::fs::write(chars_dir.join("Alice.PNG"), &source_card_png).unwrap();
        std::fs::write(claims_dir.join("c2.claim"), &source_card_png).unwrap();
        write_synced_claim_meta_file(
            &claims_dir.join("c2.meta.json"),
            &MigrationAvatarClaimMeta {
                source_file_name: "Alice.PNG".to_string(),
                canonical_avatar: "Alice.png".to_string(),
                expected_source_sha256: source_sha,
                expected_published_sha256: sha256_hex(&pure_png),
                op_seq,
            },
        )
        .unwrap();

        let published = reconcile_pending_character_avatars_blocking(&lib, &chars_dir, None)
            .expect("P1-1 case-variant complete restore must recover cleanly and strip");
        assert_eq!(published, 1);
        assert_eq!(
            std::fs::read(chars_dir.join("Alice.png")).unwrap(),
            pure_png
        );
        assert!(
            !list_exact_dir_entry_names_blocking(&chars_dir)
                .unwrap()
                .contains("Alice.PNG")
        );
        assert!(!claims_dir.exists());
        assert!(!lib.with_read(has_pending_character_avatar_ops).unwrap());
    }

    #[test]
    fn recovery_cleans_up_interrupted_publish_copy_prefix_and_zero_byte_target() {
        for partial_len in [0usize, 24usize] {
            let temp = tempfile::tempdir().expect("tempdir");
            let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
            let chars_dir = temp.path().join("default-user").join("characters");
            let claims_dir = chars_dir.join(MIGRATION_CLAIMS_DIR);
            std::fs::create_dir_all(&claims_dir).unwrap();

            let (pure_png, source_card_png) = make_migration_card_pair("Alice", 55);
            let source_sha = sha256_hex(&source_card_png);
            let op_seq = lib
                .with_tx(|tx| {
                    enqueue_pending_avatar_write_verified_in_tx(
                        tx,
                        "Alice.png",
                        &pure_png,
                        Some(&source_sha),
                        1_000,
                    )
                })
                .unwrap();

            std::fs::write(chars_dir.join("Alice.png"), &pure_png[..partial_len]).unwrap();
            std::fs::write(claims_dir.join("c3.claim"), &source_card_png).unwrap();
            write_synced_claim_meta_file(
                &claims_dir.join("c3.meta.json"),
                &MigrationAvatarClaimMeta {
                    source_file_name: "Alice.png".to_string(),
                    canonical_avatar: "Alice.png".to_string(),
                    expected_source_sha256: source_sha,
                    expected_published_sha256: sha256_hex(&pure_png),
                    op_seq,
                },
            )
            .unwrap();
            write_synced_copying_marker(&claims_dir.join("c3.copying"), "publish").unwrap();

            let published = reconcile_pending_character_avatars_blocking(&lib, &chars_dir, None)
                .expect("P1-2 interrupted publish copy must recover and complete strip");
            assert_eq!(published, 1);
            assert_eq!(
                std::fs::read(chars_dir.join("Alice.png")).unwrap(),
                pure_png
            );
            assert!(!claims_dir.exists());
            assert!(!lib.with_read(has_pending_character_avatar_ops).unwrap());
        }
    }

    #[test]
    fn recovery_preserves_external_replacement_even_with_publish_copying_marker() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let claims_dir = chars_dir.join(MIGRATION_CLAIMS_DIR);
        std::fs::create_dir_all(&claims_dir).unwrap();

        let (pure_png, source_card_png) = make_migration_card_pair("Alice", 67);
        // Intentionally shorter than `pure_png` to prove prefix check rejects non-prefix bytes.
        let external_png = make_png(2, 2, 200);
        assert!(external_png.len() < pure_png.len());
        assert!(!pure_png.starts_with(&external_png));

        let source_sha = sha256_hex(&source_card_png);
        let op_seq = lib
            .with_tx(|tx| {
                enqueue_pending_avatar_write_verified_in_tx(
                    tx,
                    "Alice.png",
                    &pure_png,
                    Some(&source_sha),
                    1_000,
                )
            })
            .unwrap();

        std::fs::write(chars_dir.join("Alice.png"), &external_png).unwrap();
        std::fs::write(claims_dir.join("c4.claim"), &source_card_png).unwrap();
        write_synced_claim_meta_file(
            &claims_dir.join("c4.meta.json"),
            &MigrationAvatarClaimMeta {
                source_file_name: "Alice.png".to_string(),
                canonical_avatar: "Alice.png".to_string(),
                expected_source_sha256: source_sha,
                expected_published_sha256: sha256_hex(&pure_png),
                op_seq,
            },
        )
        .unwrap();
        write_synced_copying_marker(&claims_dir.join("c4.copying"), "publish").unwrap();

        let err = reconcile_pending_character_avatars_blocking(&lib, &chars_dir, None)
            .expect_err("external replacement must still surface Conflict");
        assert!(matches!(err, DomainError::Conflict(_)), "{err:?}");
        assert_eq!(
            std::fs::read(chars_dir.join("Alice.png")).unwrap(),
            external_png,
            "external replacement PNG must remain untouched"
        );
        assert_eq!(
            std::fs::read(claims_dir.join("c4.claim")).unwrap(),
            source_card_png
        );
        assert!(claims_dir.join("c4.meta.json").exists());
        assert!(claims_dir.join("c4.copying").exists());
    }

    #[test]
    fn recovery_cleans_up_interrupted_restore_copy_for_case_variant_and_same_name() {
        for source_name in ["Alice.PNG", "Alice.png"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
            let chars_dir = temp.path().join("default-user").join("characters");
            let claims_dir = chars_dir.join(MIGRATION_CLAIMS_DIR);
            std::fs::create_dir_all(&claims_dir).unwrap();

            let (pure_png, source_card_png) = make_migration_card_pair("Alice", 79);
            let source_sha = sha256_hex(&source_card_png);
            let op_seq = lib
                .with_tx(|tx| {
                    enqueue_pending_avatar_write_verified_in_tx(
                        tx,
                        "Alice.png",
                        &pure_png,
                        Some(&source_sha),
                        1_000,
                    )
                })
                .unwrap();

            std::fs::write(chars_dir.join(source_name), &source_card_png[..32]).unwrap();
            std::fs::write(claims_dir.join("c5.claim"), &source_card_png).unwrap();
            write_synced_claim_meta_file(
                &claims_dir.join("c5.meta.json"),
                &MigrationAvatarClaimMeta {
                    source_file_name: source_name.to_string(),
                    canonical_avatar: "Alice.png".to_string(),
                    expected_source_sha256: source_sha,
                    expected_published_sha256: sha256_hex(&pure_png),
                    op_seq,
                },
            )
            .unwrap();
            write_synced_copying_marker(&claims_dir.join("c5.copying"), "restore").unwrap();

            // First verify claim recovery alone restores the full original source and drops claim files.
            recover_interrupted_migration_claims_blocking(&lib, &chars_dir)
                .expect("P1-2 interrupted restore copy must recover full original");
            assert_eq!(
                std::fs::read(chars_dir.join(source_name)).unwrap(),
                source_card_png
            );
            assert!(!claims_dir.exists());

            // Subsequent reconciliation strips the restored original into canonical `Alice.png`.
            let published = reconcile_pending_character_avatars_blocking(&lib, &chars_dir, None)
                .expect("subsequent strip completes cleanly");
            assert_eq!(published, 1);
            assert_eq!(
                std::fs::read(chars_dir.join("Alice.png")).unwrap(),
                pure_png
            );
            assert!(!lib.with_read(has_pending_character_avatar_ops).unwrap());
        }
    }

    #[test]
    fn recovery_completes_external_mismatch_rollback_and_prunes_orphan_copying() {
        for source_name in ["Alice.png", "Alice.PNG"] {
            // Window A (complete mismatch rollback before `.claim` delete) + orphan `.copying`.
            {
                let temp = tempfile::tempdir().expect("tempdir");
                let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
                let chars_dir = temp.path().join("default-user").join("characters");
                let claims_dir = chars_dir.join(MIGRATION_CLAIMS_DIR);
                std::fs::create_dir_all(&claims_dir).unwrap();

                let (pure_png, old_source_png) = make_migration_card_pair("Alice", 81);
                let (_new_pure, newer_external_png) = make_migration_card_pair("AliceNew", 82);
                let old_source_sha = sha256_hex(&old_source_png);
                let op_seq = lib
                    .with_tx(|tx| {
                        enqueue_pending_avatar_write_verified_in_tx(
                            tx,
                            "Alice.png",
                            &pure_png,
                            Some(&old_source_sha),
                            1_000,
                        )
                    })
                    .unwrap();

                // Both disk and `.claim` hold `newer_external_png` (SHA != `old_source_sha`).
                std::fs::write(chars_dir.join(source_name), &newer_external_png).unwrap();
                std::fs::write(claims_dir.join("m1.claim"), &newer_external_png).unwrap();
                write_synced_claim_meta_file(
                    &claims_dir.join("m1.meta.json"),
                    &MigrationAvatarClaimMeta {
                        source_file_name: source_name.to_string(),
                        canonical_avatar: "Alice.png".to_string(),
                        expected_source_sha256: old_source_sha,
                        expected_published_sha256: sha256_hex(&pure_png),
                        op_seq,
                    },
                )
                .unwrap();
                write_synced_copying_marker(&claims_dir.join("orphan.copying"), "restore").unwrap();

                recover_interrupted_migration_claims_blocking(&lib, &chars_dir)
                    .expect("R10-P1 complete mismatch rollback must recover without Conflict");
                assert_eq!(
                    std::fs::read(chars_dir.join(source_name)).unwrap(),
                    newer_external_png
                );
                assert!(
                    !claims_dir.exists(),
                    "orphan .copying and claim artifacts must be pruned cleanly"
                );
            }

            // Window B (Android FUSE truncated rollback of newer external card).
            {
                let temp = tempfile::tempdir().expect("tempdir");
                let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
                let chars_dir = temp.path().join("default-user").join("characters");
                let claims_dir = chars_dir.join(MIGRATION_CLAIMS_DIR);
                std::fs::create_dir_all(&claims_dir).unwrap();

                let (pure_png, old_source_png) = make_migration_card_pair("Alice", 83);
                let (_new_pure, newer_external_png) = make_migration_card_pair("AliceNew2", 84);
                let old_source_sha = sha256_hex(&old_source_png);
                let op_seq = lib
                    .with_tx(|tx| {
                        enqueue_pending_avatar_write_verified_in_tx(
                            tx,
                            "Alice.png",
                            &pure_png,
                            Some(&old_source_sha),
                            1_000,
                        )
                    })
                    .unwrap();

                std::fs::write(chars_dir.join(source_name), &newer_external_png[..24]).unwrap();
                std::fs::write(claims_dir.join("m2.claim"), &newer_external_png).unwrap();
                write_synced_claim_meta_file(
                    &claims_dir.join("m2.meta.json"),
                    &MigrationAvatarClaimMeta {
                        source_file_name: source_name.to_string(),
                        canonical_avatar: "Alice.png".to_string(),
                        expected_source_sha256: old_source_sha,
                        expected_published_sha256: sha256_hex(&pure_png),
                        op_seq,
                    },
                )
                .unwrap();
                write_synced_copying_marker(&claims_dir.join("m2.copying"), "restore").unwrap();

                recover_interrupted_migration_claims_blocking(&lib, &chars_dir)
                    .expect("R10-P1 truncated mismatch rollback must restore full newer card");
                assert_eq!(
                    std::fs::read(chars_dir.join(source_name)).unwrap(),
                    newer_external_png
                );
                assert!(!claims_dir.exists());
            }
        }
    }

    #[test]
    fn outbox_publish_and_crash_recovery_preserve_created_at_ms_mtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        std::fs::create_dir_all(&chars_dir).unwrap();

        // 1. Staged publish path preserves exact `created_at_ms`
        let staged_mtime_ms: i64 = 1_600_111_222_333;
        let png_staged = make_png(8, 8, 17);
        let op_seq = lib
            .with_tx(|tx| {
                enqueue_pending_avatar_write_in_tx(
                    tx,
                    "StagedHero.png",
                    &png_staged,
                    staged_mtime_ms,
                )
            })
            .unwrap();
        let staged_path =
            stage_avatar_temp_file_blocking(&chars_dir, "StagedHero.png", &png_staged).unwrap();
        let staged = StagedAvatarFile {
            avatar: "StagedHero.png".to_owned(),
            op_seq,
            path: staged_path,
        };
        let published =
            reconcile_pending_character_avatars_blocking(&lib, &chars_dir, Some(&staged))
                .expect("staged publish succeeds");
        assert_eq!(published, 1);
        let staged_disk_mtime = std::fs::metadata(chars_dir.join("StagedHero.png"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert_eq!(
            staged_disk_mtime, staged_mtime_ms,
            "staged outbox publish MUST preserve exact created_at_ms as disk mtime"
        );

        // 2. Unstaged crash-recovery replay path preserves exact `created_at_ms`
        let replay_mtime_ms: i64 = 1_600_444_555_666;
        let png_replay = make_png(8, 8, 29);
        lib.with_tx(|tx| {
            let _ = enqueue_pending_avatar_write_in_tx(
                tx,
                "ReplayHero.png",
                &png_replay,
                replay_mtime_ms,
            )?;
            Ok(())
        })
        .unwrap();
        let replayed = reconcile_pending_character_avatars_blocking(&lib, &chars_dir, None)
            .expect("crash-recovery replay succeeds");
        assert_eq!(replayed, 1);
        let replay_disk_mtime = std::fs::metadata(chars_dir.join("ReplayHero.png"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert_eq!(
            replay_disk_mtime, replay_mtime_ms,
            "crash-recovery outbox replay MUST preserve exact created_at_ms as disk mtime"
        );
    }
}
