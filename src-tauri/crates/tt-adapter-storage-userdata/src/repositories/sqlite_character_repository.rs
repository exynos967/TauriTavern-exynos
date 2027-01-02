use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde_json::Value;
use tokio::fs;
use tokio::sync::{Mutex, OwnedMutexGuard};

#[cfg(test)]
use crate::png_card_metadata::read_character_data_from_png;
use crate::png_card_metadata::{
    CharacterPngReadOutcome, is_png_bytes, read_character_data_from_png_classified,
    read_character_data_from_png_file, strip_character_data_from_png,
    strip_character_data_from_png_file, write_character_data_to_png,
    write_character_data_to_png_writer,
};
use crate::repositories::character_avatar_outbox::{
    StagedAvatarFile, avatar_stem, canonical_character_avatar, enqueue_pending_avatar_delete_in_tx,
    enqueue_pending_avatar_write_in_tx, enqueue_pending_avatar_write_verified_in_tx,
    ensure_no_pending_character_avatars_in_conn, has_pending_character_avatar_op_for,
    has_pending_character_avatar_ops, list_character_png_files_ci_blocking,
    next_character_revision_in_tx, raise_character_revision_watermark_in_tx,
    read_consistent_character_snapshot_async, reconcile_pending_character_avatars_async,
    stage_avatar_temp_file_async, with_consistent_character_avatars_blocking,
};
use crate::repositories::character_card_codec::{
    CharacterImportMode, ImportedCharacterCard, PLACEHOLDER_AVATAR_PNG, decode_character,
    file_ctime_millis, file_modified_millis, normalize_character_file_stem,
    normalize_preserved_file_stem, parse_imported_character_json, prepare_imported_card,
    prepare_imported_character_for_storage, resolve_import_base_stem,
};
use crate::repositories::character_card_files::{
    CardFiles, PreparedCharxAssets, delete_card_files, read_charx_card_json, stage_charx_assets,
    stored_card_files,
};
use crate::zipkit::{MediaArchive, run_blocking};
use tt_adapter_storage_core::chat_directory_identity::sanitize_chat_dir_key;
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{
    Connection, Transaction, TransactionBehavior, params,
};
use tt_adapter_storage_core::sqlite::{
    SqliteLibrary, exec, map_sqlite_error, now_epoch_ms, query_optional, query_vec,
};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_contracts::observability::USER_VISIBLE_ERROR;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::character::Character;
use tt_ports::avatar_images::{AvatarImageProcessor, ImageCrop};
use tt_ports::data_archive::StructuredExportSink;
use tt_ports::repositories::character_repository::{
    CHARACTER_CREATE_WARNING_AVATAR_IMPORT_FAILED, CharacterChat, CharacterCreateResult,
    CharacterCreateWarning, CharacterExportSnapshot, CharacterRepository, StoredCharacter,
};

/// `schema_meta` flag recording that legacy disk PNG character metadata (and any pre-v9
/// replace quarantine markers) have been reconciled into SQLite sole truth.
pub const META_CHARACTERS_SQLITE_TRUTH_MIGRATED: &str = "characters_sqlite_truth_migrated_v9";

struct CreateAvatarCarrier {
    image_data: Vec<u8>,
    can_fallback_to_default: bool,
    warnings: Vec<CharacterCreateWarning>,
}

pub(crate) struct CharacterDbRow {
    pub(crate) avatar: String,
    pub(crate) name: String,
    pub(crate) chat_stem: Option<String>,
    pub(crate) shallow_json: String,
    pub(crate) full_card_json: String,
    pub(crate) png_size: i64,
    pub(crate) png_mtime_ms: i64,
    pub(crate) png_ctime_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CharacterWriteMode {
    /// Updating card JSON/avatar for an already-existing character.
    UpdateExisting,
    /// Creating a brand-new character (`import_character` New, `create_with_avatar`, `duplicate`):
    /// atomically verifies inside SQLite Immediate tx that no prior character row occupies `stem`.
    NewAsset,
    /// Replacing an existing character: atomically verifies target exists and upserts the row
    /// in one Immediate tx.
    Replace,
}

fn avatar_import_warning(message: impl Into<String>) -> CharacterCreateWarning {
    CharacterCreateWarning {
        code: CHARACTER_CREATE_WARNING_AVATAR_IMPORT_FAILED.to_string(),
        message: message.into(),
    }
}

/// Cheaply estimates total pure-avatar PNG bytes across all SQLite character rows
/// via the covering `idx_characters_sync_meta` index without reading disk files or
/// `full_card_json` overflow pages.
pub fn estimate_character_structured_bytes(library: &SqliteLibrary) -> Result<u64, DomainError> {
    library.with_read(|conn| {
        let total: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(CASE WHEN png_size > 0 THEN png_size ELSE 0 END), 0) FROM characters",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Estimate export character bytes", e))?;
        Ok(total.max(0) as u64)
    })
}

/// Streams all authoritative SQLite character rows as SillyTavern-compatible PNG cards
/// (`characters/<stem>.png` with `chara` and `ccv3` `tEXt` chunks) directly into `sink`.
///
/// Reconciles any durable pending avatar publishes first and fails closed if any remain
/// unpublished so backup archives never combine new metadata with stale disk avatars.
pub fn export_character_structured_files(
    library: &SqliteLibrary,
    characters_dir: &Path,
    sink: &mut dyn StructuredExportSink,
) -> Result<(), DomainError> {
    sink.ensure_not_cancelled()?;
    with_consistent_character_avatars_blocking(library, characters_dir, None, || {
        sink.ensure_not_cancelled()?;
        library.with_read(|conn| {
            ensure_no_pending_character_avatars_in_conn(conn, None)?;
            let mut stmt = conn
                .prepare("SELECT avatar, full_card_json FROM characters ORDER BY avatar ASC")
                .map_err(|e| map_sqlite_error("Prepare export character rows", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export character rows", e))?;
            let mut seen_paths = BTreeSet::<String>::new();

            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export character row", e))?
            {
                sink.ensure_not_cancelled()?;
                let avatar: String = row
                    .get(0)
                    .map_err(|e| map_sqlite_error("Read export character row", e))?;
                let stem = avatar_stem(&avatar);
                if stem.is_empty() || !validate_path_segment(stem) {
                    tracing::warn!(
                        avatar = %avatar,
                        "Skipping character with invalid avatar stem during user backup export"
                    );
                    continue;
                }
                let rel_path = format!("characters/{stem}.png");
                if !seen_paths.insert(rel_path.clone()) {
                    return Err(DomainError::Conflict(format!(
                        "Duplicate case-variant character rows map to `{rel_path}` during backup export"
                    )));
                }
                let full_card_json = row
                    .get_ref(1)
                    .and_then(|val| {
                        val.as_str()
                            .map_err(tt_adapter_storage_core::sqlite::rusqlite::Error::from)
                    })
                    .map_err(|e| map_sqlite_error("Read export character row", e))?;

                sink.write_entry_with(&rel_path, &mut |writer| {
                    stream_character_png_to_writer_blocking(
                        characters_dir,
                        stem,
                        full_card_json,
                        writer,
                    )
                })?;
            }
            Ok(())
        })
    })
}

fn open_character_avatar_source_blocking(
    characters_dir: &Path,
    stem: &str,
) -> Result<Option<std::fs::File>, DomainError> {
    let disk_path = characters_dir.join(format!("{stem}.png"));
    match std::fs::File::open(&disk_path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to read character avatar PNG {}: {error}",
            disk_path.display()
        ))),
    }
}

fn stream_character_png_to_writer_blocking(
    characters_dir: &Path,
    stem: &str,
    full_card_json: &str,
    output: &mut dyn std::io::Write,
) -> Result<(), DomainError> {
    match open_character_avatar_source_blocking(characters_dir, stem)? {
        Some(file) => write_character_data_to_png_writer(file, full_card_json, output),
        None => write_character_data_to_png_writer(
            std::io::Cursor::new(PLACEHOLDER_AVATAR_PNG),
            full_card_json,
            output,
        ),
    }
}

const MAX_CHARACTER_CACHE_ENTRIES: usize = 8;

/// SQLite-authoritative character repository.
///
/// SQLite `characters` is the sole source of truth for character metadata and existence.
/// Physical PNG files under `default-user/characters/<stem>.png` store ONLY pure avatar images
/// (zero `chara`/`ccv3` chunks) so native `<img src="/characters/...">` requests stay zero-copy
/// while metadata edits, reads, lists, and replacements perform zero disk PNG metadata re-encoding.
pub struct SqliteCharacterRepository {
    library: Arc<SqliteLibrary>,
    #[cfg(test)]
    pub(super) before_rename_sql_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(super) after_duplicate_snapshot_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(super) before_import_sql_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    characters_dir: PathBuf,
    user_images_dir: PathBuf,
    default_avatar_path: PathBuf,
    avatar_images: Arc<dyn AvatarImageProcessor>,
    migrated_checked: AtomicBool,
    migration_gate: Mutex<()>,
    /// Per-stem async mutex serializing mutations and reads on the same canonical character stem.
    stem_locks: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// Bounded read cache keyed by `SqliteLibrary::mutation_epoch()` so repeated reads of heavy
    /// cards within the same request/compile share the decoded `Arc<Character>` while strictly
    /// invalidating after any SQLite write or reopen.
    character_cache: std::sync::Mutex<(u64, HashMap<String, Arc<Character>>)>,
}

impl SqliteCharacterRepository {
    pub fn new(
        library: Arc<SqliteLibrary>,
        characters_dir: PathBuf,
        user_images_dir: PathBuf,
        default_avatar_path: PathBuf,
        avatar_images: Arc<dyn AvatarImageProcessor>,
    ) -> Self {
        Self {
            library,
            #[cfg(test)]
            before_rename_sql_hook: None,
            #[cfg(test)]
            after_duplicate_snapshot_hook: None,
            #[cfg(test)]
            before_import_sql_hook: None,
            characters_dir,
            user_images_dir,
            default_avatar_path,
            avatar_images,
            migrated_checked: AtomicBool::new(false),
            migration_gate: Mutex::new(()),
            stem_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            character_cache: std::sync::Mutex::new((0, HashMap::new())),
        }
    }

    fn cached_character(&self, epoch: u64, name: &str) -> Option<Arc<Character>> {
        let mut guard = self
            .character_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.0 == epoch {
            guard.1.get(name).map(Arc::clone)
        } else if guard.0 < epoch {
            // Release stale cards immediately once a newer SQLite epoch is observed.
            guard.1.clear();
            guard.0 = epoch;
            None
        } else {
            None
        }
    }

    fn store_cached_character(&self, epoch: u64, name: &str, character: &Arc<Character>) {
        let mut guard = self
            .character_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.0 > epoch || self.library.mutation_epoch() != epoch {
            return;
        }
        if guard.0 < epoch {
            guard.0 = epoch;
            guard.1.clear();
        } else if guard.1.len() >= MAX_CHARACTER_CACHE_ENTRIES && !guard.1.contains_key(name) {
            guard.1.clear();
        }
        guard.1.insert(name.to_owned(), Arc::clone(character));
    }

    fn canonical_lock_key(stem: &str) -> String {
        stem.trim().to_string()
    }

    async fn lock_stem(&self, stem: &str) -> OwnedMutexGuard<()> {
        let key = Self::canonical_lock_key(stem);
        let mutex = {
            let mut map = self
                .stem_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
        };
        mutex.lock_owned().await
    }

    async fn lock_stems_ordered(
        &self,
        a: &str,
        b: &str,
    ) -> (OwnedMutexGuard<()>, Option<OwnedMutexGuard<()>>) {
        let key_a = Self::canonical_lock_key(a);
        let key_b = Self::canonical_lock_key(b);
        if key_a == key_b {
            return (self.lock_stem(&key_a).await, None);
        }
        let (first, second) = if key_a < key_b {
            (key_a, key_b)
        } else {
            (key_b, key_a)
        };
        let g1 = self.lock_stem(&first).await;
        let g2 = self.lock_stem(&second).await;
        (g1, Some(g2))
    }

    /// One-time idempotent v8 -> v9 migration reconciling any legacy pre-v9 replace quarantine
    /// markers and importing any legacy disk PNG character metadata into SQLite sole truth.
    ///
    /// Once completed, steady-state reads hit the `AtomicBool` fast path with ZERO extra SQLite
    /// queries and ZERO disk syscalls.
    pub async fn migrate_legacy_disk_characters(&self) -> Result<usize, DomainError> {
        if self.migrated_checked.load(Ordering::Acquire) {
            return Ok(0);
        }
        let _gate = self.migration_gate.lock().await;
        if self.migrated_checked.load(Ordering::Acquire) {
            return Ok(0);
        }

        let already_migrated: bool = self
            .library
            .read_async(|conn| {
                let flag: Option<String> = query_optional(
                    conn,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_CHARACTERS_SQLITE_TRUTH_MIGRATED],
                    |r| r.get(0),
                    "Check character SQLite truth migration flag",
                )?;
                Ok(flag.as_deref() == Some("1"))
            })
            .await?;
        if already_migrated {
            // Even after v9 migration has completed, always replay any durable pending
            // character avatar operations left behind by a prior crash or disk failure
            // before marking this repository instance ready.
            reconcile_pending_character_avatars_async(&self.library, &self.characters_dir, None)
                .await?;
            self.migrated_checked.store(true, Ordering::Release);
            return Ok(0);
        }

        // 0. Before re-scanning disk on a fresh or retried v9 migration, recover any interrupted
        //    migration claims and drain any non-conflicted pending ops queued by an earlier run.
        reconcile_pending_character_avatars_async(&self.library, &self.characters_dir, None)
            .await?;

        // 1. Scan `self.characters_dir/*.png` (ASCII case-insensitive, rejecting case collisions)
        //    ONCE: import unindexed/modified legacy SillyTavern PNG cards into SQLite, strip
        //    embedded `chara`/`ccv3` chunks to pure avatar PNGs (P2-01), normalize non-lowercase
        //    extensions to `.png` (P2-02), and NEVER swallow real filesystem I/O errors (P1-05).
        struct PendingLegacyCharacter {
            stem: String,
            canonical_avatar: String,
            decoded: Character,
            card_json: String,
            pure_avatar: Vec<u8>,
            source_sha256: String,
            png_mtime_ms: i64,
            png_ctime_ms: i64,
            needs_card_upsert: bool,
        }
        let mut pending_upserts = Vec::<PendingLegacyCharacter>::new();
        let mut pending_pure_avatar_renames = Vec::<(String, Vec<u8>, String)>::new();
        // Explicitly distinguish `NotFound` from permission/IO errors on `characters_dir`
        // so directory-level I/O failures NEVER silently skip migration and commit the
        // completion marker (R2-P1-05 Branch A).
        let characters_dir_exists = match fs::metadata(&self.characters_dir).await {
            Ok(meta) if meta.is_dir() => true,
            Ok(_) => {
                return Err(DomainError::InternalError(format!(
                    "Characters path '{}' exists but is not a directory",
                    self.characters_dir.display()
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to inspect characters directory '{}': {error}",
                    self.characters_dir.display()
                )));
            }
        };
        if characters_dir_exists {
            let existing_rows: HashMap<String, (i64, i64, String)> = self
                .library
                .read_async(|conn| {
                    Ok(query_vec(
                        conn,
                        "SELECT avatar, png_size, png_mtime_ms, full_card_json FROM characters",
                        [],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                (
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                    r.get::<_, String>(3)?,
                                ),
                            ))
                        },
                        [
                            "Prepare existing character rows for v9 migration",
                            "Query existing character rows for v9 migration",
                            "Read existing character row for v9 migration",
                        ],
                    )?
                    .into_iter()
                    .collect())
                })
                .await?;

            let chars_dir_for_list = self.characters_dir.clone();
            let png_entries = tokio::task::spawn_blocking(move || {
                list_character_png_files_ci_blocking(&chars_dir_for_list)
            })
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Character migration scan task failed: {error}"))
            })??;

            for (stem, path) in png_entries {
                let canonical_avatar = canonical_character_avatar(&stem);
                let disk_file_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&canonical_avatar);
                let (png_size, png_mtime_ms, png_ctime_ms) = match Self::stat_png(&path).await {
                    Ok(stat) => stat,
                    Err(DomainError::NotFound(_)) => continue,
                    Err(error) => return Err(error),
                };

                // R3-P1-03: Read the PNG file ONCE into a single in-memory snapshot and derive
                // classification, card JSON, stripped pure avatar, AND `source_sha256` strictly
                // from that same byte buffer so a concurrent replacement between two reads can
                // NEVER strip an unmigrated newer card.
                let raw_bytes = match fs::read(&path).await {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(DomainError::InternalError(format!(
                            "Failed to read character PNG {} during v9 migration: {error}",
                            path.display()
                        )));
                    }
                };
                let source_sha256 = sha256_hex(&raw_bytes);

                match read_character_data_from_png_classified(&raw_bytes) {
                    CharacterPngReadOutcome::PureAvatar => {
                        if disk_file_name != canonical_avatar
                            && (existing_rows.contains_key(disk_file_name)
                                || existing_rows.contains_key(&canonical_avatar))
                        {
                            pending_pure_avatar_renames.push((
                                canonical_avatar,
                                raw_bytes,
                                source_sha256,
                            ));
                        }
                    }
                    CharacterPngReadOutcome::CorruptCard(reason) => {
                        tracing::warn!(
                            path = %path.display(),
                            "Skipped corrupt character PNG during v9 migration (retained untouched on disk): {reason}"
                        );
                    }
                    CharacterPngReadOutcome::CardJson(card_json) => {
                        let decoded = match decode_character(&card_json) {
                            Ok(decoded) => decoded,
                            Err(DomainError::InvalidData(reason)) => {
                                tracing::warn!(
                                    path = %path.display(),
                                    "Skipped character PNG with malformed card JSON during v9 migration: {reason}"
                                );
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                        // R2-P1-05 Branch B: Never rely solely on `(png_size, png_mtime_ms)`
                        // to strip a disk card without proving content equivalence against SQLite.
                        let existing_row = existing_rows
                            .get(disk_file_name)
                            .or_else(|| existing_rows.get(&canonical_avatar));
                        let needs_card_upsert = match existing_row {
                            None => true,
                            Some((_, _, existing_json)) if existing_json == &card_json => false,
                            Some((existing_size, existing_mtime, _))
                                if *existing_size != png_size
                                    || *existing_mtime != png_mtime_ms =>
                            {
                                true
                            }
                            Some(_) => {
                                tracing::warn!(
                                    path = %path.display(),
                                    avatar = %canonical_avatar,
                                    "Retaining original character PNG untouched during v9 migration: disk card JSON differs from SQLite despite matching file size and mtime"
                                );
                                continue;
                            }
                        };
                        let pure_avatar = match strip_character_data_from_png(&raw_bytes) {
                            Ok(stripped) => stripped,
                            Err(DomainError::InvalidData(reason)) => {
                                tracing::warn!(
                                    path = %path.display(),
                                    "Skipped corrupt character PNG during pure-avatar strip: {reason}"
                                );
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                        pending_upserts.push(PendingLegacyCharacter {
                            stem,
                            canonical_avatar,
                            decoded,
                            card_json,
                            pure_avatar,
                            source_sha256,
                            png_mtime_ms,
                            png_ctime_ms,
                            needs_card_upsert,
                        });
                    }
                }
            }
        }

        // 3. Commit normalized canonical `.png` keys, imported legacy rows, durable pure-avatar
        //    strip outbox entries, and `META_CHARACTERS_SQLITE_TRUTH_MIGRATED = "1"` atomically.
        let newly_upserted = self
            .library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| {
                        map_sqlite_error("Begin character SQLite truth migration tx", e)
                    })?;
                let flag: Option<String> = query_optional(
                    &tx,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_CHARACTERS_SQLITE_TRUTH_MIGRATED],
                    |r| r.get(0),
                    "Re-check character SQLite truth migration flag",
                )?;
                if flag.as_deref() == Some("1") {
                    tx.commit().map_err(|e| {
                        map_sqlite_error("Commit already-migrated character truth check", e)
                    })?;
                    return Ok(0usize);
                }

                // Normalize any pre-existing non-lowercase extension rows (e.g. `Alice.PNG` ->
                // `Alice.png`), rejecting collisions instead of silently overwriting (P2-02).
                let non_canonical_rows: Vec<(String, String, i64, i64, i64)> = query_vec(
                    &tx,
                    "SELECT avatar, full_card_json, png_size, png_mtime_ms, png_ctime_ms
                     FROM characters
                     WHERE avatar NOT GLOB '*.png'
                     ORDER BY avatar ASC",
                    [],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                        ))
                    },
                    [
                        "Prepare non-canonical character avatars query",
                        "Query non-canonical character avatars",
                        "Read non-canonical character avatar",
                    ],
                )?;
                let chat_stats = Self::query_all_chat_stats(&tx)?;
                let now = now_epoch_ms();
                for (old_avatar, full_card_json, png_size, png_mtime_ms, png_ctime_ms) in
                    non_canonical_rows
                {
                    let stem = avatar_stem(&old_avatar).to_owned();
                    let canonical = canonical_character_avatar(&stem);
                    if canonical == old_avatar {
                        continue;
                    }
                    let collision: Option<i64> = query_optional(
                        &tx,
                        "SELECT 1 FROM characters WHERE avatar = ?1 LIMIT 1",
                        [&canonical],
                        |r| r.get(0),
                        "Check canonical avatar collision during v9 migration",
                    )?;
                    if collision.is_some() {
                        return Err(DomainError::Conflict(format!(
                            "Cannot normalize character avatar `{old_avatar}` to `{canonical}`: canonical row already exists"
                        )));
                    }
                    let decoded = decode_character(&full_card_json)?;
                    let owner_key = Self::owner_key(&stem);
                    let (chat_size, date_last_chat) =
                        chat_stats.get(&owner_key).copied().unwrap_or((0, 0));
                    let character = Self::apply_file_and_chat_facts(
                        decoded,
                        &stem,
                        &canonical,
                        png_ctime_ms,
                        png_mtime_ms,
                        chat_size,
                        date_last_chat,
                    );
                    let db_row = Self::build_db_row(
                        &character,
                        &full_card_json,
                        &canonical,
                        png_size,
                        png_mtime_ms,
                        png_ctime_ms,
                    )?;
                    tx.execute("DELETE FROM characters WHERE avatar = ?1", [&old_avatar])
                        .map_err(|e| {
                            map_sqlite_error("Delete non-canonical character avatar row", e)
                        })?;
                    Self::upsert_row_in_conn(&tx, &db_row)?;
                }

                let mut count = 0usize;
                for item in pending_upserts {
                    let pure_size = item.pure_avatar.len() as i64;
                    if item.needs_card_upsert {
                        let owner_key = Self::owner_key(&item.stem);
                        let (chat_size, date_last_chat) =
                            chat_stats.get(&owner_key).copied().unwrap_or((0, 0));
                        let character = Self::apply_file_and_chat_facts(
                            item.decoded,
                            &item.stem,
                            &item.canonical_avatar,
                            item.png_ctime_ms,
                            item.png_mtime_ms,
                            chat_size,
                            date_last_chat,
                        );
                        let db_row = Self::build_db_row(
                            &character,
                            &item.card_json,
                            &item.canonical_avatar,
                            pure_size,
                            item.png_mtime_ms,
                            item.png_ctime_ms,
                        )?;
                        Self::upsert_row_in_conn(&tx, &db_row)?;
                        count += 1;
                    } else {
                        // Row already matches SQLite metadata; update `png_size` and bump internal
                        // `revision` to reflect the stripped pure-avatar PNG queued for disk.
                        let existing_revision: i64 = query_optional(
                            &tx,
                            "SELECT revision FROM characters WHERE avatar = ?1",
                            [&item.canonical_avatar],
                            |r| r.get(0),
                            "Read existing character revision during v9 migration",
                        )?
                        .unwrap_or(1);
                        let next_revision = next_character_revision_in_tx(&tx, existing_revision)?;
                        exec(
                            &tx,
                            "UPDATE characters SET png_size = ?1, revision = ?2 WHERE avatar = ?3",
                            params![pure_size, next_revision, &item.canonical_avatar],
                            "Update png_size and revision for stripped pure avatar during v9 migration",
                        )?;
                    }
                    let _ = enqueue_pending_avatar_write_verified_in_tx(
                        &tx,
                        &item.canonical_avatar,
                        &item.pure_avatar,
                        Some(&item.source_sha256),
                        now,
                    )?;
                }

                for (canonical_avatar, pure_bytes, source_sha256) in pending_pure_avatar_renames {
                    let _ = enqueue_pending_avatar_write_verified_in_tx(
                        &tx,
                        &canonical_avatar,
                        &pure_bytes,
                        Some(&source_sha256),
                        now,
                    )?;
                }

                // Clean up any obsolete pre-v9 `character_replace_in_progress:%` markers left
                // in `schema_meta` after importing disk PNGs.
                tx.execute(
                    "DELETE FROM schema_meta WHERE key LIKE 'character_replace_in_progress:%'",
                    [],
                )
                .map_err(|e| {
                    map_sqlite_error("Clear obsolete character replace quarantine markers", e)
                })?;

                // R4-P1-04: Do NOT commit `META_CHARACTERS_SQLITE_TRUTH_MIGRATED = '1'` before
                // step 4 completes pure-avatar stripping! If an external file replacement causes a
                // `Conflict`, leaving the migration flag unset guarantees the next startup/retry
                // re-scans and imports the newer unmigrated card instead of silently skipping it.
                tx.commit().map_err(|e| {
                    map_sqlite_error("Commit character SQLite truth migration tx", e)
                })?;
                Ok(count)
            })
            .await?;

        // 4. Atomically claim, verify, and publish stripped pure-avatar PNGs (and canonical
        //    lowercase `.png` filenames) to disk without overwriting concurrent newer files.
        reconcile_pending_character_avatars_async(&self.library, &self.characters_dir, None)
            .await?;

        // 5. Commit the migration completion flag ONLY after all queued migration strips succeeded
        //    with zero conflicts and zero pending avatar ops remaining.
        self.library
            .tx_async(|tx| {
                if !has_pending_character_avatar_ops(tx)? {
                    tx.execute(
                        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, '1')",
                        [META_CHARACTERS_SQLITE_TRUTH_MIGRATED],
                    )
                    .map_err(|e| {
                        map_sqlite_error("Record character SQLite truth migration flag", e)
                    })?;
                }
                Ok(())
            })
            .await?;

        self.migrated_checked.store(true, Ordering::Release);
        Ok(newly_upserted)
    }

    async fn ensure_migrated_if_needed(&self) -> Result<(), DomainError> {
        if self.migrated_checked.load(Ordering::Acquire) {
            return Ok(());
        }
        let _ = self.migrate_legacy_disk_characters().await?;
        Ok(())
    }

    async fn reconcile_pending_avatars_with_staged(
        &self,
        staged_file: Option<StagedAvatarFile>,
    ) -> Result<usize, DomainError> {
        match reconcile_pending_character_avatars_async(
            &self.library,
            &self.characters_dir,
            staged_file,
        )
        .await
        {
            Ok(count) => Ok(count),
            Err(error) => {
                // Force subsequent operations (even within the same process once disk recovers)
                // to replay remaining `pending_character_avatar_ops` before serving normal paths.
                self.migrated_checked.store(false, Ordering::Release);
                Err(error)
            }
        }
    }

    /// Checks whether `stem` (or its trimmed canonical form) already has a character row in SQLite.
    fn is_stem_occupied_in_conn(conn: &Connection, stem: &str) -> Result<bool, DomainError> {
        let trimmed = stem.trim();
        let avatar = format!("{stem}.png");
        let canonical_avatar = format!("{trimmed}.png");
        let row_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM characters WHERE avatar = ?1 OR avatar = ?2",
                params![&avatar, &canonical_avatar],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Check character row existence", e))?;
        Ok(row_count > 0)
    }

    async fn is_stem_occupied_in_db(&self, stem: &str) -> Result<bool, DomainError> {
        let stem_owned = stem.to_owned();
        self.library
            .read_async(move |conn| Self::is_stem_occupied_in_conn(conn, &stem_owned))
            .await
    }

    async fn character_exists_in_db(&self, stem: &str) -> Result<bool, DomainError> {
        let avatar = format!("{stem}.png");
        self.library
            .read_async(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM characters WHERE avatar = ?1)",
                    [&avatar],
                    |r| Ok(r.get::<_, i64>(0)? != 0),
                )
                .map_err(|e| map_sqlite_error("Check character existence", e))
            })
            .await
    }

    fn get_character_path(&self, stem: &str) -> Result<PathBuf, DomainError> {
        if stem.is_empty()
            || stem.contains('/')
            || stem.contains('\\')
            || stem.contains('\0')
            || stem.chars().any(char::is_control)
            || !validate_path_segment(stem)
        {
            return Err(DomainError::InvalidData(format!(
                "Invalid character storage identifier: `{stem}`"
            )));
        }
        let file_name = format!("{stem}.png");
        let mut comps = Path::new(&file_name).components();
        match (comps.next(), comps.next()) {
            (Some(std::path::Component::Normal(_)), None) => {}
            _ => {
                return Err(DomainError::InvalidData(format!(
                    "Character storage filename escapes directory boundary: `{stem}`"
                )));
            }
        }
        let path = self.characters_dir.join(&file_name);
        if path.parent() != Some(self.characters_dir.as_path()) {
            return Err(DomainError::InvalidData(format!(
                "Character path escaped characters directory: `{stem}`"
            )));
        }
        Ok(path)
    }

    fn owner_key(stem: &str) -> String {
        sanitize_chat_dir_key(stem, "character")
    }

    async fn ensure_directory_exists(&self) -> Result<(), DomainError> {
        if !self.characters_dir.exists() {
            fs::create_dir_all(&self.characters_dir)
                .await
                .map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to create characters directory: {e}"
                    ))
                })?;
        }
        Ok(())
    }

    async fn read_default_avatar(&self) -> Result<Vec<u8>, DomainError> {
        match fs::read(&self.default_avatar_path).await {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Ok(PLACEHOLDER_AVATAR_PNG.to_vec())
            }
            Err(error) => Err(DomainError::InternalError(format!(
                "Failed to read default avatar: {error}"
            ))),
        }
    }

    async fn stat_png(path: &Path) -> Result<(i64, i64, i64), DomainError> {
        let metadata = fs::metadata(path).await.map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                DomainError::NotFound(format!("Character not found: {}", path.display()))
            } else {
                DomainError::InternalError(format!("Failed to read file metadata: {e}"))
            }
        })?;
        let png_size = metadata.len() as i64;
        let png_mtime_ms = file_modified_millis(&metadata);
        let png_ctime_ms = file_ctime_millis(&metadata)
            .or_else(|| (png_mtime_ms > 0).then_some(png_mtime_ms))
            .unwrap_or(0);
        Ok((png_size, png_mtime_ms, png_ctime_ms))
    }

    fn apply_file_and_chat_facts(
        mut character: Character,
        stem: &str,
        avatar: &str,
        png_ctime_ms: i64,
        png_mtime_ms: i64,
        chat_size: u64,
        date_last_chat: i64,
    ) -> Character {
        let date_added = if png_ctime_ms > 0 {
            png_ctime_ms
        } else {
            png_mtime_ms
        };
        if date_added > 0 {
            character.date_added = date_added;
        }
        character.avatar = avatar.to_owned();
        character.file_name = Some(stem.to_owned());
        character.chat_size = chat_size;
        character.date_last_chat = date_last_chat;
        character
    }

    pub(crate) fn build_db_row(
        character: &Character,
        card_json: &str,
        avatar: &str,
        png_size: i64,
        png_mtime_ms: i64,
        png_ctime_ms: i64,
    ) -> Result<CharacterDbRow, DomainError> {
        let shallow = character.clone().into_shallow();
        let shallow_json = serde_json::to_string(&shallow).map_err(|e| {
            DomainError::InternalError(format!("Failed to serialize shallow character: {e}"))
        })?;
        Ok(CharacterDbRow {
            avatar: avatar.to_owned(),
            name: character.name.clone(),
            chat_stem: (!character.chat.is_empty()).then(|| character.chat.clone()),
            shallow_json,
            full_card_json: card_json.to_owned(),
            png_size,
            png_mtime_ms,
            png_ctime_ms,
        })
    }

    pub(crate) fn upsert_row_in_conn(
        tx: &Transaction<'_>,
        row: &CharacterDbRow,
    ) -> Result<(), DomainError> {
        let now = now_epoch_ms();
        let existing_revision: i64 = query_optional(
            tx,
            "SELECT revision FROM characters WHERE avatar = ?1",
            [&row.avatar],
            |r| r.get(0),
            "Read existing character revision before upsert",
        )?
        .unwrap_or(1);
        let next_revision = next_character_revision_in_tx(tx, existing_revision)?;
        exec(
            tx,
            "INSERT OR REPLACE INTO characters (
                avatar, name, chat_stem, shallow_json, full_card_json,
                png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.avatar,
                row.name,
                row.chat_stem,
                row.shallow_json,
                row.full_card_json,
                row.png_size,
                row.png_mtime_ms,
                row.png_ctime_ms,
                now,
                next_revision,
            ],
            "Upsert character row",
        )?;
        Ok(())
    }

    fn query_owner_chat_stats(
        conn: &Connection,
        owner_key: &str,
    ) -> Result<(u64, i64), DomainError> {
        conn.query_row(
            "SELECT COALESCE(SUM(byte_size), 0), COALESCE(MAX(last_message_epoch_ms), 0)
             FROM chats
             WHERE kind = 'character' AND owner_key = ?1",
            [owner_key],
            |r| Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get::<_, i64>(1)?)),
        )
        .map_err(|e| map_sqlite_error("Query character chat stats", e))
    }

    fn query_all_chat_stats(conn: &Connection) -> Result<HashMap<String, (u64, i64)>, DomainError> {
        Ok(query_vec(
            conn,
            "SELECT owner_key, COALESCE(SUM(byte_size), 0), COALESCE(MAX(last_message_epoch_ms), 0)
             FROM chats
             WHERE kind = 'character'
             GROUP BY owner_key",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, i64>(1)?.max(0) as u64, r.get::<_, i64>(2)?),
                ))
            },
            [
                "Prepare all character chat stats",
                "Query all character chat stats",
                "Read character chat stat row",
            ],
        )?
        .into_iter()
        .collect())
    }

    async fn commit_character_row_in_sqlite(
        &self,
        stem: &str,
        decoded: Character,
        card_json: String,
        png_size_override: Option<i64>,
        pending_avatar_write: Option<Vec<u8>>,
        write_mode: CharacterWriteMode,
    ) -> Result<(StoredCharacter, Option<i64>), DomainError> {
        let stem_owned = stem.to_owned();
        let avatar = canonical_character_avatar(stem);
        let owner_key = Self::owner_key(stem);

        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin character write tx", e))?;
                let now = now_epoch_ms();
                let (chat_size, date_last_chat) = Self::query_owner_chat_stats(&tx, &owner_key)?;

                let (png_size, png_ctime_ms) = match write_mode {
                    CharacterWriteMode::UpdateExisting => {
                        let existing: Option<(i64, i64)> = query_optional(
                            &tx,
                            "SELECT png_size, png_ctime_ms FROM characters WHERE avatar = ?1",
                            [&avatar],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                            "Load existing character timestamps for update",
                        )?;
                        let Some((existing_size, existing_ctime)) = existing else {
                            return Err(DomainError::NotFound(format!(
                                "Character not found: {stem_owned}"
                            )));
                        };
                        let ctime = if existing_ctime > 0 {
                            existing_ctime
                        } else {
                            now
                        };
                        (png_size_override.unwrap_or(existing_size), ctime)
                    }
                    CharacterWriteMode::NewAsset => {
                        if Self::is_stem_occupied_in_conn(&tx, &stem_owned)? {
                            return Err(DomainError::Conflict(format!(
                                "Character stem `{stem_owned}` already exists"
                            )));
                        }
                        (png_size_override.unwrap_or(0), now)
                    }
                    CharacterWriteMode::Replace => {
                        let existing: Option<i64> = query_optional(
                            &tx,
                            "SELECT png_ctime_ms FROM characters WHERE avatar = ?1",
                            [&avatar],
                            |r| r.get(0),
                            "Verify target character exists for replace",
                        )?;
                        let Some(existing_ctime) = existing else {
                            return Err(DomainError::NotFound(format!(
                                "Character not found: {stem_owned}"
                            )));
                        };
                        let ctime = if existing_ctime > 0 {
                            existing_ctime
                        } else {
                            now
                        };
                        (png_size_override.unwrap_or(0), ctime)
                    }
                };

                let character = Self::apply_file_and_chat_facts(
                    decoded,
                    &stem_owned,
                    &avatar,
                    png_ctime_ms,
                    now,
                    chat_size,
                    date_last_chat,
                );
                let db_row = Self::build_db_row(
                    &character,
                    &card_json,
                    &avatar,
                    png_size,
                    now,
                    png_ctime_ms,
                )?;
                Self::upsert_row_in_conn(&tx, &db_row)?;

                let op_seq = if let Some(pure_avatar) = pending_avatar_write.as_deref() {
                    // Durably queue pure avatar publication with a monotonic unique `op_seq`
                    // in the SAME SQLite commit point (P1-02, R2-P1-01).
                    Some(enqueue_pending_avatar_write_in_tx(
                        &tx,
                        &avatar,
                        pure_avatar,
                        now,
                    )?)
                } else {
                    None
                };

                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit character write tx", e))?;
                Ok((
                    StoredCharacter {
                        character,
                        card_json,
                    },
                    op_seq,
                ))
            })
            .await
    }

    async fn allocate_unique_stem_locked(
        &self,
        base: &str,
    ) -> Result<(String, PathBuf, OwnedMutexGuard<()>), DomainError> {
        let mut suffix = 0usize;
        for _ in 0..64 {
            loop {
                let candidate = if suffix == 0 {
                    base.to_owned()
                } else {
                    format!("{base}{suffix}")
                };
                let path = self.get_character_path(&candidate)?;
                if !path.exists() && !self.is_stem_occupied_in_db(&candidate).await? {
                    break;
                }
                suffix = suffix.checked_add(1).ok_or_else(|| {
                    DomainError::InvalidData(format!(
                        "Character unique filename suffix overflow for `{base}`"
                    ))
                })?;
            }
            let candidate = if suffix == 0 {
                base.to_owned()
            } else {
                format!("{base}{suffix}")
            };
            let path = self.get_character_path(&candidate)?;
            let guard = self.lock_stem(&candidate).await;
            if !path.exists() && !self.is_stem_occupied_in_db(&candidate).await? {
                return Ok((candidate, path, guard));
            }
            suffix = suffix.checked_add(1).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Character unique filename suffix overflow for `{base}`"
                ))
            })?;
        }
        Err(DomainError::Conflict(format!(
            "Unable to allocate unique character filename stem for `{base}`"
        )))
    }

    fn duplicate_stem_base_and_start(
        source_file_stem: &str,
    ) -> Result<(String, usize), DomainError> {
        let source_file_stem = normalize_character_file_stem(source_file_stem)?;
        if let Some((base, suffix)) = source_file_stem.rsplit_once('_')
            && !base.is_empty()
            && let Ok(value) = suffix.parse::<usize>()
        {
            let next_suffix = value.checked_add(1).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Character duplicate suffix overflow for `{source_file_stem}`"
                ))
            })?;
            return Ok((base.to_string(), next_suffix));
        }
        Ok((source_file_stem, 1))
    }

    async fn resolve_renamed_file_stem_safe(
        &self,
        requested_name: &str,
    ) -> Result<String, DomainError> {
        let base = normalize_character_file_stem(requested_name)?;
        let (occupied_avatars, occupied_owners): (HashSet<String>, HashSet<String>) = self
            .library
            .read_async(|conn| {
                let avatars: HashSet<String> = query_vec(
                    conn,
                    "SELECT avatar FROM characters",
                    [],
                    |r| r.get::<_, String>(0),
                    [
                        "Prepare occupied avatars query",
                        "Query occupied avatars",
                        "Read occupied avatar",
                    ],
                )?
                .into_iter()
                .collect();
                let mut owners = HashSet::new();
                for sql in [
                    "SELECT DISTINCT owner_key FROM chats WHERE kind = 'character'",
                    "SELECT DISTINCT owner_key FROM chat_store_kv WHERE scope_kind = 'character'",
                ] {
                    owners.extend(query_vec(
                        conn,
                        sql,
                        [],
                        |r| r.get::<_, String>(0),
                        [
                            "Prepare occupied owners query",
                            "Query occupied owners",
                            "Read occupied owner",
                        ],
                    )?);
                }
                Ok((avatars, owners))
            })
            .await?;

        let mut candidate = base.clone();
        let mut suffix = 1usize;
        while occupied_avatars.contains(&format!("{candidate}.png"))
            || self.get_character_path(&candidate)?.exists()
            || occupied_owners.contains(&Self::owner_key(&candidate))
        {
            candidate = format!("{base}{suffix}");
            suffix = suffix.checked_add(1).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Character rename filename suffix overflow for `{base}`"
                ))
            })?;
        }
        Ok(candidate)
    }

    async fn default_create_avatar_carrier(&self) -> Result<CreateAvatarCarrier, DomainError> {
        Ok(CreateAvatarCarrier {
            image_data: self.read_default_avatar().await?,
            can_fallback_to_default: false,
            warnings: Vec::new(),
        })
    }

    async fn resolve_create_avatar_carrier(
        &self,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<CreateAvatarCarrier, DomainError> {
        let Some(path) = avatar_path else {
            return self.default_create_avatar_carrier().await;
        };

        let file_data = match fs::read(path).await {
            Ok(file_data) => file_data,
            Err(error) => {
                tracing::warn!(
                    "Failed to read avatar file for character create {}: {}. Using default avatar.",
                    path.display(),
                    error
                );
                let mut carrier = self.default_create_avatar_carrier().await?;
                carrier.warnings.push(avatar_import_warning(
                    "Uploaded avatar could not be read; default avatar was used.",
                ));
                return Ok(carrier);
            }
        };

        let raw_png_candidate = is_png_bytes(&file_data).then(|| file_data.clone());
        match self.avatar_images.process(file_data, crop).await {
            Ok(image_data) => Ok(CreateAvatarCarrier {
                image_data,
                can_fallback_to_default: true,
                warnings: Vec::new(),
            }),
            Err(error) => {
                let Some(image_data) = raw_png_candidate else {
                    tracing::warn!(
                        "Failed to process avatar file for character create {}: {}. Using default avatar.",
                        path.display(),
                        error
                    );
                    let mut carrier = self.default_create_avatar_carrier().await?;
                    carrier.warnings.push(avatar_import_warning(
                        "Uploaded avatar could not be processed; default avatar was used.",
                    ));
                    return Ok(carrier);
                };
                Ok(CreateAvatarCarrier {
                    image_data,
                    can_fallback_to_default: true,
                    warnings: vec![avatar_import_warning(
                        "Uploaded avatar could not be processed; original PNG bytes were used.",
                    )],
                })
            }
        }
    }

    async fn prepare_create_pure_avatar_png(
        &self,
        mut carrier: CreateAvatarCarrier,
    ) -> Result<(Vec<u8>, Vec<CharacterCreateWarning>), DomainError> {
        match strip_character_data_from_png(&carrier.image_data) {
            Ok(image_data) => Ok((image_data, carrier.warnings)),
            Err(error) if carrier.can_fallback_to_default => {
                tracing::warn!(
                    "Failed to sanitize uploaded avatar PNG: {}. Using default avatar.",
                    error
                );
                let default_avatar = self.read_default_avatar().await?;
                carrier.warnings.push(avatar_import_warning(
                    "Uploaded avatar could not be processed as PNG; default avatar was used.",
                ));
                let image_data = strip_character_data_from_png(&default_avatar)?;
                Ok((image_data, carrier.warnings))
            }
            Err(error) => Err(error),
        }
    }

    async fn packed_card_image(
        &self,
        character_name: &str,
        icon: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, DomainError> {
        if let Some(icon) = icon {
            match self.avatar_images.process(icon, None).await {
                Ok(image) => match strip_character_data_from_png(&image) {
                    Ok(pure) => return Ok(pure),
                    Err(error) => tracing::error!(
                        target: USER_VISIBLE_ERROR,
                        "The avatar of character '{}' cannot be used, so it was replaced by the default avatar: {}",
                        character_name,
                        error
                    ),
                },
                Err(error) => tracing::error!(
                    target: USER_VISIBLE_ERROR,
                    "The avatar of character '{}' cannot be used, so it was replaced by the default avatar: {}",
                    character_name,
                    error
                ),
            }
        }
        let default_avatar = self.read_default_avatar().await?;
        strip_character_data_from_png(&default_avatar)
    }

    async fn import_character_file(
        &self,
        file_path: &Path,
        mode: CharacterImportMode<'_>,
    ) -> Result<StoredCharacter, DomainError> {
        enum CardImportCarrier {
            PureAvatar(Vec<u8>),
            Charx(MediaArchive),
        }

        struct PendingCharxCommit {
            prepared: PreparedCharxAssets,
            previous: CardFiles,
        }

        let ext = file_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();

        let (card_json, carrier) = match ext.as_str() {
            "png" => {
                // Stream card metadata and pure avatar chunks directly from disk without
                // loading the full source PNG (which may exceed hundreds of MB) into RAM.
                let card_json = read_character_data_from_png_file(file_path).await?;
                let pure_avatar = strip_character_data_from_png_file(file_path).await?;
                (card_json, CardImportCarrier::PureAvatar(pure_avatar))
            }
            "json" => {
                let file_data = fs::read(file_path).await.map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to read character import file: {error}"
                    ))
                })?;
                let card_json = String::from_utf8(file_data).map_err(|e| {
                    DomainError::InvalidData(format!("Failed to decode JSON character file: {e}"))
                })?;
                let default_avatar = self.read_default_avatar().await?;
                let pure_avatar = strip_character_data_from_png(&default_avatar)?;
                (card_json, CardImportCarrier::PureAvatar(pure_avatar))
            }
            "charx" => {
                let (card_json, archive) = read_charx_card_json(file_path).await?;
                (card_json, CardImportCarrier::Charx(archive))
            }
            other => {
                return Err(DomainError::InvalidData(format!(
                    "Unsupported file format: {other}"
                )));
            }
        };

        let ImportedCharacterCard {
            mut character,
            mut card,
        } = parse_imported_character_json(&card_json)?;
        // Free raw imported JSON before preparing and serializing the stored card.
        drop(card_json);

        let is_replace = matches!(mode, CharacterImportMode::Replace { .. });
        let (file_stem, target_path, _stem_guard) = match mode {
            CharacterImportMode::New { preserve_file_name } => match preserve_file_name {
                Some(raw) => {
                    let stem = normalize_preserved_file_stem(raw)?;
                    let path = self.get_character_path(&stem)?;
                    let guard = self.lock_stem(&stem).await;
                    if path.exists() || self.is_stem_occupied_in_db(&stem).await? {
                        return Err(DomainError::Conflict(format!(
                            "Cannot import new character with preserved filename `{stem}`: character already exists; use replace_character instead"
                        )));
                    }
                    (stem, path, guard)
                }
                None => {
                    let base = resolve_import_base_stem(&character, file_path)?;
                    self.allocate_unique_stem_locked(&base).await?
                }
            },
            CharacterImportMode::Replace { file_stem, .. } => {
                let stem = file_stem.to_owned();
                let path = self.get_character_path(&stem)?;
                let guard = self.lock_stem(&stem).await;
                if !self.character_exists_in_db(&stem).await? {
                    return Err(DomainError::NotFound(format!(
                        "Character not found: {stem}"
                    )));
                }
                (stem, path, guard)
            }
        };

        prepare_imported_character_for_storage(&mut character, &file_stem);
        prepare_imported_card(&mut card, &character, mode)?;
        let character_name = character.name.clone();

        // Validate and stage CHARX assets BEFORE mutating SQLite or overwriting any existing
        // disk targets: if archive extraction fails, the existing card and files stay untouched.
        let (pure_avatar_png, pending_charx) = match carrier {
            CardImportCarrier::PureAvatar(pure_avatar) => (pure_avatar, None),
            CardImportCarrier::Charx(archive) => {
                let mut prepared = stage_charx_assets(
                    archive,
                    &self.characters_dir,
                    &self.user_images_dir,
                    &character_name,
                    &card,
                )
                .await?;
                let mut previous = if is_replace {
                    stored_card_files(
                        &self.library,
                        &self.characters_dir,
                        &self.user_images_dir,
                        &file_stem,
                    )
                    .await
                } else {
                    CardFiles::default()
                };
                previous.forget_files_of(&prepared.files);
                let pure_avatar = self
                    .packed_card_image(&character_name, prepared.icon.take())
                    .await?;
                (pure_avatar, Some(PendingCharxCommit { prepared, previous }))
            }
        };

        let final_card_json = card.to_string();
        drop(card);
        drop(character);
        let decoded = decode_character(&final_card_json)?;
        let png_size = pure_avatar_png.len() as i64;
        let canonical_avatar = canonical_character_avatar(&file_stem);

        // Pre-stage pure avatar bytes into a sibling temp file BEFORE SQLite commits so
        // read-only directories or ENOSPC fail early with zero DB or script mutation (P1-02).
        let _ = &target_path;
        let staged_tmp = stage_avatar_temp_file_async(
            self.characters_dir.clone(),
            canonical_avatar.clone(),
            pure_avatar_png.clone(),
        )
        .await?;

        #[cfg(test)]
        if let Some(hook) = self.before_import_sql_hook.as_ref() {
            hook();
        }

        // Single authoritative commit point: atomically updates `characters`, wipes prior
        // scripts/approvals/seed state on Replace, and persists `pending_character_avatar_ops`
        // so any subsequent disk publish failure or crash is cleanly recoverable without ever
        // re-granting old approvals or emitting mixed metadata+avatar projections.
        let (committed, op_seq) = match self
            .commit_character_row_in_sqlite(
                &file_stem,
                decoded,
                final_card_json,
                Some(png_size),
                Some(pure_avatar_png),
                if is_replace {
                    CharacterWriteMode::Replace
                } else {
                    CharacterWriteMode::NewAsset
                },
            )
            .await
        {
            Ok(result) => result,
            Err(db_err) => {
                let _ = fs::remove_file(&staged_tmp).await;
                drop(pending_charx);
                return Err(db_err);
            }
        };

        if let Some(PendingCharxCommit { prepared, previous }) = pending_charx {
            let PreparedCharxAssets {
                files,
                staged,
                missing,
                ..
            } = prepared;
            match run_blocking(move || staged.publish()).await {
                Ok(()) => {
                    if let Err(error) = files.delete_other_formats().await {
                        tracing::error!(
                            target: USER_VISIBLE_ERROR,
                            "Character '{}' was imported, but some replaced sprite files could not be cleaned up: {}",
                            character_name,
                            error
                        );
                    }
                }
                Err(error) => {
                    tracing::error!(
                        target: USER_VISIBLE_ERROR,
                        "Character '{}' was imported, but some of its files could not be saved: {}",
                        character_name,
                        error
                    );
                }
            }
            if !missing.is_empty() {
                tracing::warn!("Entries missing from the card archive: {missing:?}");
                tracing::error!(
                    target: USER_VISIBLE_ERROR,
                    "Character '{}' was imported, but {} of its files are missing from the archive.",
                    character_name,
                    missing.len()
                );
            }
            if is_replace
                && let Err(error) = delete_card_files(&self.library, previous, &file_stem).await
            {
                tracing::error!(
                    target: USER_VISIBLE_ERROR,
                    "Character '{}' was replaced, but some files of the previous card could not be deleted: {}",
                    character_name,
                    error
                );
            }
        }

        let staged_file = op_seq.map(|seq| StagedAvatarFile {
            avatar: canonical_avatar,
            op_seq: seq,
            path: staged_tmp,
        });
        self.reconcile_pending_avatars_with_staged(staged_file)
            .await?;

        Ok(committed)
    }

    async fn rename_inner(
        &self,
        old_name: &str,
        new_name: &str,
        exact_target_stem: Option<&str>,
    ) -> Result<String, DomainError> {
        self.ensure_directory_exists().await?;
        self.ensure_migrated_if_needed().await?;

        let old_path = self.get_character_path(old_name)?;
        let new_name = new_name.trim();

        const MAX_AUTO_STEM_RETRIES: usize = 4;
        let mut attempt = 0usize;
        let (target_file_stem, new_path, _stem_guards) = loop {
            attempt += 1;
            let candidate_stem = match exact_target_stem {
                Some(exact) => {
                    let trimmed = exact.trim();
                    if !validate_path_segment(trimmed) {
                        return Err(DomainError::InvalidData(format!(
                            "Invalid exact target character stem: `{trimmed}`"
                        )));
                    }
                    trimmed.to_owned()
                }
                None => self.resolve_renamed_file_stem_safe(new_name).await?,
            };
            let candidate_path = self.get_character_path(&candidate_stem)?;
            let guards = self.lock_stems_ordered(old_name, &candidate_stem).await;
            if exact_target_stem.is_none() {
                let rechecked = self.resolve_renamed_file_stem_safe(new_name).await?;
                if rechecked != candidate_stem {
                    if attempt < MAX_AUTO_STEM_RETRIES {
                        continue;
                    }
                    return Err(DomainError::Conflict(format!(
                        "Rename target stem for `{new_name}` changed concurrently from `{candidate_stem}` to `{rechecked}`"
                    )));
                }
            } else if old_path != candidate_path
                && (candidate_path.exists() || self.is_stem_occupied_in_db(&candidate_stem).await?)
            {
                return Err(DomainError::Conflict(format!(
                    "Cannot rename character `{old_name}` to `{candidate_stem}`: target stem is already occupied"
                )));
            }
            break (candidate_stem, candidate_path, guards);
        };

        let old_avatar = canonical_character_avatar(old_name);
        let new_avatar = canonical_character_avatar(&target_file_stem);

        // R3-P1-01 / R3-P1-02: Acquire a guaranteed same-version `(SQLite row, physical avatar)`
        // snapshot under the shared directory publish mutex so rename NEVER combines stale
        // metadata with a newer avatar (or vice versa).
        let Some(snapshot) =
            read_consistent_character_snapshot_async(&self.library, &self.characters_dir, old_name)
                .await?
        else {
            return Err(DomainError::NotFound(format!(
                "Character not found: {old_name}"
            )));
        };

        let card_json = snapshot.full_card_json;
        let expected_updated_at_ms = snapshot.updated_at_ms;
        let expected_revision = snapshot.revision;
        let png_ctime_ms = snapshot.png_ctime_ms;

        let invalid_card = |error: serde_json::Error| {
            DomainError::InvalidData(format!("Failed to parse character data: {error}"))
        };
        let mut card = JsonDocument::parse(card_json.as_bytes()).map_err(invalid_card)?;
        let name_val = Value::from(new_name);
        card.set("name", &name_val);
        card.object_entry(&["data"])
            .map_err(invalid_card)?
            .set("name", &name_val);

        let updated_card_json = card.to_string();
        drop(card);
        let decoded = decode_character(&updated_card_json)?;

        // R3-P1-02 & R2-P2-02: Strictly verify/strip the source avatar and pre-stage ONLY into a
        // private temporary file (NEVER write to the final `new_path` before SQLite commits!), so
        // if a concurrent Sync creates `new_avatar` first, a SQLite Conflict simply deletes our
        // private temp file without ever touching or deleting Sync's legitimate avatar!
        let (pure_avatar_bytes, staged_tmp, png_size) = if old_path != new_path {
            match snapshot.avatar_bytes {
                Some(bytes) => {
                    let pure_bytes = strip_character_data_from_png(&bytes).map_err(|error| {
                        DomainError::InvalidData(format!(
                            "Refusing to copy unverified or corrupt character avatar PNG {} during rename: {error}",
                            old_path.display()
                        ))
                    })?;
                    let tmp = stage_avatar_temp_file_async(
                        self.characters_dir.clone(),
                        new_avatar.clone(),
                        pure_bytes.clone(),
                    )
                    .await?;
                    let size = pure_bytes.len() as i64;
                    (Some(pure_bytes), Some(tmp), size)
                }
                None => (None, None, snapshot.png_size),
            }
        } else {
            (None, None, snapshot.png_size)
        };

        #[cfg(test)]
        if let Some(hook) = self.before_rename_sql_hook.as_ref() {
            hook();
        }

        let old_owner = Self::owner_key(old_name);
        let new_owner = Self::owner_key(&target_file_stem);

        let tx_old_name = old_name.to_owned();
        let tx_old_avatar = old_avatar.clone();
        let tx_new_avatar = new_avatar.clone();
        let tx_old_owner = old_owner.clone();
        let tx_new_owner = new_owner.clone();
        let tx_target_stem = target_file_stem.clone();
        let tx_card_json = updated_card_json.clone();
        let tx_expected_card_json = card_json;

        // Single authoritative SQLite commit point (R3-P1-02):
        // - Verifies source character version matches the snapshot read (CAS) so concurrent
        //   updates can never be clobbered by a stale rename snapshot.
        // - Verifies target stem/chat scope is unoccupied.
        // - Migrates character, chats, and chat_store_kv atomically.
        // - Enqueues `new_avatar` write + `old_avatar` delete inside `pending_character_avatar_ops`
        //   in the exact same transaction.
        let sql_result = self
            .library
            .tx_async(move |tx| {
                // CAS check against the snapshot version we read before staging (R3-P1-02, R4-P1-03):
                // checks monotonic internal `revision` in addition to JSON & timestamp so even a
                // Sync update with identical JSON + identical `modified_ms` + different avatar pixels
                // is strictly rejected instead of clobbering the newly synced avatar!
                let current_source: Option<(String, i64, i64)> = query_optional(
                    tx,
                    "SELECT full_card_json, updated_at_ms, revision FROM characters WHERE avatar = ?1",
                    [&tx_old_avatar],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Verify source character version on rename",
                )?;
                let Some((current_card_json, current_updated_at_ms, current_revision)) =
                    current_source
                else {
                    return Err(DomainError::NotFound(format!(
                        "Character not found: {tx_old_name}"
                    )));
                };
                if current_revision != expected_revision
                    || current_card_json != tx_expected_card_json
                    || current_updated_at_ms != expected_updated_at_ms
                {
                    return Err(DomainError::Conflict(format!(
                        "Character `{tx_old_name}` changed concurrently during rename; retry with latest state"
                    )));
                }

                if tx_old_avatar != tx_new_avatar
                    && Self::is_stem_occupied_in_conn(tx, &tx_target_stem)?
                {
                    return Err(DomainError::Conflict(format!(
                        "Cannot rename character to '{}': target stem is already occupied",
                        tx_target_stem
                    )));
                }

                if tx_old_owner != tx_new_owner {
                    let target_count: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM chats WHERE kind = 'character' AND owner_key = ?1",
                            [&tx_new_owner],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Check target chats on rename", e))?;
                    let target_store_count: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM chat_store_kv
                             WHERE scope_kind = 'character' AND owner_key = ?1",
                            [&tx_new_owner],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Check target chat_store_kv on rename", e))?;
                    if target_count > 0 || target_store_count > 0 {
                        return Err(DomainError::Conflict(format!(
                            "Cannot rename character to '{}': target chat scope already has retained chats or store data",
                            tx_new_owner
                        )));
                    }
                    tx.execute(
                        "UPDATE chats SET owner_key = ?1 WHERE kind = 'character' AND owner_key = ?2",
                        params![tx_new_owner, tx_old_owner],
                    )
                    .map_err(|e| map_sqlite_error("Move character chats on rename", e))?;
                    tx.execute(
                        "UPDATE chat_store_kv
                         SET owner_key = ?1
                         WHERE scope_kind = 'character' AND owner_key = ?2",
                        params![tx_new_owner, tx_old_owner],
                    )
                    .map_err(|e| map_sqlite_error("Move character chat_store_kv on rename", e))?;
                }

                let now = now_epoch_ms();

                if tx_old_avatar != tx_new_avatar {
                    tx.execute(
                        "DELETE FROM characters WHERE avatar = ?1",
                        [&tx_old_avatar],
                    )
                    .map_err(|e| map_sqlite_error("Delete old character row on rename", e))?;
                }

                let (chat_size, date_last_chat) =
                    Self::query_owner_chat_stats(tx, &tx_new_owner)?;
                let effective_ctime = if png_ctime_ms > 0 { png_ctime_ms } else { now };
                let character = Self::apply_file_and_chat_facts(
                    decoded,
                    &tx_target_stem,
                    &tx_new_avatar,
                    effective_ctime,
                    now,
                    chat_size,
                    date_last_chat,
                );
                let db_row = Self::build_db_row(
                    &character,
                    &tx_card_json,
                    &tx_new_avatar,
                    png_size,
                    now,
                    effective_ctime,
                )?;
                Self::upsert_row_in_conn(tx, &db_row)?;

                let write_op_seq = if tx_old_avatar != tx_new_avatar {
                    let seq = if let Some(pure_bytes) = pure_avatar_bytes.as_deref() {
                        Some(enqueue_pending_avatar_write_in_tx(
                            tx,
                            &tx_new_avatar,
                            pure_bytes,
                            now,
                        )?)
                    } else {
                        None
                    };
                    let _ = enqueue_pending_avatar_delete_in_tx(tx, &tx_old_avatar, now)?;
                    seq
                } else {
                    None
                };

                Ok(write_op_seq)
            })
            .await;

        let write_op_seq = match sql_result {
            Ok(result) => result,
            Err(error) => {
                if let Some(tmp_path) = staged_tmp {
                    let _ = fs::remove_file(&tmp_path).await;
                }
                return Err(error);
            }
        };

        let staged_file = match (write_op_seq, staged_tmp) {
            (Some(seq), Some(path)) => Some(StagedAvatarFile {
                avatar: new_avatar,
                op_seq: seq,
                path,
            }),
            (_, Some(path)) => {
                let _ = fs::remove_file(&path).await;
                None
            }
            _ => None,
        };

        if old_path != new_path {
            self.reconcile_pending_avatars_with_staged(staged_file)
                .await?;
        }

        Ok(target_file_stem)
    }
}

#[async_trait]
impl CharacterRepository for SqliteCharacterRepository {
    async fn find_by_name(&self, name: &str) -> Result<StoredCharacter, DomainError> {
        let _ = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        let _stem_guard = self.lock_stem(name).await;

        let epoch_before = self.library.mutation_epoch();
        let cached = self.cached_character(epoch_before, name);

        let avatar = format!("{name}.png");
        let owner_key = Self::owner_key(name);
        let avatar_q = avatar.clone();
        let (db_row, (chat_size, date_last_chat)) = self
            .library
            .read_async(move |conn| {
                let row: Option<(String, i64, i64)> = query_optional(
                    conn,
                    "SELECT full_card_json, png_ctime_ms, png_mtime_ms
                     FROM characters WHERE avatar = ?1",
                    [&avatar_q],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Load character row",
                )?;
                let stats = Self::query_owner_chat_stats(conn, &owner_key)?;
                Ok((row, stats))
            })
            .await?;

        let Some((full_card_json, png_ctime_ms, png_mtime_ms)) = db_row else {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        };

        let character = if let Some(shared) = cached
            && self.library.mutation_epoch() == epoch_before
        {
            (*shared).clone()
        } else {
            let decoded = decode_character(&full_card_json)?;
            let character = Self::apply_file_and_chat_facts(
                decoded,
                name,
                &avatar,
                png_ctime_ms,
                png_mtime_ms,
                chat_size,
                date_last_chat,
            );
            let shared = Arc::new(character.clone());
            self.store_cached_character(epoch_before, name, &shared);
            character
        };

        Ok(StoredCharacter {
            character,
            card_json: full_card_json,
        })
    }

    async fn find_shared_by_name(&self, name: &str) -> Result<Arc<Character>, DomainError> {
        let _ = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        let _stem_guard = self.lock_stem(name).await;

        let epoch_before = self.library.mutation_epoch();
        if let Some(cached) = self.cached_character(epoch_before, name) {
            return Ok(cached);
        }

        let avatar = format!("{name}.png");
        let owner_key = Self::owner_key(name);
        let avatar_q = avatar.clone();
        let (db_row, (chat_size, date_last_chat)) = self
            .library
            .read_async(move |conn| {
                let row: Option<(String, i64, i64)> = query_optional(
                    conn,
                    "SELECT full_card_json, png_ctime_ms, png_mtime_ms
                     FROM characters WHERE avatar = ?1",
                    [&avatar_q],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Load character row",
                )?;
                let stats = Self::query_owner_chat_stats(conn, &owner_key)?;
                Ok((row, stats))
            })
            .await?;

        let Some((full_card_json, png_ctime_ms, png_mtime_ms)) = db_row else {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        };

        let decoded = decode_character(&full_card_json)?;
        drop(full_card_json);
        let character = Self::apply_file_and_chat_facts(
            decoded,
            name,
            &avatar,
            png_ctime_ms,
            png_mtime_ms,
            chat_size,
            date_last_chat,
        );
        let shared = Arc::new(character);
        self.store_cached_character(epoch_before, name, &shared);
        Ok(shared)
    }

    async fn find_all(&self) -> Result<Vec<Character>, DomainError> {
        self.ensure_migrated_if_needed().await?;

        let (db_rows, chat_stats) = self
            .library
            .read_async(move |conn| {
                // Only load `shallow_json` so heavy `full_card_json` blobs
                // (multi-MB character books / greetings) are never read from SQLite
                // during startup or list views.
                let rows = query_vec(
                    conn,
                    "SELECT avatar, shallow_json, png_ctime_ms, png_mtime_ms
                     FROM characters ORDER BY avatar ASC",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    },
                    [
                        "Prepare list characters",
                        "Query list characters",
                        "Read character row",
                    ],
                )?;
                let stats = Self::query_all_chat_stats(conn)?;
                Ok((rows, stats))
            })
            .await?;

        let mut characters = Vec::with_capacity(db_rows.len());
        for (avatar, payload_json, png_ctime_ms, png_mtime_ms) in db_rows {
            let stem = avatar_stem(&avatar).to_owned();
            let owner_key = Self::owner_key(&stem);
            let (chat_size, date_last_chat) = chat_stats.get(&owner_key).copied().unwrap_or((0, 0));

            match serde_json::from_str::<Character>(&payload_json) {
                Ok(cached_shallow) => {
                    characters.push(Self::apply_file_and_chat_facts(
                        cached_shallow,
                        &stem,
                        &avatar,
                        png_ctime_ms,
                        png_mtime_ms,
                        chat_size,
                        date_last_chat,
                    ));
                }
                Err(error) => {
                    tracing::error!(
                        target: tt_contracts::observability::USER_VISIBLE_ERROR,
                        "Failed to deserialize shallow character {}: {}",
                        stem,
                        error
                    );
                }
            }
        }

        Ok(characters)
    }

    async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
        self.ensure_migrated_if_needed().await?;
        self.library
            .read_async(|conn| {
                query_vec(
                    conn,
                    "SELECT avatar FROM characters ORDER BY avatar ASC",
                    [],
                    |r| r.get::<_, String>(0),
                    [
                        "Prepare list avatar filenames",
                        "Query list avatar filenames",
                        "Read avatar filename",
                    ],
                )
            })
            .await
    }

    async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError> {
        let file_path = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        let _stem_guard = self.lock_stem(name).await;

        let card_files = stored_card_files(
            &self.library,
            &self.characters_dir,
            &self.user_images_dir,
            name,
        )
        .await;

        let avatar = canonical_character_avatar(name);
        let owner_key = Self::owner_key(name);
        let stem_name = name.to_owned();

        self.library
            .tx_async(move |tx| {
                let existing_revision: i64 = query_optional(
                    tx,
                    "SELECT revision FROM characters WHERE avatar = ?1",
                    [&avatar],
                    |r| r.get(0),
                    "Read character revision before delete",
                )?
                .unwrap_or(1);
                let deleted = exec(
                    tx,
                    "DELETE FROM characters WHERE avatar = ?1",
                    [&avatar],
                    "Delete character row",
                )?;
                if deleted == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Character not found: {stem_name}"
                    )));
                }
                let _ = raise_character_revision_watermark_in_tx(tx, existing_revision)?;
                let _ = enqueue_pending_avatar_delete_in_tx(tx, &avatar, now_epoch_ms())?;
                if delete_chats {
                    exec(
                        tx,
                        "DELETE FROM chats WHERE kind = 'character' AND owner_key = ?1",
                        [&owner_key],
                        "Delete character chats",
                    )?;
                    exec(
                        tx,
                        "DELETE FROM chat_store_kv WHERE scope_kind = 'character' AND owner_key = ?1",
                        [&owner_key],
                        "Delete character chat_store_kv",
                    )?;
                }
                Ok(())
            })
            .await?;

        if let Err(error) = self.reconcile_pending_avatars_with_staged(None).await {
            tracing::warn!(
                "Deleted character '{}' from SQLite, but failed to remove avatar PNG {} (queued for restart recovery): {}",
                name,
                file_path.display(),
                error
            );
        }

        if let Err(error) = delete_card_files(&self.library, card_files, name).await {
            tracing::error!(
                target: USER_VISIBLE_ERROR,
                "Deleted character '{}' but could not delete all files of its card: {}",
                name,
                error
            );
        }

        Ok(())
    }

    async fn write_character_card_json(
        &self,
        name: &str,
        character_card_json: &str,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<(), DomainError> {
        let _file_path = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        let _stem_guard = self.lock_stem(name).await;

        let decoded = decode_character(character_card_json)?;

        let Some(avatar_path) = avatar_path else {
            // Metadata-only update: ZERO disk PNG read/write and ZERO PNG chunk re-encoding!
            self.commit_character_row_in_sqlite(
                name,
                decoded,
                character_card_json.to_owned(),
                None,
                None,
                CharacterWriteMode::UpdateExisting,
            )
            .await?;
            return Ok(());
        };

        // Avatar + metadata update: verify character exists in SQLite FIRST before processing disk image.
        if !self.character_exists_in_db(name).await? {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        }

        let file_data = fs::read(avatar_path)
            .await
            .map_err(|e| DomainError::InternalError(format!("Failed to read avatar file: {e}")))?;
        let processed_png = self.avatar_images.process(file_data, crop).await?;
        let pure_avatar_png = strip_character_data_from_png(&processed_png)?;
        let png_size = pure_avatar_png.len() as i64;

        self.ensure_directory_exists().await?;
        let canonical_avatar = canonical_character_avatar(name);
        let staged_tmp = stage_avatar_temp_file_async(
            self.characters_dir.clone(),
            canonical_avatar.clone(),
            pure_avatar_png.clone(),
        )
        .await?;

        let (_, op_seq) = match self
            .commit_character_row_in_sqlite(
                name,
                decoded,
                character_card_json.to_owned(),
                Some(png_size),
                Some(pure_avatar_png),
                CharacterWriteMode::UpdateExisting,
            )
            .await
        {
            Ok(result) => result,
            Err(db_err) => {
                let _ = fs::remove_file(&staged_tmp).await;
                return Err(db_err);
            }
        };

        let staged_file = op_seq.map(|seq| StagedAvatarFile {
            avatar: canonical_avatar,
            op_seq: seq,
            path: staged_tmp,
        });
        self.reconcile_pending_avatars_with_staged(staged_file)
            .await?;

        Ok(())
    }

    async fn resolve_rename_target_stem(
        &self,
        requested_name: &str,
    ) -> Result<String, DomainError> {
        self.ensure_migrated_if_needed().await?;
        self.resolve_renamed_file_stem_safe(requested_name.trim())
            .await
    }

    async fn rename(&self, old_name: &str, new_name: &str) -> Result<String, DomainError> {
        self.rename_inner(old_name, new_name, None).await
    }

    async fn rename_to_exact_stem(
        &self,
        old_name: &str,
        new_display_name: &str,
        exact_target_stem: &str,
    ) -> Result<String, DomainError> {
        self.rename_inner(old_name, new_display_name, Some(exact_target_stem))
            .await
    }

    async fn duplicate(&self, name: &str) -> Result<String, DomainError> {
        self.ensure_directory_exists().await?;
        self.ensure_migrated_if_needed().await?;

        let source_file_stem = normalize_character_file_stem(name)?;
        let _ = self.get_character_path(&source_file_stem)?;
        let (base, mut suffix) = Self::duplicate_stem_base_and_start(&source_file_stem)?;

        let mut chosen = None;
        for _ in 0..64 {
            while {
                let candidate = format!("{base}_{suffix}");
                self.get_character_path(&candidate)?.exists()
                    || self.is_stem_occupied_in_db(&candidate).await?
            } {
                suffix = suffix.checked_add(1).ok_or_else(|| {
                    DomainError::InvalidData(format!(
                        "Character duplicate suffix overflow for `{source_file_stem}`"
                    ))
                })?;
            }
            let candidate_stem = format!("{base}_{suffix}");
            let candidate_path = self.get_character_path(&candidate_stem)?;
            let guards = self
                .lock_stems_ordered(&source_file_stem, &candidate_stem)
                .await;

            // R3-P1-01: Read BOTH SQLite `full_card_json` AND physical avatar bytes together
            // inside the shared directory publish mutex so even if Sync concurrently replaces
            // and publishes the source character, the duplicated character ALWAYS receives a
            // strictly coherent single-version `(card_json, avatar_bytes)` pair (all A or all B)!
            let Some(snapshot) = read_consistent_character_snapshot_async(
                &self.library,
                &self.characters_dir,
                &source_file_stem,
            )
            .await?
            else {
                return Err(DomainError::NotFound(format!(
                    "Character not found: {source_file_stem}"
                )));
            };

            if !candidate_path.exists() && !self.is_stem_occupied_in_db(&candidate_stem).await? {
                chosen = Some((candidate_stem, snapshot, guards));
                break;
            }
            suffix = suffix.checked_add(1).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Character duplicate suffix overflow for `{source_file_stem}`"
                ))
            })?;
        }

        let (target_file_stem, snapshot, _stem_guards) = chosen.ok_or_else(|| {
            DomainError::Conflict(format!(
                "Unable to allocate unique duplicate filename for `{source_file_stem}`"
            ))
        })?;

        #[cfg(test)]
        if let Some(hook) = self.after_duplicate_snapshot_hook.as_ref() {
            hook();
        }

        let card_json = snapshot.full_card_json;
        let decoded = decode_character(&card_json)?;
        let raw_avatar = match snapshot.avatar_bytes {
            Some(bytes) => bytes,
            None => self.read_default_avatar().await?,
        };
        let pure_avatar_png = strip_character_data_from_png(&raw_avatar)?;
        let png_size = pure_avatar_png.len() as i64;
        let canonical_avatar = canonical_character_avatar(&target_file_stem);
        let staged_tmp = stage_avatar_temp_file_async(
            self.characters_dir.clone(),
            canonical_avatar.clone(),
            pure_avatar_png.clone(),
        )
        .await?;

        let (_, op_seq) = match self
            .commit_character_row_in_sqlite(
                &target_file_stem,
                decoded,
                card_json,
                Some(png_size),
                Some(pure_avatar_png),
                CharacterWriteMode::NewAsset,
            )
            .await
        {
            Ok(result) => result,
            Err(db_err) => {
                let _ = fs::remove_file(&staged_tmp).await;
                return Err(db_err);
            }
        };

        let staged_file = op_seq.map(|seq| StagedAvatarFile {
            avatar: canonical_avatar,
            op_seq: seq,
            path: staged_tmp,
        });
        self.reconcile_pending_avatars_with_staged(staged_file)
            .await?;

        Ok(target_file_stem)
    }

    async fn import_character(
        &self,
        file_path: &Path,
        preserve_file_name: Option<String>,
    ) -> Result<StoredCharacter, DomainError> {
        self.ensure_directory_exists().await?;
        self.ensure_migrated_if_needed().await?;
        self.import_character_file(
            file_path,
            CharacterImportMode::New {
                preserve_file_name: preserve_file_name.as_deref(),
            },
        )
        .await
    }

    async fn replace_character(
        &self,
        file_path: &Path,
        name: &str,
        primary_lorebook: &str,
    ) -> Result<StoredCharacter, DomainError> {
        self.ensure_directory_exists().await?;
        if !validate_path_segment(name) {
            return Err(DomainError::InvalidData(
                "Character storage identity is invalid".to_string(),
            ));
        }
        let _ = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        if !self.character_exists_in_db(name).await? {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        }

        self.import_character_file(
            file_path,
            CharacterImportMode::Replace {
                file_stem: name,
                primary_lorebook,
            },
        )
        .await
    }

    async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError> {
        let _ = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        let _stem_guard = self.lock_stem(name).await;

        let avatar = format!("{name}.png");
        let card_json: Option<String> = self
            .library
            .read_async(move |conn| {
                query_optional(
                    conn,
                    "SELECT full_card_json FROM characters WHERE avatar = ?1",
                    [&avatar],
                    |r| r.get(0),
                    "Read character card json",
                )
            })
            .await?;

        card_json.ok_or_else(|| DomainError::NotFound(format!("Character not found: {name}")))
    }

    async fn read_character_export_snapshot(
        &self,
        name: &str,
    ) -> Result<CharacterExportSnapshot, DomainError> {
        let _file_path = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        let _stem_guard = self.lock_stem(name).await;

        let Some(snapshot) =
            read_consistent_character_snapshot_async(&self.library, &self.characters_dir, name)
                .await?
        else {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        };
        let avatar_bytes = match snapshot.avatar_bytes {
            Some(bytes) => bytes,
            None => self.read_default_avatar().await?,
        };
        Ok(CharacterExportSnapshot {
            card_json: snapshot.full_card_json,
            avatar_bytes,
            revision: Some(snapshot.revision),
        })
    }

    async fn verify_character_export_snapshot_revision(
        &self,
        name: &str,
        snapshot: &CharacterExportSnapshot,
    ) -> Result<(), DomainError> {
        let _file_path = self.get_character_path(name)?;
        let Some(expected_revision) = snapshot.revision else {
            return Ok(());
        };
        let canonical = canonical_character_avatar(name);
        let name_owned = name.to_owned();
        self.library
            .read_async(move |conn| {
                if has_pending_character_avatar_op_for(conn, &canonical)? {
                    return Err(DomainError::Conflict(format!(
                        "Character `{name_owned}` has an in-flight avatar update during export"
                    )));
                }
                let current_revision: Option<i64> = query_optional(
                    conn,
                    "SELECT revision FROM characters WHERE avatar = ?1",
                    [&canonical],
                    |r| r.get(0),
                    "Verify character export snapshot revision",
                )?;
                let Some(current_revision) = current_revision else {
                    return Err(DomainError::NotFound(format!(
                        "Character not found: {name_owned}"
                    )));
                };
                if current_revision != expected_revision {
                    return Err(DomainError::Conflict(format!(
                        "Character `{name_owned}` changed concurrently during export (revision {expected_revision} -> {current_revision})"
                    )));
                }
                Ok(())
            })
            .await
    }

    async fn export_character_png_bytes_from_snapshot(
        &self,
        name: &str,
        snapshot: &CharacterExportSnapshot,
        character_card_json: &str,
    ) -> Result<Vec<u8>, DomainError> {
        let _file_path = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        let _stem_guard = self.lock_stem(name).await;

        self.verify_character_export_snapshot_revision(name, snapshot)
            .await?;
        write_character_data_to_png(&snapshot.avatar_bytes, character_card_json)
    }

    async fn export_character_png_bytes(
        &self,
        name: &str,
        character_card_json: &str,
    ) -> Result<Vec<u8>, DomainError> {
        let _file_path = self.get_character_path(name)?;
        self.ensure_migrated_if_needed().await?;
        let _stem_guard = self.lock_stem(name).await;

        let Some(snapshot) =
            read_consistent_character_snapshot_async(&self.library, &self.characters_dir, name)
                .await?
        else {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        };
        let avatar_bytes = match snapshot.avatar_bytes {
            Some(bytes) => bytes,
            None => self.read_default_avatar().await?,
        };
        write_character_data_to_png(&avatar_bytes, character_card_json)
    }

    async fn create_with_avatar(
        &self,
        file_name: &str,
        character_card_json: &str,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<CharacterCreateResult, DomainError> {
        self.ensure_directory_exists().await?;
        self.ensure_migrated_if_needed().await?;

        let decoded = decode_character(character_card_json)?;
        let avatar_carrier = self
            .resolve_create_avatar_carrier(avatar_path, crop)
            .await?;
        let (pure_avatar_png, warnings) =
            self.prepare_create_pure_avatar_png(avatar_carrier).await?;

        let base = normalize_character_file_stem(file_name)?;
        let (file_stem, _file_path, _stem_guard) = self.allocate_unique_stem_locked(&base).await?;
        let png_size = pure_avatar_png.len() as i64;
        let canonical_avatar = canonical_character_avatar(&file_stem);
        let staged_tmp = stage_avatar_temp_file_async(
            self.characters_dir.clone(),
            canonical_avatar.clone(),
            pure_avatar_png.clone(),
        )
        .await?;

        let (_, op_seq) = match self
            .commit_character_row_in_sqlite(
                &file_stem,
                decoded,
                character_card_json.to_owned(),
                Some(png_size),
                Some(pure_avatar_png),
                CharacterWriteMode::NewAsset,
            )
            .await
        {
            Ok(result) => result,
            Err(db_err) => {
                let _ = fs::remove_file(&staged_tmp).await;
                return Err(db_err);
            }
        };

        let staged_file = op_seq.map(|seq| StagedAvatarFile {
            avatar: canonical_avatar,
            op_seq: seq,
            path: staged_tmp,
        });
        self.reconcile_pending_avatars_with_staged(staged_file)
            .await?;

        Ok(CharacterCreateResult {
            character_id: file_stem,
            warnings,
        })
    }

    async fn get_character_chats(
        &self,
        name: &str,
        simple: bool,
    ) -> Result<Vec<CharacterChat>, DomainError> {
        let owner_key = Self::owner_key(name);
        self.library
            .read_async(move |conn| {
                let rows = query_vec(
                    conn,
                    "SELECT file_name, byte_size, message_count, last_message_full, last_message_epoch_ms
                     FROM chats
                     WHERE kind = 'character' AND owner_key = ?1
                     ORDER BY last_message_epoch_ms DESC, file_name ASC",
                    [&owner_key],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                    [
                        "Prepare get_character_chats",
                        "Query get_character_chats",
                        "Read character chat row",
                    ],
                )?;
                let mut result = Vec::with_capacity(rows.len());
                for (stem, byte_size, message_count, last_message_full, last_message_epoch_ms) in
                    rows
                {
                    let file_name = if stem.ends_with(".jsonl") {
                        stem
                    } else {
                        format!("{stem}.jsonl")
                    };
                    if simple {
                        result.push(CharacterChat {
                            file_name,
                            file_size: String::new(),
                            chat_items: 0,
                            last_message: String::new(),
                            last_message_date: 0,
                        });
                    } else {
                        result.push(CharacterChat {
                            file_name,
                            file_size: format!("{:.2}kb", byte_size.max(0) as f64 / 1024.0),
                            chat_items: message_count.max(0) as usize,
                            last_message: if last_message_full.is_empty() {
                                "[The chat is empty]".to_string()
                            } else {
                                last_message_full
                            },
                            last_message_date: last_message_epoch_ms,
                        });
                    }
                }
                Ok(result)
            })
            .await
    }

    async fn clear_cache(&self) -> Result<(), DomainError> {
        let mut guard = self
            .character_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.0 = 0;
        guard.1.clear();
        Ok(())
    }
}

#[cfg(test)]
mod sqlite_truth_tests {
    use super::*;
    use crate::png_card_metadata::read_text_chunks_from_png;
    use serde_json::json;

    struct NoopAvatarProcessor;

    #[async_trait]
    impl AvatarImageProcessor for NoopAvatarProcessor {
        async fn process(
            &self,
            bytes: Vec<u8>,
            _crop: Option<ImageCrop>,
        ) -> Result<Vec<u8>, DomainError> {
            Ok(bytes)
        }
    }

    fn sample_card(name: &str, description: &str) -> String {
        json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": name,
            "description": description,
            "data": { "name": name, "description": description }
        })
        .to_string()
    }

    fn build_character_lrec_mutation(
        avatar: &str,
        card_json: &str,
        modified_ms: u64,
    ) -> tt_ports::sync::SyncProjectedMutation {
        use crate::SqliteSyncProjection;
        use tt_ports::sync::{SyncPrimaryStorageProjection, SyncProjectedMutation};

        let scratch = tempfile::tempdir().expect("scratch tempdir for LREC encoding");
        let scratch_lib = SqliteLibrary::open(scratch.path()).expect("open scratch sqlite");
        let decoded = decode_character(card_json).expect("decode test card");
        let row = SqliteCharacterRepository::build_db_row(
            &decoded,
            card_json,
            avatar,
            0,
            modified_ms as i64,
            modified_ms as i64,
        )
        .expect("build scratch character row");
        scratch_lib
            .with_tx(|tx| {
                exec(
                    tx,
                    "INSERT INTO characters (
                        avatar, name, chat_stem, shallow_json, full_card_json,
                        png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)",
                    params![
                        row.avatar,
                        row.name,
                        row.chat_stem,
                        row.shallow_json,
                        row.full_card_json,
                        row.png_size,
                        row.png_mtime_ms,
                        row.png_ctime_ms,
                        modified_ms as i64,
                    ],
                    "Seed scratch character row for LREC projection",
                )
            })
            .expect("seed scratch character row");

        let sync_path = crate::sqlite_sync_projection::encode_character_sync_path(avatar);
        let projected = SqliteSyncProjection::new(scratch_lib)
            .read_projected_file(&sync_path, true)
            .expect("project character LREC")
            .expect("projected character LREC file");
        SyncProjectedMutation::Upsert {
            relative_path: projected.relative_path,
            bytes: projected.bytes,
            modified_ms,
        }
    }

    #[tokio::test]
    async fn sqlite_sole_truth_stores_pure_avatar_png_and_metadata_update_skips_disk_rewrite() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        // Deliberately embed metadata in default avatar to confirm stripping on create.
        let dirty_default =
            write_character_data_to_png(PLACEHOLDER_AVATAR_PNG, &sample_card("Dirty", "dirty"))
                .unwrap();
        std::fs::write(&default_avatar, dirty_default).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );

        repo.create_with_avatar("PureHero", &sample_card("PureHero", "v1"), None, None)
            .await
            .expect("create character");

        let png_path = chars_dir.join("PureHero.png");
        let initial_disk_bytes = std::fs::read(&png_path).expect("read avatar png");
        assert!(
            read_character_data_from_png(&initial_disk_bytes).is_err(),
            "disk character PNG must be pure avatar with zero chara/ccv3 chunks"
        );
        assert!(
            read_text_chunks_from_png(&initial_disk_bytes)
                .unwrap()
                .iter()
                .all(|c| !c.keyword.eq_ignore_ascii_case("chara")
                    && !c.keyword.eq_ignore_ascii_case("ccv3"))
        );

        let initial_mtime = std::fs::metadata(&png_path).unwrap().modified().unwrap();
        let updated_json = sample_card("PureHero", "v2 metadata only");
        repo.write_character_card_json("PureHero", &updated_json, None, None)
            .await
            .expect("metadata-only update");
        assert_eq!(
            std::fs::read(&png_path).unwrap(),
            initial_disk_bytes,
            "metadata-only update must NEVER rewrite disk avatar PNG bytes"
        );
        assert_eq!(
            std::fs::metadata(&png_path).unwrap().modified().unwrap(),
            initial_mtime,
            "metadata-only update must NOT touch disk avatar mtime"
        );
        assert_eq!(
            repo.find_by_name("PureHero")
                .await
                .unwrap()
                .character
                .description,
            "v2 metadata only"
        );

        // On-the-fly PNG export embeds authoritative card JSON onto pure avatar.
        let exported_png = repo
            .export_character_png_bytes("PureHero", &updated_json)
            .await
            .expect("export png bytes");
        let exported_json = read_character_data_from_png(&exported_png).expect("read exported");
        let exported_val: Value = serde_json::from_str(&exported_json).unwrap();
        assert_eq!(exported_val["data"]["description"], "v2 metadata only");
    }

    #[tokio::test]
    async fn find_all_after_migration_reads_sqlite_only_without_scanning_upserting_or_pruning_disk()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );

        repo.create_with_avatar(
            "KeptInSqlite",
            &sample_card("KeptInSqlite", "authoritative"),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(repo.migrate_legacy_disk_characters().await.unwrap(), 0);

        // Drop an untracked SillyTavern PNG onto disk AND delete KeptInSqlite's disk avatar.
        let ghost_png = write_character_data_to_png(
            PLACEHOLDER_AVATAR_PNG,
            &sample_card("GhostOnDisk", "untracked"),
        )
        .unwrap();
        std::fs::write(chars_dir.join("GhostOnDisk.png"), ghost_png).unwrap();
        std::fs::remove_file(chars_dir.join("KeptInSqlite.png")).unwrap();

        let listed_shallow = repo.find_all().await.unwrap();
        let filenames = repo.list_avatar_filenames().await.unwrap();

        assert_eq!(listed_shallow.len(), 1);
        assert_eq!(listed_shallow[0].avatar, "KeptInSqlite.png");
        assert_eq!(filenames, vec!["KeptInSqlite.png".to_string()]);

        assert!(matches!(
            repo.find_by_name("GhostOnDisk").await,
            Err(DomainError::NotFound(_))
        ));
        assert_eq!(
            repo.find_by_name("KeptInSqlite")
                .await
                .unwrap()
                .character
                .description,
            "authoritative"
        );
        // Export falls back cleanly to default avatar when disk avatar PNG is absent.
        let exported = repo
            .export_character_png_bytes("KeptInSqlite", &sample_card("KeptInSqlite", "exported"))
            .await
            .expect("export falls back to default avatar");
        assert!(read_character_data_from_png(&exported).is_ok());
    }

    #[tokio::test]
    async fn atomic_replace_updates_character_and_stores_pure_avatar_png() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );

        repo.create_with_avatar("HeroAtomic", &sample_card("HeroOld", "old"), None, None)
            .await
            .unwrap();

        let replacement_png = temp.path().join("incoming_hero.png");
        std::fs::write(
            &replacement_png,
            write_character_data_to_png(PLACEHOLDER_AVATAR_PNG, &sample_card("HeroNew", "new"))
                .unwrap(),
        )
        .unwrap();

        let replaced = repo
            .replace_character(&replacement_png, "HeroAtomic", "")
            .await
            .expect("replace succeeds atomically")
            .character;
        assert_eq!(replaced.name, "HeroNew");

        let quarantine_count: i64 = lib
            .read_async(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM schema_meta WHERE key LIKE 'character_replace_in_progress:%'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("Check quarantine markers", e))
            })
            .await
            .unwrap();
        assert_eq!(
            quarantine_count, 0,
            "SQLite sole-truth replace must never create quarantine markers"
        );

        let disk_bytes = std::fs::read(chars_dir.join("HeroAtomic.png")).unwrap();
        assert!(
            read_character_data_from_png(&disk_bytes).is_err(),
            "replaced disk PNG must be pure avatar with zero chara/ccv3 chunks"
        );
    }

    #[tokio::test]
    async fn legacy_v8_to_v9_migration_imports_disk_pngs_and_clears_obsolete_markers_idempotently()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        // 1. Legacy SillyTavern PNG on disk with no SQLite row yet.
        let legacy_bytes = write_character_data_to_png(
            PLACEHOLDER_AVATAR_PNG,
            &sample_card("LegacyCard", "from v8 disk"),
        )
        .unwrap();
        std::fs::write(chars_dir.join("LegacyCard.png"), &legacy_bytes).unwrap();

        // 2. Pure avatar PNG on disk without metadata (must be skipped silently).
        std::fs::write(chars_dir.join("PureOnly.png"), PLACEHOLDER_AVATAR_PNG).unwrap();

        // 3. Additional legacy disk PNGs alongside obsolete `character_replace_in_progress:*` rows.
        let crash_new_bytes = write_character_data_to_png(
            PLACEHOLDER_AVATAR_PNG,
            &sample_card("CrashNew", "recovered"),
        )
        .unwrap();
        std::fs::write(chars_dir.join("CrashHero.png"), &crash_new_bytes).unwrap();

        let unchanged_bytes = write_character_data_to_png(
            PLACEHOLDER_AVATAR_PNG,
            &sample_card("UnchangedHero", "intact"),
        )
        .unwrap();
        std::fs::write(chars_dir.join("UnchangedHero.png"), &unchanged_bytes).unwrap();

        lib.write_async(|conn| {
            conn.execute(
                "INSERT INTO schema_meta (key, value) VALUES
                    ('character_replace_in_progress:CrashHero', 'obsolete-sha-1'),
                    ('character_replace_in_progress:UnchangedHero', 'obsolete-sha-2')",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );

        let migrated = repo
            .migrate_legacy_disk_characters()
            .await
            .expect("v8->v9 migration succeeds");
        assert_eq!(migrated, 3);
        assert_eq!(
            repo.migrate_legacy_disk_characters()
                .await
                .expect("second migration call is no-op"),
            0
        );

        assert_eq!(
            repo.find_by_name("LegacyCard")
                .await
                .unwrap()
                .character
                .description,
            "from v8 disk"
        );
        assert!(matches!(
            repo.find_by_name("PureOnly").await,
            Err(DomainError::NotFound(_))
        ));
        assert_eq!(
            repo.find_by_name("CrashHero").await.unwrap().character.name,
            "CrashNew"
        );
        assert_eq!(
            repo.find_by_name("UnchangedHero")
                .await
                .unwrap()
                .character
                .name,
            "UnchangedHero"
        );

        let (flag, markers_left): (Option<String>, i64) = lib
            .read_async(|conn| {
                let flag = query_optional(
                    conn,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_CHARACTERS_SQLITE_TRUTH_MIGRATED],
                    |r| r.get(0),
                    "Read migrated flag",
                )?;
                let markers: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM schema_meta WHERE key LIKE 'character_replace_in_progress:%'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Count remaining quarantine markers", e))?;
                Ok((flag, markers))
            })
            .await
            .unwrap();
        assert_eq!(flag.as_deref(), Some("1"));
        assert_eq!(markers_left, 0);
    }

    /// R11-10 (P2-R10-03): When `DupHero_1.png` does not exist on disk but SQLite still holds
    /// a `characters` row for `DupHero_1.png`, `duplicate("DupHero")` MUST advance suffix past
    /// `DupHero_1` and allocate `DupHero_2.png`!
    #[tokio::test]
    async fn duplicate_skips_db_occupied_stem_and_allocates_next_suffix() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );

        let card = sample_card("DupHero", "original");
        repo.create_with_avatar("DupHero", &card, None, None)
            .await
            .unwrap();

        // Occupy `DupHero_1` ONLY in SQLite (`characters` table — NO `DupHero_1.png` on disk!).
        let orphan_card = sample_card("DupHero_1", "db-only row");
        lib.write_async(move |conn| {
            conn.execute(
                "INSERT INTO characters (
                    avatar, name, chat_stem, shallow_json, full_card_json,
                    png_size, png_mtime_ms, png_ctime_ms, updated_at_ms
                 ) VALUES ('DupHero_1.png', 'DupHero_1', NULL, '{}', ?1, 0, 1000, 1000, 1000)",
                [orphan_card],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert!(!chars_dir.join("DupHero_1.png").exists());

        let duplicated = repo
            .duplicate("DupHero")
            .await
            .expect("duplicate MUST skip DB-occupied DupHero_1 and allocate DupHero_2");
        assert_eq!(duplicated, "DupHero_2");
        assert!(chars_dir.join("DupHero_2.png").exists());
        assert!(!chars_dir.join("DupHero_1.png").exists());
    }

    /// R12-09 (Item G): Preserved filenames with leading/trailing whitespace MUST be rejected,
    /// and a DB-only character row with no disk PNG MUST still block preserved reuse!
    #[tokio::test]
    async fn preserved_import_rejects_unnormalized_whitespace_stem_and_db_occupied_owner() {
        assert!(matches!(
            normalize_preserved_file_stem(" Alice.png"),
            Err(DomainError::InvalidData(_))
        ));
        assert!(matches!(
            normalize_preserved_file_stem("Alice .png"),
            Err(DomainError::InvalidData(_))
        ));

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );

        let existing_card = sample_card("DbOnlyR12", "existing db row");
        lib.write_async(move |conn| {
            conn.execute(
                "INSERT INTO characters (
                    avatar, name, chat_stem, shallow_json, full_card_json,
                    png_size, png_mtime_ms, png_ctime_ms, updated_at_ms
                 ) VALUES ('DbOnlyR12.png', 'DbOnlyR12', NULL, '{}', ?1, 0, 1000, 1000, 1000)",
                [existing_card],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        assert!(repo.is_stem_occupied_in_db("DbOnlyR12").await.unwrap());
        assert!(repo.is_stem_occupied_in_db(" DbOnlyR12 ").await.unwrap());

        let import_json = temp.path().join("db_only_import.json");
        std::fs::write(&import_json, sample_card("DbOnlyR12", "new card")).unwrap();

        let ws_err = repo
            .import_character(&import_json, Some(" DbOnlyR12.png".to_string()))
            .await
            .expect_err("leading whitespace preserved filename MUST be rejected");
        assert!(matches!(ws_err, DomainError::InvalidData(_)));

        let conflict_err = repo
            .import_character(&import_json, Some("DbOnlyR12.png".to_string()))
            .await
            .expect_err("DB-only character row MUST reject preserved reuse with Conflict");
        assert!(matches!(conflict_err, DomainError::Conflict(_)));

        let auto_imported = repo
            .import_character(&import_json, None)
            .await
            .expect("auto import skips DB-occupied owner cleanly")
            .character;
        assert_ne!(auto_imported.avatar, "DbOnlyR12.png");
    }

    /// R12-10 (Item J): `duplicate` MUST return `DomainError::InvalidData` instead of panicking
    /// or wrapping around when a character stem ends in `_{usize::MAX}`!
    #[tokio::test]
    async fn duplicate_rejects_usize_max_suffix_overflow_without_panic() {
        let max_stem = format!("Alice_{}", usize::MAX);
        let parsed_err = SqliteCharacterRepository::duplicate_stem_base_and_start(&max_stem)
            .expect_err("usize::MAX suffix MUST return DomainError::InvalidData");
        assert!(matches!(parsed_err, DomainError::InvalidData(_)));

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        let dup_err = repo
            .duplicate(&max_stem)
            .await
            .expect_err("duplicate on usize::MAX suffix MUST return InvalidData without panic");
        assert!(matches!(dup_err, DomainError::InvalidData(_)));
    }

    fn make_solid_png(r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut img = image::RgbaImage::new(2, 2);
        for pixel in img.pixels_mut() {
            *pixel = image::Rgba([r, g, b, 255]);
        }
        let mut buf = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut buf);
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode solid png");
        buf
    }

    /// P1-02: Replace avatar publish failure must NEVER expose mixed `(metadata B + avatar A)`
    /// or re-grant old approvals; pre-commit staging failures leave A untouched, and post-commit
    /// publish failures block exports until disk recovery completes on restart.
    #[tokio::test]
    async fn replace_character_avatar_write_failure_prevents_mixed_state_and_recovers() {
        use crate::repositories::character_avatar_outbox::test_hooks::ScopedAvatarPublishFailure;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar.clone(),
            Arc::new(NoopAvatarProcessor),
        );

        let avatar_a = make_solid_png(200, 10, 10);
        let avatar_b = make_solid_png(10, 200, 20);
        assert_ne!(avatar_a, avatar_b);

        let card_a_path = temp.path().join("card_a.png");
        let card_b_path = temp.path().join("card_b.png");
        std::fs::write(
            &card_a_path,
            write_character_data_to_png(&avatar_a, &sample_card("Hero", "Card A")).unwrap(),
        )
        .unwrap();
        std::fs::write(
            &card_b_path,
            write_character_data_to_png(&avatar_b, &sample_card("Hero", "Card B")).unwrap(),
        )
        .unwrap();

        repo.import_character(&card_a_path, Some("Hero.png".to_string()))
            .await
            .expect("import Hero A");

        // Inject persistent publish failure for `Hero.png` AFTER SQLite commit point.
        let target_png = chars_dir.join("Hero.png");
        let _fail_guard = ScopedAvatarPublishFailure::persistent(
            target_png.clone(),
            "simulated target file write failure",
        );

        let replace_err = repo
            .replace_character(&card_b_path, "Hero", "")
            .await
            .expect_err("replace must report avatar publish failure");
        assert!(
            replace_err.to_string().contains("publish failure"),
            "{replace_err}"
        );

        // While publish remains blocked, repository reads, single export, AND archive export ALL
        // fail closed instead of exposing or exporting mixed `(Card B metadata + Avatar A pixels)`!
        assert!(
            repo.read_character_card_json("Hero").await.is_err(),
            "read_character_card_json MUST attempt recovery and fail closed while pending avatar B is unpublished"
        );
        assert!(
            repo.export_character_png_bytes("Hero", &sample_card("Hero", "Card B"))
                .await
                .is_err(),
            "export_character_png_bytes MUST fail closed while pending avatar B is unpublished"
        );
        assert!(
            export_character_structured_files(
                &lib,
                &chars_dir,
                &mut crate::test_support::VecStructuredExportSink::default(),
            )
            .is_err(),
            "export_character_structured_files MUST fail closed while pending avatar B is unpublished"
        );

        // Lift disk failure and simulate restart (fresh repository instance).
        drop(_fail_guard);
        let restarted_repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        restarted_repo
            .migrate_legacy_disk_characters()
            .await
            .expect("restart reconciles pending avatar B");

        // Disk avatar is now exact pure Avatar B, pending outbox is empty, and export is consistent B+B.
        let card_json_b = restarted_repo
            .read_character_card_json("Hero")
            .await
            .expect("read succeeds after restart recovery");
        let disk_after = std::fs::read(&target_png).unwrap();
        assert_eq!(
            disk_after,
            strip_character_data_from_png(&avatar_b).unwrap()
        );
        let exported = restarted_repo
            .export_character_png_bytes("Hero", &card_json_b)
            .await
            .expect("export succeeds after recovery");
        assert_eq!(
            strip_character_data_from_png(&exported).unwrap(),
            strip_character_data_from_png(&avatar_b).unwrap()
        );
        assert!(
            read_character_data_from_png(&exported)
                .unwrap()
                .contains("Card B")
        );
    }

    /// P1-02 / P1-03: Process crash right after SQLite commit (with pending write & delete in
    /// `pending_character_avatar_ops` and `META_CHARACTERS_SQLITE_TRUTH_MIGRATED = "1"`) recovers
    /// cleanly to consistent disk state upon restart.
    #[tokio::test]
    async fn post_commit_crash_pending_avatar_ops_recover_on_restart() {
        use crate::repositories::character_avatar_outbox::{
            enqueue_pending_avatar_delete_in_tx, enqueue_pending_avatar_write_in_tx,
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let old_avatar = make_solid_png(10, 10, 10);
        let new_avatar = make_solid_png(40, 180, 220);
        let stale_deleted_avatar = make_solid_png(99, 99, 99);
        std::fs::write(chars_dir.join("CrashHero.png"), &old_avatar).unwrap();
        std::fs::write(chars_dir.join("DeletedHero.png"), &stale_deleted_avatar).unwrap();

        {
            let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
            let card_json = sample_card("CrashHero", "Post-crash metadata");
            let decoded = decode_character(&card_json).unwrap();
            let row = SqliteCharacterRepository::build_db_row(
                &decoded,
                &card_json,
                "CrashHero.png",
                new_avatar.len() as i64,
                2_000,
                2_000,
            )
            .unwrap();
            lib.with_tx(|tx| {
                SqliteCharacterRepository::upsert_row_in_conn(tx, &row)?;
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, '1')",
                    [META_CHARACTERS_SQLITE_TRUTH_MIGRATED],
                )
                .map_err(|e| map_sqlite_error("set migrated flag", e))?;
                let _ =
                    enqueue_pending_avatar_write_in_tx(tx, "CrashHero.png", &new_avatar, 2_000)?;
                let _ = enqueue_pending_avatar_delete_in_tx(tx, "DeletedHero.png", 2_000)?;
                Ok(())
            })
            .unwrap();
            // Drop `lib` simulating abrupt process termination before disk publish ran.
        }

        // Restart: reopen SQLite & repository; startup migration replays all pending avatar ops.
        let reopened_lib = SqliteLibrary::open(temp.path()).expect("reopen sqlite");
        let restarted_repo = SqliteCharacterRepository::new(
            Arc::clone(&reopened_lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        restarted_repo
            .migrate_legacy_disk_characters()
            .await
            .expect("restart recovery succeeds");

        assert_eq!(
            std::fs::read(chars_dir.join("CrashHero.png")).unwrap(),
            new_avatar,
            "pending write must be published on restart"
        );
        assert!(
            !chars_dir.join("DeletedHero.png").exists(),
            "pending delete must remove stale avatar on restart"
        );
        let pending_left: i64 = reopened_lib
            .with_read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM pending_character_avatar_ops",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count pending ops", e))
            })
            .unwrap();
        assert_eq!(pending_left, 0);
    }

    /// P1-05: Transient filesystem I/O errors during first v9 character migration MUST abort
    /// the global completion marker so the character is migrated once access is restored, while
    /// provably pure avatars and corrupt cards remain non-blocking.
    #[cfg(unix)]
    #[tokio::test]
    async fn v9_migration_transient_io_error_aborts_marker_and_retries_after_recovery() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let locked_png = chars_dir.join("TransientHero.png");
        let card_png = write_character_data_to_png(
            PLACEHOLDER_AVATAR_PNG,
            &sample_card("TransientHero", "must not disappear"),
        )
        .unwrap();
        std::fs::write(&locked_png, &card_png).unwrap();
        // Also place a valid pure avatar and a corrupt non-PNG file to verify both are handled cleanly.
        std::fs::write(chars_dir.join("PureOnly.png"), PLACEHOLDER_AVATAR_PNG).unwrap();
        std::fs::write(chars_dir.join("Corrupt.png"), b"not-a-valid-png").unwrap();

        std::fs::set_permissions(&locked_png, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Skip only if process is running as root where mode 000 is still readable.
        let actually_unreadable = std::fs::File::open(&locked_png).is_err();
        if !actually_unreadable {
            std::fs::set_permissions(&locked_png, std::fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );

        let err = repo
            .migrate_legacy_disk_characters()
            .await
            .expect_err("transient unreadable character PNG MUST abort v9 migration");
        assert!(matches!(err, DomainError::InternalError(_)), "{err:?}");
        assert_eq!(
            lib.get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED).unwrap(),
            None,
            "migration completion marker MUST NOT be written when I/O failed"
        );

        // Restore readability and retry migration.
        std::fs::set_permissions(&locked_png, std::fs::Permissions::from_mode(0o644)).unwrap();
        let migrated = repo
            .migrate_legacy_disk_characters()
            .await
            .expect("retry migration succeeds once file is readable");
        assert_eq!(migrated, 1);
        assert_eq!(
            lib.get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED)
                .unwrap()
                .as_deref(),
            Some("1")
        );

        let loaded = repo
            .find_by_name("TransientHero")
            .await
            .expect("migrated character is queryable after retry")
            .character;
        assert_eq!(loaded.description, "must not disappear");
        assert!(
            read_character_data_from_png(&std::fs::read(&locked_png).unwrap()).is_err(),
            "migrated disk PNG must be stripped to pure avatar"
        );
        assert!(
            chars_dir.join("Corrupt.png").is_file(),
            "corrupt file must be preserved untouched on disk"
        );
    }

    /// P2-01: Legacy v9 migration AND rename both ensure physical disk avatars contain zero
    /// `chara`/`ccv3` text chunks while SQLite retains the full character card.
    #[tokio::test]
    async fn legacy_v9_migration_and_rename_strip_disk_png_chunks_while_keeping_sqlite_card() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let legacy_png = write_character_data_to_png(
            &make_solid_png(120, 60, 200),
            &sample_card("OldHero", "Full legacy card"),
        )
        .unwrap();
        std::fs::write(chars_dir.join("OldHero.png"), &legacy_png).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        assert_eq!(repo.migrate_legacy_disk_characters().await.unwrap(), 1);

        let stripped_disk = std::fs::read(chars_dir.join("OldHero.png")).unwrap();
        assert!(
            read_text_chunks_from_png(&stripped_disk)
                .unwrap()
                .iter()
                .all(|c| !c.keyword.eq_ignore_ascii_case("chara")
                    && !c.keyword.eq_ignore_ascii_case("ccv3")),
            "v9 migration must strip chara/ccv3 chunks from disk PNG"
        );

        // Even if an external file somehow left metadata on disk before rename, rename strips it too.
        std::fs::write(chars_dir.join("OldHero.png"), &legacy_png).unwrap();
        let renamed = repo.rename("OldHero", "NewHero").await.unwrap();
        assert_eq!(renamed, "NewHero");
        let renamed_disk = std::fs::read(chars_dir.join("NewHero.png")).unwrap();
        assert!(
            read_character_data_from_png(&renamed_disk).is_err(),
            "rename must not carry legacy chara/ccv3 chunks into target PNG"
        );
        assert!(
            repo.read_character_card_json("NewHero")
                .await
                .unwrap()
                .contains("Full legacy card")
        );
    }

    /// P2-02: Uppercase/mixed-case `.PNG` / `.Png` character files normalize to canonical `.png`
    /// consistently across repository lookup, backup export, and Sync scan/read, and conflicting
    /// case-variant keys fail with Conflict instead of silently overwriting.
    #[tokio::test]
    async fn uppercase_png_extension_normalizes_consistently_across_repo_backup_and_sync_and_rejects_collisions()
     {
        use crate::SqliteSyncProjection;
        use tt_ports::sync::SyncPrimaryStorageProjection;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let avatar_pixels = make_solid_png(30, 140, 250);
        let card_png = write_character_data_to_png(
            &avatar_pixels,
            &sample_card("UpperHero", "Uppercase extension card"),
        )
        .unwrap();
        std::fs::write(chars_dir.join("UpperHero.PNG"), &card_png).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar.clone(),
            Arc::new(NoopAvatarProcessor),
        );
        assert_eq!(repo.migrate_legacy_disk_characters().await.unwrap(), 1);

        // Exact directory filename must now be canonical lowercase `.png` and pure avatar.
        let entries: Vec<String> = std::fs::read_dir(&chars_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["UpperHero.png".to_string()]);
        assert_eq!(
            std::fs::read(chars_dir.join("UpperHero.png")).unwrap(),
            strip_character_data_from_png(&avatar_pixels).unwrap()
        );

        // Repository query, backup export, and Sync scan/read are 100% consistent!
        let found = repo.find_by_name("UpperHero").await.unwrap().character;
        assert_eq!(found.avatar, "UpperHero.png");
        assert_eq!(found.description, "Uppercase extension card");

        let mut backup_sink = crate::test_support::VecStructuredExportSink::default();
        export_character_structured_files(&lib, &chars_dir, &mut backup_sink).unwrap();
        let backup_files = backup_sink.entries;
        assert_eq!(backup_files.len(), 1);
        assert_eq!(backup_files[0].0, "characters/UpperHero.png");
        assert_eq!(
            strip_character_data_from_png(&backup_files[0].1).unwrap(),
            strip_character_data_from_png(&avatar_pixels).unwrap()
        );

        let proj =
            SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());
        assert!(proj.owns_sync_path("default-user/characters/UpperHero.png"));
        assert!(!proj.owns_sync_path("default-user/characters/UpperHero/smile.png"));
        let scanned = proj
            .scan_selected_metadata(&|rel| rel.starts_with("_lumen/records/characters/"), true)
            .unwrap();
        assert_eq!(scanned.len(), 1);
        assert_eq!(
            scanned[0].relative_path,
            crate::sqlite_sync_projection::encode_character_sync_path("UpperHero.png")
        );
        let read_back = proj
            .read_projected_file(&scanned[0].relative_path, true)
            .unwrap()
            .expect("read_projected_file must find scanned entry");
        assert_eq!(read_back.bytes.len() as u64, scanned[0].size_bytes);

        // Collision check: conflicting `Dup.png` + `Dup.PNG` rows in SQLite MUST fail with Conflict.
        let temp_conflict = tempfile::tempdir().expect("tempdir conflict");
        let conflict_lib = SqliteLibrary::open(temp_conflict.path()).expect("open conflict db");
        let conflict_chars = temp_conflict.path().join("default-user").join("characters");
        std::fs::create_dir_all(&conflict_chars).unwrap();
        conflict_lib
            .with_tx(|tx| {
                for avatar in ["Dup.png", "Dup.PNG"] {
                    let card = sample_card("Dup", avatar);
                    let decoded = decode_character(&card).unwrap();
                    let row = SqliteCharacterRepository::build_db_row(
                        &decoded, &card, avatar, 10, 1000, 1000,
                    )?;
                    SqliteCharacterRepository::upsert_row_in_conn(tx, &row)?;
                }
                Ok(())
            })
            .unwrap();
        let conflict_repo = SqliteCharacterRepository::new(
            Arc::clone(&conflict_lib),
            conflict_chars,
            temp_conflict.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        let conflict_err = conflict_repo
            .migrate_legacy_disk_characters()
            .await
            .expect_err("case-variant SQLite collision MUST return Conflict, never overwrite");
        assert!(
            matches!(conflict_err, DomainError::Conflict(_)),
            "{conflict_err:?}"
        );
    }

    /// R2-P1-04: After startup (`repo.migrated_checked == true`), if new metadata B is committed
    /// to SQLite while pending avatar B fails to publish, outbound Sync scan as well as
    /// `duplicate` and `rename` on the SAME repository instance WITHOUT restarting MUST fail
    /// closed instead of copying stale avatar A.
    #[tokio::test]
    async fn sync_publish_failure_blocks_same_process_duplicate_and_rename_without_restart() {
        use crate::SqliteSyncProjection;
        use crate::repositories::character_avatar_outbox::test_hooks::ScopedAvatarPublishFailure;
        use tt_ports::sync::SyncPrimaryStorageProjection;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        let proj =
            SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());

        let avatar_a = make_solid_png(220, 10, 10);
        let avatar_b = make_solid_png(10, 220, 20);
        let pure_avatar_b = strip_character_data_from_png(&avatar_b).unwrap();
        let card_a_file = temp.path().join("alice_a.png");
        std::fs::write(
            &card_a_file,
            write_character_data_to_png(&avatar_a, &sample_card("Alice", "Version A")).unwrap(),
        )
        .unwrap();
        repo.import_character(&card_a_file, Some("Alice.png".to_string()))
            .await
            .expect("initial import sets repo.migrated_checked = true");
        assert!(repo.migrated_checked.load(Ordering::Acquire));

        // Commit Version B via Policy v2 LREC metadata upsert + pending avatar B outbox write
        // while `Alice.png` disk publish fails persistently!
        let mutation_b =
            build_character_lrec_mutation("Alice.png", &sample_card("Alice", "Version B"), 9_999);
        let _fail_alice = ScopedAvatarPublishFailure::persistent(
            chars_dir.join("Alice.png"),
            "sync avatar publish blocked",
        );
        proj.apply_mutations(&[mutation_b], true)
            .expect("Policy v2 LREC metadata upsert commits to SQLite");
        lib.with_tx(|tx| {
            enqueue_pending_avatar_write_in_tx(tx, "Alice.png", &pure_avatar_b, 9_999)
        })
        .expect("enqueue pending avatar B");
        assert!(
            proj.scan_selected_metadata(&|rel| rel.starts_with("_lumen/records/characters/"), true)
                .is_err(),
            "outbound Sync scan MUST fail closed when pending avatar publish is blocked"
        );

        // WITHOUT restarting or recreating `repo`, both `duplicate` and `rename` MUST fail closed!
        assert!(
            repo.duplicate("Alice").await.is_err(),
            "same-process duplicate MUST fail closed when avatar publish is pending"
        );
        assert!(
            !chars_dir.join("Alice_1.png").exists(),
            "failed duplicate must not persist a stale-avatar copy"
        );
        assert!(
            repo.rename("Alice", "AliceRenamed").await.is_err(),
            "same-process rename MUST fail closed when avatar publish is pending"
        );
        assert!(
            !chars_dir.join("AliceRenamed.png").exists(),
            "failed rename must not move stale avatar A to new filename"
        );

        // Once disk recovers, same-process `duplicate` automatically reconciles Avatar B first
        // and produces a 100% consistent `(Version B metadata + Avatar B pixels)` copy!
        drop(_fail_alice);
        let dup = repo
            .duplicate("Alice")
            .await
            .expect("duplicate succeeds and auto-recovers after disk failure clears");
        assert_eq!(
            repo.find_by_name(&dup).await.unwrap().character.description,
            "Version B"
        );
        assert_eq!(
            std::fs::read(chars_dir.join(format!("{dup}.png"))).unwrap(),
            pure_avatar_b
        );
        assert_eq!(
            proj.scan_selected_metadata(&|rel| rel.starts_with("_lumen/records/characters/"), true)
                .unwrap()
                .len(),
            2
        );
    }

    /// R2-P1-05 Branch A: Directory-level metadata I/O failure on `characters_dir` MUST abort
    /// v9 migration without setting `characters_sqlite_truth_migrated_v9 = 1`, allowing full
    /// recovery once directory access is restored.
    #[cfg(unix)]
    #[tokio::test]
    async fn v9_migration_unreadable_characters_dir_aborts_marker_and_retries() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let default_user = temp.path().join("default-user");
        let chars_dir = default_user.join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let card_png = write_character_data_to_png(
            PLACEHOLDER_AVATAR_PNG,
            &sample_card("DirLockedHero", "Must survive directory error"),
        )
        .unwrap();
        std::fs::write(chars_dir.join("DirLockedHero.png"), &card_png).unwrap();

        // Remove execute/search bit on parent `default-user` so `fs::metadata(&chars_dir)`
        // returns `PermissionDenied` (which `Path::is_dir()` previously swallowed as `false`!).
        std::fs::set_permissions(&default_user, std::fs::Permissions::from_mode(0o000)).unwrap();
        let metadata_blocked = std::fs::metadata(&chars_dir).is_err();
        if !metadata_blocked {
            std::fs::set_permissions(&default_user, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            return;
        }

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        let err = repo
            .migrate_legacy_disk_characters()
            .await
            .expect_err("directory metadata I/O failure MUST abort v9 migration");
        assert!(matches!(err, DomainError::InternalError(_)), "{err:?}");
        assert_eq!(
            lib.get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED).unwrap(),
            None,
            "migration completion marker MUST NOT be written on directory metadata failure"
        );

        std::fs::set_permissions(&default_user, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(repo.migrate_legacy_disk_characters().await.unwrap(), 1);
        assert_eq!(
            repo.find_by_name("DirLockedHero")
                .await
                .unwrap()
                .character
                .description,
            "Must survive directory error"
        );
    }

    /// R2-P1-05 Branch B: When SQLite already holds card A and a legacy disk PNG has the EXACT
    /// same `(png_size, png_mtime_ms)` as SQLite's cached row BUT contains DIFFERENT card JSON B,
    /// v9 migration MUST retain the original disk PNG unstripped instead of silently destroying B.
    #[tokio::test]
    async fn v9_migration_same_size_same_mtime_different_card_json_is_retained_unstripped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let card_a = sample_card("SameSizeHero", "DESC_AAAA_1111");
        let card_b = sample_card("SameSizeHero", "DESC_BBBB_2222");
        assert_eq!(card_a.len(), card_b.len());

        let png_b = write_character_data_to_png(PLACEHOLDER_AVATAR_PNG, &card_b).unwrap();
        let disk_path = chars_dir.join("SameSizeHero.png");
        std::fs::write(&disk_path, &png_b).unwrap();
        let (png_size, png_mtime_ms, png_ctime_ms) =
            SqliteCharacterRepository::stat_png(&disk_path)
                .await
                .unwrap();

        // Pre-seed SQLite with card A claiming the EXACT same `(png_size, png_mtime_ms)`!
        let decoded_a = decode_character(&card_a).unwrap();
        let row_a = SqliteCharacterRepository::build_db_row(
            &decoded_a,
            &card_a,
            "SameSizeHero.png",
            png_size,
            png_mtime_ms,
            png_ctime_ms,
        )
        .unwrap();
        lib.with_tx(|tx| SqliteCharacterRepository::upsert_row_in_conn(tx, &row_a))
            .unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        repo.migrate_legacy_disk_characters()
            .await
            .expect("migration completes while safely retaining conflicting disk PNG");

        // Disk PNG MUST still contain card B untouched (NOT stripped!).
        let disk_after = std::fs::read(&disk_path).unwrap();
        let disk_card_after = read_character_data_from_png(&disk_after)
            .expect("conflicting same-size/same-mtime disk PNG MUST NOT be stripped");
        assert!(
            disk_card_after.contains("DESC_BBBB_2222"),
            "original disk card B must be preserved intact on disk"
        );
    }

    /// R2-P2-02: If the source disk avatar PNG is corrupt and `strip_character_data_from_png`
    /// fails during `rename`, rename MUST fail explicitly instead of silently copying unverified
    /// raw bytes into the renamed character file.
    #[tokio::test]
    async fn rename_rejects_corrupt_source_avatar_png_instead_of_copying_raw_bytes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        repo.create_with_avatar(
            "CorruptRename",
            &sample_card("CorruptRename", "ok"),
            None,
            None,
        )
        .await
        .unwrap();

        // Corrupt the on-disk avatar PNG so `strip_character_data_from_png` fails.
        std::fs::write(chars_dir.join("CorruptRename.png"), b"NOT_A_PNG_STREAM").unwrap();

        let err = repo
            .rename("CorruptRename", "CorruptRenamed")
            .await
            .expect_err("rename MUST fail explicitly when avatar PNG stripping fails");
        assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");
        assert!(
            !chars_dir.join("CorruptRenamed.png").exists(),
            "corrupt raw bytes must not be copied to renamed target"
        );
        assert!(repo.find_by_name("CorruptRename").await.is_ok());
    }

    /// D3-R4-01 (R3-P1-01): Even when Sync concurrently replaces AND publishes the source
    /// character (A -> B, clearing the outbox) right after `duplicate` takes its snapshot,
    /// the duplicated copy MUST remain a strictly coherent single version (complete A+A or
    /// complete B+B — NEVER mixed `metadata A + avatar B`)!
    #[tokio::test]
    async fn duplicate_concurrent_sync_replace_never_produces_mixed_metadata_and_avatar() {
        use crate::SqliteSyncProjection;
        use tt_ports::sync::SyncPrimaryStorageProjection;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let avatar_a = make_solid_png(220, 20, 20);
        let avatar_b = make_solid_png(20, 220, 20);
        assert_ne!(avatar_a, avatar_b);
        let pure_avatar_b = strip_character_data_from_png(&avatar_b).unwrap();

        let card_a_file = temp.path().join("src_a.png");
        std::fs::write(
            &card_a_file,
            write_character_data_to_png(&avatar_a, &sample_card("DupRace", "Version A")).unwrap(),
        )
        .unwrap();

        let proj =
            SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());
        let mutation_b = build_character_lrec_mutation(
            "DupRace.png",
            &sample_card("DupRace", "Version B"),
            8_888,
        );

        let mut repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        repo.import_character(&card_a_file, Some("DupRace.png".to_string()))
            .await
            .expect("import Version A");

        // Right after `duplicate` takes its atomic snapshot (and BEFORE committing the copy),
        // LT-Sync Policy v2 replaces the pure disk avatar PNG + applies the LREC metadata record
        // for `DupRace.png` to Version B (leaving Outbox empty).
        let chars_dir_hook = chars_dir.clone();
        repo.after_duplicate_snapshot_hook = Some(Arc::new(move || {
            std::fs::write(chars_dir_hook.join("DupRace.png"), &pure_avatar_b)
                .expect("concurrent LT-Sync writes pure avatar B");
            proj.apply_mutations(std::slice::from_ref(&mutation_b), true)
                .expect("concurrent Policy v2 LREC replace succeeds");
        }));

        let dup = repo
            .duplicate("DupRace")
            .await
            .expect("duplicate finishes with coherent Version A snapshot");

        // Source is now complete Version B (metadata B + avatar B).
        assert_eq!(
            repo.find_by_name("DupRace")
                .await
                .unwrap()
                .character
                .description,
            "Version B"
        );
        assert_eq!(
            std::fs::read(chars_dir.join("DupRace.png")).unwrap(),
            strip_character_data_from_png(&avatar_b).unwrap()
        );

        // Duplicated copy MUST be complete Version A (metadata A + avatar A) — NEVER mixed A+B!
        assert_eq!(
            repo.find_by_name(&dup).await.unwrap().character.description,
            "Version A"
        );
        assert_eq!(
            std::fs::read(chars_dir.join(format!("{dup}.png"))).unwrap(),
            strip_character_data_from_png(&avatar_a).unwrap(),
            "duplicated copy MUST pair Version A metadata strictly with Version A avatar"
        );
    }

    /// D3-R4-02 (R3-P1-02): If a concurrent Sync creates target character `Bob` after `rename`
    /// stages its temp avatar and before Rename's SQLite tx begins, Rename MUST fail with Conflict
    /// and MUST NEVER delete or overwrite Sync's legitimate `Bob.png` avatar!
    #[tokio::test]
    async fn rename_conflict_with_concurrent_sync_target_creation_preserves_sync_avatar() {
        use crate::SqliteSyncProjection;
        use tt_ports::sync::SyncPrimaryStorageProjection;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let avatar_alice = make_solid_png(220, 40, 40);
        let avatar_bob_sync = make_solid_png(40, 80, 240);
        assert_ne!(avatar_alice, avatar_bob_sync);
        let pure_avatar_bob = strip_character_data_from_png(&avatar_bob_sync).unwrap();

        let alice_file = temp.path().join("alice.png");
        std::fs::write(
            &alice_file,
            write_character_data_to_png(&avatar_alice, &sample_card("Alice", "Alice card"))
                .unwrap(),
        )
        .unwrap();

        let proj =
            SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());
        let bob_mutation = build_character_lrec_mutation(
            "Bob.png",
            &sample_card("Bob", "Sync-created Bob"),
            9_001,
        );

        let mut repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        repo.import_character(&alice_file, Some("Alice.png".to_string()))
            .await
            .unwrap();

        // Inject concurrent LT-Sync Policy v2 creating `Bob` (pure disk PNG + LREC metadata)
        // right after Rename pre-stages its private temp file and BEFORE Rename's SQLite tx begins.
        let chars_dir_hook = chars_dir.clone();
        repo.before_rename_sql_hook = Some(Arc::new(move || {
            std::fs::write(chars_dir_hook.join("Bob.png"), &pure_avatar_bob)
                .expect("concurrent LT-Sync writes pure Bob.png");
            proj.apply_mutations(std::slice::from_ref(&bob_mutation), true)
                .expect("concurrent Policy v2 LREC creates Bob metadata");
        }));

        let err = repo
            .rename_to_exact_stem("Alice", "Bob", "Bob")
            .await
            .expect_err("rename to target concurrently created by Sync MUST fail with Conflict");
        assert!(matches!(err, DomainError::Conflict(_)), "{err:?}");

        // Both Alice AND Sync's Bob (including Bob's exact physical avatar PNG!) MUST survive untouched!
        assert_eq!(
            repo.find_by_name("Alice")
                .await
                .unwrap()
                .character
                .description,
            "Alice card"
        );
        assert_eq!(
            std::fs::read(chars_dir.join("Alice.png")).unwrap(),
            strip_character_data_from_png(&avatar_alice).unwrap()
        );
        assert_eq!(
            repo.find_by_name("Bob")
                .await
                .unwrap()
                .character
                .description,
            "Sync-created Bob"
        );
        assert_eq!(
            std::fs::read(chars_dir.join("Bob.png")).unwrap(),
            strip_character_data_from_png(&avatar_bob_sync).unwrap(),
            "failed Rename MUST NOT delete or overwrite Sync's legitimate Bob.png avatar!"
        );
    }

    /// D3-R4-03 (R3-P1-03): If the disk PNG is externally replaced with unmigrated card B AFTER
    /// v9 migration reads & classifies card A (before stripping overwrites disk), the strip
    /// precondition detects the SHA-256 mismatch, reports `Conflict`, and preserves card B's
    /// full metadata intact on disk without stripping it!
    #[tokio::test]
    async fn v9_migration_external_replacement_before_strip_preserves_new_card_and_reports_conflict()
     {
        use crate::repositories::character_avatar_outbox::test_hooks::ScopedBeforePublishHook;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let png_a = write_character_data_to_png(
            &make_solid_png(100, 100, 100),
            &sample_card("MigRace", "Original Card A"),
        )
        .unwrap();
        let png_b = write_character_data_to_png(
            &make_solid_png(20, 200, 240),
            &sample_card("MigRace", "Externally Replaced Card B"),
        )
        .unwrap();
        let disk_path = chars_dir.join("MigRace.png");
        std::fs::write(&disk_path, &png_a).unwrap();

        // Simulate external process replacing `MigRace.png` with Card B right after migration
        // classifies & commits Card A and right before the pure-avatar strip touches disk!
        let hook_path = disk_path.clone();
        let hook_png_b = png_b.clone();
        let _hook = ScopedBeforePublishHook::install(disk_path.clone(), move |_seq| {
            std::fs::write(&hook_path, &hook_png_b).expect("external replacement writes Card B");
        });

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        let err = repo.migrate_legacy_disk_characters().await.expect_err(
            "migration strip MUST detect external file replacement and report Conflict",
        );
        assert!(matches!(err, DomainError::Conflict(_)), "{err:?}");

        // Card B MUST still be completely intact on disk with its embedded character metadata!
        let surviving = std::fs::read(&disk_path).unwrap();
        assert_eq!(surviving, png_b);
        let surviving_card = read_character_data_from_png(&surviving)
            .expect("unmigrated Card B metadata MUST NOT be stripped from disk");
        assert!(surviving_card.contains("Externally Replaced Card B"));

        // Migration completion flag MUST NOT be prematurely set after conflict, so next retry
        // re-scans and imports Card B cleanly (R4-P1-04).
        let migrated_flag = lib
            .get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED)
            .expect("check migration flag");
        assert_ne!(migrated_flag.as_deref(), Some("1"));
        drop(_hook);

        repo.migrate_legacy_disk_characters()
            .await
            .expect("retry after conflict imports Card B and completes migration");
        assert_eq!(
            repo.find_by_name("MigRace")
                .await
                .unwrap()
                .character
                .description,
            "Externally Replaced Card B"
        );
        assert_eq!(
            lib.get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED)
                .expect("check completed migration flag")
                .as_deref(),
            Some("1")
        );
    }

    /// D3-R5-03 (R4-P1-03): After Rename acquires its source snapshot, if Sync updates the source
    /// character with IDENTICAL card JSON, IDENTICAL `modified_ms`, and DIFFERENT avatar pixels
    /// (and finishes publishing, clearing the outbox), Rename's CAS MUST reject the stale snapshot
    /// via monotonic internal `characters.revision` and preserve the newly synced avatar!
    #[tokio::test]
    async fn rename_rejects_stale_snapshot_when_sync_changes_only_avatar_with_same_json_and_mtime()
    {
        use crate::SqliteSyncProjection;
        use tt_ports::sync::SyncPrimaryStorageProjection;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let avatar_a = make_solid_png(220, 30, 30);
        let avatar_b = make_solid_png(30, 220, 180);
        assert_ne!(avatar_a, avatar_b);
        let pure_avatar_a = strip_character_data_from_png(&avatar_a).unwrap();
        let pure_avatar_b = strip_character_data_from_png(&avatar_b).unwrap();

        let identical_card_json = sample_card("Alice", "Identical Card Metadata");
        let identical_mtime_ms = 10_000u64;
        let mutation_a =
            build_character_lrec_mutation("Alice.png", &identical_card_json, identical_mtime_ms);
        let mutation_b =
            build_character_lrec_mutation("Alice.png", &identical_card_json, identical_mtime_ms);

        let proj =
            SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());

        // Seed initial Alice via Policy v2 (pure disk PNG + LREC metadata) with `modified_ms = 10_000`.
        std::fs::write(chars_dir.join("Alice.png"), &pure_avatar_a).unwrap();
        proj.apply_mutations(&[mutation_a], true)
            .expect("seed Alice with avatar A");

        let mut repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        // Mark migration complete so rename exercises steady-state snapshot + CAS path.
        repo.migrate_legacy_disk_characters().await.unwrap();

        let proj_hook =
            SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());
        let chars_dir_hook = chars_dir.clone();
        // Right after Rename captures snapshot A (and BEFORE Rename's SQLite tx), LT-Sync Policy v2
        // updates Alice with IDENTICAL JSON, IDENTICAL `modified_ms = 10_000`, and DIFFERENT pure
        // disk avatar B (bumping monotonic internal `characters.revision` and refreshing disk stats).
        repo.before_rename_sql_hook = Some(Arc::new(move || {
            std::fs::write(chars_dir_hook.join("Alice.png"), &pure_avatar_b)
                .expect("concurrent LT-Sync writes pure avatar B");
            proj_hook
                .apply_mutations(std::slice::from_ref(&mutation_b), true)
                .expect("concurrent Policy v2 LREC upsert bumps revision");
        }));

        let err = repo
            .rename_to_exact_stem("Alice", "AliceRenamed", "AliceRenamed")
            .await
            .expect_err(
                "rename MUST reject stale snapshot after avatar-only same-mtime Sync update",
            );
        assert!(matches!(err, DomainError::Conflict(_)), "{err:?}");

        // Alice's latest synced avatar B MUST remain untouched on disk, and target MUST NOT exist!
        assert_eq!(
            std::fs::read(chars_dir.join("Alice.png")).unwrap(),
            strip_character_data_from_png(&avatar_b).unwrap(),
            "latest synced avatar B MUST be preserved untouched"
        );
        assert!(
            !chars_dir.join("AliceRenamed.png").exists(),
            "rejected stale rename MUST NOT publish stale avatar A to AliceRenamed.png"
        );
        assert!(repo.find_by_name("AliceRenamed").await.is_err());
    }

    /// D3-R5-04 (R4-P1-04): If an external process creates a brand-new unmigrated Card B at
    /// `target_path` STRICTLY AFTER migration SHA-256 verification succeeds and BEFORE the final
    /// publish step, atomic no-overwrite `hard_link` publish MUST refuse to overwrite Card B,
    /// return `Conflict`, leave `META_CHARACTERS_SQLITE_TRUTH_MIGRATED` unset, and allow the next
    /// startup/retry to cleanly import and strip Card B!
    #[tokio::test]
    async fn v9_migration_external_replacement_after_verify_before_publish_preserves_new_card_and_recovers()
     {
        use crate::repositories::character_avatar_outbox::test_hooks::ScopedAfterMigrationVerifyHook;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let avatar_a = make_solid_png(110, 90, 80);
        let avatar_b = make_solid_png(20, 140, 250);
        let png_a =
            write_character_data_to_png(&avatar_a, &sample_card("MigWindow", "Legacy Card A"))
                .unwrap();
        let png_b = write_character_data_to_png(
            &avatar_b,
            &sample_card("MigWindow", "External Window Card B"),
        )
        .unwrap();
        let disk_path = chars_dir.join("MigWindow.png");
        std::fs::write(&disk_path, &png_a).unwrap();

        // Fire STRICTLY AFTER atomic claim + SHA-256 verification succeeded, right before
        // `hard_link(staged_pure_path, target_path)` publishes the stripped pure avatar!
        let hook_path = disk_path.clone();
        let hook_png_b = png_b.clone();
        let _hook = ScopedAfterMigrationVerifyHook::install(disk_path.clone(), move || {
            std::fs::write(&hook_path, &hook_png_b)
                .expect("external process writes brand-new unmigrated Card B");
        });

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        let err = repo.migrate_legacy_disk_characters().await.expect_err(
            "migration publish MUST detect concurrent external file created after verify and fail with Conflict",
        );
        assert!(matches!(err, DomainError::Conflict(_)), "{err:?}");

        // 1. External unmigrated Card B MUST survive byte-for-byte untouched on disk!
        let surviving = std::fs::read(&disk_path).unwrap();
        assert_eq!(surviving, png_b);
        let surviving_card = read_character_data_from_png(&surviving)
            .expect("unmigrated Card B metadata MUST survive intact on disk");
        assert!(surviving_card.contains("External Window Card B"));

        // 2. Migration completion flag MUST remain unset so next startup/retry recovers Card B!
        assert_ne!(
            lib.get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED)
                .expect("read migration flag")
                .as_deref(),
            Some("1"),
            "migration flag MUST NOT be committed after a strip conflict"
        );
        drop(_hook);

        // 3. Simulated next startup/retry cleanly imports Card B into SQLite, strips it to pure
        //    avatar B on disk, and only then commits `META_CHARACTERS_SQLITE_TRUTH_MIGRATED = 1`!
        repo.migrate_legacy_disk_characters()
            .await
            .expect("retry migration recovers Card B cleanly");
        assert_eq!(
            repo.find_by_name("MigWindow")
                .await
                .unwrap()
                .character
                .description,
            "External Window Card B"
        );
        assert_eq!(
            std::fs::read(&disk_path).unwrap(),
            strip_character_data_from_png(&avatar_b).unwrap(),
            "post-recovery disk avatar MUST be stripped pure avatar B"
        );
        assert_eq!(
            lib.get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED)
                .expect("read migration flag after recovery")
                .as_deref(),
            Some("1")
        );
    }

    /// D3-R6-01 (R5-P1-01): Simulates an extension-normalization migration (`Alice.PNG` ->
    /// `Alice.png`) crashing STRICTLY AFTER `hard_link` publishes pure `Alice.png` and BEFORE
    /// SQLite confirms deletion of `pending_character_avatar_ops` or removes the migration claim
    /// files. Startup recovery on reopen MUST:
    /// - preserve SQLite character metadata and pure `Alice.png`;
    /// - NOT recreate `Alice.PNG` (eliminating dual-file collision on case-sensitive FS);
    /// - clear the confirmed pending op and claim files;
    /// - commit `META_CHARACTERS_SQLITE_TRUTH_MIGRATED = "1"`;
    /// - remain idempotent with zero conflicts on subsequent restarts.
    ///
    /// Also verifies the other two crash-recovery truth-table branches:
    /// - unproven/conflicting canonical file (`Alice.png` replaced by external Card B while
    ///   `Alice.PNG` claim exists) -> preserves BOTH `Alice.png` AND claim untouched, returns
    ///   `Conflict`, never recreates `Alice.PNG`;
    /// - pre-publish crash (neither `Alice.PNG` nor `Alice.png` exists on disk, claim intact) ->
    ///   restores `Alice.PNG` cleanly and completes migration to pure `Alice.png`.
    #[tokio::test]
    async fn v9_migration_extension_normalization_post_publish_crash_recovers_without_dual_file_collision()
     {
        use crate::repositories::character_avatar_outbox::test_hooks::ScopedPostPublishCrashHook;
        use std::collections::BTreeSet;

        fn exact_dir_names(dir: &Path) -> BTreeSet<String> {
            std::fs::read_dir(dir)
                .expect("read dir")
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        }

        // --- Branch 1 (D3-R6-01 primary): Crash AFTER publishing `Alice.png`, BEFORE outbox
        //     confirmation and claim cleanup ---
        {
            let temp = tempfile::tempdir().expect("tempdir");
            let chars_dir = temp.path().join("default-user").join("characters");
            let default_avatar = temp.path().join("default_avatar.png");
            std::fs::create_dir_all(&chars_dir).unwrap();
            std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

            let raw_avatar = make_solid_png(60, 180, 230);
            let pure_avatar = strip_character_data_from_png(&raw_avatar).unwrap();
            let card_png = write_character_data_to_png(
                &raw_avatar,
                &sample_card("Alice", "Uppercase Extension Crash Recovery"),
            )
            .unwrap();
            std::fs::write(chars_dir.join("Alice.PNG"), &card_png).unwrap();
            assert!(exact_dir_names(&chars_dir).contains("Alice.PNG"));

            {
                let lib = SqliteLibrary::open(temp.path()).expect("open sqlite initial");
                let _crash = ScopedPostPublishCrashHook::install(
                    chars_dir.join("Alice.png"),
                    "simulated SIGKILL after hard_link publish",
                );
                let repo = SqliteCharacterRepository::new(
                    Arc::clone(&lib),
                    chars_dir.clone(),
                    temp.path().join("default-user/user/images"),
                    default_avatar.clone(),
                    Arc::new(NoopAvatarProcessor),
                );
                let err = repo
                    .migrate_legacy_disk_characters()
                    .await
                    .expect_err("simulated post-publish crash must abort before confirmation");
                assert!(matches!(err, DomainError::InternalError(_)), "{err:?}");

                // Assert exact pre-recovery crash state:
                // 1. `Alice.png` (exact lowercase) exists as pure avatar; `Alice.PNG` is gone.
                let names_at_crash = exact_dir_names(&chars_dir);
                assert!(names_at_crash.contains("Alice.png"), "{names_at_crash:?}");
                assert!(!names_at_crash.contains("Alice.PNG"), "{names_at_crash:?}");
                assert_eq!(
                    std::fs::read(chars_dir.join("Alice.png")).unwrap(),
                    pure_avatar
                );

                // 2. Claim + meta files STILL exist in `.tauritavern-migration-claims/`.
                let claims_dir = chars_dir.join(".tauritavern-migration-claims");
                let claim_files = exact_dir_names(&claims_dir);
                assert!(
                    claim_files.iter().any(|n| n.ends_with(".claim"))
                        && claim_files.iter().any(|n| n.ends_with(".meta.json")),
                    "claim & meta must remain on disk at crash point, got {claim_files:?}"
                );
                let meta_file = claim_files
                    .iter()
                    .find(|n| n.ends_with(".meta.json"))
                    .unwrap();
                let meta_raw = std::fs::read_to_string(claims_dir.join(meta_file)).unwrap();
                assert!(
                    meta_raw.contains(r#""source_file_name":"Alice.PNG""#),
                    "claim meta must record original uppercase source filename: {meta_raw}"
                );

                // 3. Outbox row is STILL unconfirmed AND migration completion flag is NOT set.
                let pending_count: i64 = lib
                    .with_read(|conn| {
                        conn.query_row(
                            "SELECT COUNT(*) FROM pending_character_avatar_ops",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("count pending ops", e))
                    })
                    .unwrap();
                assert_eq!(pending_count, 1);
                assert_ne!(
                    lib.get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED)
                        .unwrap()
                        .as_deref(),
                    Some("1")
                );
            }

            // Reopen database and run startup recovery (simulating fresh process restart).
            {
                let lib_reopen = SqliteLibrary::open(temp.path()).expect("reopen sqlite");
                let repo_reopen = SqliteCharacterRepository::new(
                    Arc::clone(&lib_reopen),
                    chars_dir.clone(),
                    temp.path().join("default-user/user/images"),
                    default_avatar.clone(),
                    Arc::new(NoopAvatarProcessor),
                );
                repo_reopen
                    .migrate_legacy_disk_characters()
                    .await
                    .expect("startup recovery after post-publish crash must succeed cleanly");

                // All 6 D3-R6-01 assertions:
                assert_eq!(
                    repo_reopen
                        .find_by_name("Alice")
                        .await
                        .unwrap()
                        .character
                        .description,
                    "Uppercase Extension Crash Recovery"
                );
                let names_after = exact_dir_names(&chars_dir);
                assert!(names_after.contains("Alice.png"), "{names_after:?}");
                assert!(
                    !names_after.contains("Alice.PNG"),
                    "recovery MUST NOT recreate Alice.PNG: {names_after:?}"
                );
                assert_eq!(
                    std::fs::read(chars_dir.join("Alice.png")).unwrap(),
                    pure_avatar
                );
                assert!(
                    !chars_dir.join(".tauritavern-migration-claims").exists(),
                    "claims dir must be cleaned up after verified recovery"
                );
                let pending_after: i64 = lib_reopen
                    .with_read(|conn| {
                        conn.query_row(
                            "SELECT COUNT(*) FROM pending_character_avatar_ops",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("count pending ops after recovery", e))
                    })
                    .unwrap();
                assert_eq!(pending_after, 0);
                assert_eq!(
                    lib_reopen
                        .get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED)
                        .unwrap()
                        .as_deref(),
                    Some("1")
                );
            }

            // Reopen a second time and run migration again to prove idempotency (zero conflicts).
            let lib_idempotent = SqliteLibrary::open(temp.path()).expect("reopen sqlite #2");
            let repo_idempotent = SqliteCharacterRepository::new(
                Arc::clone(&lib_idempotent),
                chars_dir.clone(),
                temp.path().join("default-user/user/images"),
                default_avatar,
                Arc::new(NoopAvatarProcessor),
            );
            assert_eq!(
                repo_idempotent
                    .migrate_legacy_disk_characters()
                    .await
                    .expect("second startup migration must be idempotent with zero conflicts"),
                0
            );
            assert_eq!(
                repo_idempotent
                    .find_by_name("Alice")
                    .await
                    .unwrap()
                    .character
                    .description,
                "Uppercase Extension Crash Recovery"
            );
        }

        // --- Branch 2: Unproven canonical file (`Alice.png` holds external Card B while
        //     `Alice.PNG` claim exists) -> preserve BOTH untouched, never recreate `Alice.PNG` ---
        {
            let temp = tempfile::tempdir().expect("tempdir");
            let chars_dir = temp.path().join("default-user").join("characters");
            let default_avatar = temp.path().join("default_avatar.png");
            std::fs::create_dir_all(&chars_dir).unwrap();
            std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

            let avatar_a = make_solid_png(120, 40, 40);
            let avatar_b = make_solid_png(40, 200, 90);
            let card_a =
                write_character_data_to_png(&avatar_a, &sample_card("Alice", "Claimed A")).unwrap();
            let card_b =
                write_character_data_to_png(&avatar_b, &sample_card("Alice", "External B"))
                    .unwrap();
            std::fs::write(chars_dir.join("Alice.PNG"), &card_a).unwrap();

            {
                let lib = SqliteLibrary::open(temp.path()).expect("open sqlite branch 2");
                let _crash = ScopedPostPublishCrashHook::install(
                    chars_dir.join("Alice.png"),
                    "simulated crash before confirm",
                );
                let repo = SqliteCharacterRepository::new(
                    Arc::clone(&lib),
                    chars_dir.clone(),
                    temp.path().join("default-user/user/images"),
                    default_avatar.clone(),
                    Arc::new(NoopAvatarProcessor),
                );
                let _ = repo.migrate_legacy_disk_characters().await.unwrap_err();
            }

            // Simulate external program replacing `Alice.png` with an unproven Card B while down!
            std::fs::write(chars_dir.join("Alice.png"), &card_b).unwrap();

            let lib_reopen = SqliteLibrary::open(temp.path()).expect("reopen sqlite branch 2");
            let repo_reopen = SqliteCharacterRepository::new(
                Arc::clone(&lib_reopen),
                chars_dir.clone(),
                temp.path().join("default-user/user/images"),
                default_avatar,
                Arc::new(NoopAvatarProcessor),
            );
            let err = repo_reopen
                .migrate_legacy_disk_characters()
                .await
                .expect_err("unproven canonical file during claim recovery MUST return Conflict");
            assert!(matches!(err, DomainError::Conflict(_)), "{err:?}");

            // External Card B stays untouched, `Alice.PNG` is NOT recreated, and claim stays preserved!
            assert_eq!(std::fs::read(chars_dir.join("Alice.png")).unwrap(), card_b);
            assert!(!exact_dir_names(&chars_dir).contains("Alice.PNG"));
            let remaining_claims =
                exact_dir_names(&chars_dir.join(".tauritavern-migration-claims"));
            assert!(
                remaining_claims.iter().any(|n| n.ends_with(".claim")),
                "unproven claim MUST be preserved rather than silently deleted: {remaining_claims:?}"
            );
        }

        // --- Branch 3: Pre-publish crash (neither `Alice.PNG` nor `Alice.png` exists on disk,
        //     claim intact) -> restores `Alice.PNG` and finishes migration to pure `Alice.png` ---
        {
            let temp = tempfile::tempdir().expect("tempdir");
            let chars_dir = temp.path().join("default-user").join("characters");
            let default_avatar = temp.path().join("default_avatar.png");
            std::fs::create_dir_all(&chars_dir).unwrap();
            std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

            let avatar_a = make_solid_png(90, 90, 210);
            let pure_a = strip_character_data_from_png(&avatar_a).unwrap();
            let card_a =
                write_character_data_to_png(&avatar_a, &sample_card("Alice", "Pre-Publish Crash"))
                    .unwrap();
            std::fs::write(chars_dir.join("Alice.PNG"), &card_a).unwrap();

            {
                let lib = SqliteLibrary::open(temp.path()).expect("open sqlite branch 3");
                let _crash = ScopedPostPublishCrashHook::install(
                    chars_dir.join("Alice.png"),
                    "capture claim then remove published file to simulate pre-publish crash",
                );
                let repo = SqliteCharacterRepository::new(
                    Arc::clone(&lib),
                    chars_dir.clone(),
                    temp.path().join("default-user/user/images"),
                    default_avatar.clone(),
                    Arc::new(NoopAvatarProcessor),
                );
                let _ = repo.migrate_legacy_disk_characters().await.unwrap_err();
            }

            // Remove `Alice.png` so neither `Alice.PNG` nor `Alice.png` exists on disk while
            // `.tauritavern-migration-claims/<id>.claim` + pending op remain (exact pre-publish
            // crash state).
            std::fs::remove_file(chars_dir.join("Alice.png")).unwrap();
            assert!(!exact_dir_names(&chars_dir).contains("Alice.png"));
            assert!(!exact_dir_names(&chars_dir).contains("Alice.PNG"));

            let lib_reopen = SqliteLibrary::open(temp.path()).expect("reopen sqlite branch 3");
            let repo_reopen = SqliteCharacterRepository::new(
                Arc::clone(&lib_reopen),
                chars_dir.clone(),
                temp.path().join("default-user/user/images"),
                default_avatar,
                Arc::new(NoopAvatarProcessor),
            );
            repo_reopen
                .migrate_legacy_disk_characters()
                .await
                .expect("pre-publish crash recovery restores claim and completes migration");

            let names_final = exact_dir_names(&chars_dir);
            assert!(names_final.contains("Alice.png"), "{names_final:?}");
            assert!(!names_final.contains("Alice.PNG"), "{names_final:?}");
            assert_eq!(std::fs::read(chars_dir.join("Alice.png")).unwrap(), pure_a);
            assert_eq!(
                repo_reopen
                    .find_by_name("Alice")
                    .await
                    .unwrap()
                    .character
                    .description,
                "Pre-Publish Crash"
            );
            assert_eq!(
                lib_reopen
                    .get_meta(META_CHARACTERS_SQLITE_TRUTH_MIGRATED)
                    .unwrap()
                    .as_deref(),
                Some("1")
            );
        }
    }

    #[tokio::test]
    async fn character_cache_clears_on_clear_cache_and_rejects_stale_epoch_writes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let chars_dir = temp.path().join("default-user/characters");
        let default_avatar = temp.path().join("default.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        repo.create_with_avatar("Alice", &sample_card("Alice", "v1"), None, None)
            .await
            .expect("seed Alice");

        let first = repo.find_shared_by_name("Alice").await.expect("load v1");
        let epoch_v1 = lib.mutation_epoch();
        let cached_hit = repo.find_shared_by_name("Alice").await.expect("cache hit");
        assert!(Arc::ptr_eq(&first, &cached_hit));

        // Explicit `clear_cache` must drop all cached cards immediately.
        repo.clear_cache().await.expect("clear_cache");
        {
            let guard = repo.character_cache.lock().unwrap();
            assert!(guard.1.is_empty());
        }

        // Reload v1, advance epoch via SQLite write, and verify stale epoch lookup drops old
        // cache entries and delayed stale-epoch stores cannot overwrite newer epochs.
        let reloaded_v1 = repo.find_shared_by_name("Alice").await.expect("reload v1");
        assert!(!Arc::ptr_eq(&first, &reloaded_v1));

        repo.write_character_card_json("Alice", &sample_card("Alice", "v2"), None, None)
            .await
            .expect("save v2");
        assert!(
            repo.cached_character(lib.mutation_epoch(), "Alice")
                .is_none()
        );
        assert!(repo.character_cache.lock().unwrap().1.is_empty());

        let v2 = repo.find_shared_by_name("Alice").await.expect("load v2");
        assert_eq!(v2.description, "v2");

        // A delayed writer attempting to store under stale `epoch_v1` must not overwrite v2.
        repo.store_cached_character(epoch_v1, "Alice", &reloaded_v1);
        let after_stale = repo.find_shared_by_name("Alice").await.expect("still v2");
        assert!(Arc::ptr_eq(&v2, &after_stale));
        assert_eq!(after_stale.description, "v2");
    }

    #[tokio::test]
    async fn unprojected_extensions_with_lone_surrogates_stay_in_card_json_text() {
        let temp = tempfile::tempdir().expect("tempdir");
        let chars_dir = temp.path().join("default-user/characters");
        let default_avatar = temp.path().join("default.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            temp.path().join("default-user/user/images"),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        repo.create_with_avatar("Alice", &sample_card("Alice", "v1"), None, None)
            .await
            .expect("seed Alice");

        let card = r#"{"spec":"chara_card_v3","spec_version":"3.0","name":"Alice","data":{"name":"Alice","extensions":{"note":"\ud83d","world":"Lore"}}}"#;
        repo.write_character_card_json("Alice", card, None, None)
            .await
            .expect("store card with unprojected lone surrogate");

        let stored = repo.find_by_name("Alice").await.expect("read card");
        assert_eq!(stored.card_json, card);
        assert_eq!(stored.character.data.extensions.world(), "Lore");
        assert!(stored.character.data.extensions.get("note").is_none());
    }

    struct DecodingPngAvatarProcessor;

    #[async_trait]
    impl AvatarImageProcessor for DecodingPngAvatarProcessor {
        async fn process(
            &self,
            bytes: Vec<u8>,
            _crop: Option<ImageCrop>,
        ) -> Result<Vec<u8>, DomainError> {
            let decoded = image::load_from_memory(&bytes)
                .map_err(|error| DomainError::InvalidData(format!("Invalid image: {error}")))?;
            let mut out = Vec::new();
            let mut cursor = std::io::Cursor::new(&mut out);
            decoded
                .write_to(&mut cursor, image::ImageFormat::Png)
                .map_err(|error| DomainError::InternalError(format!("Encode PNG: {error}")))?;
            Ok(out)
        }
    }

    type PackedAsset<'a> = (&'a str, &'a str, &'a str, &'a str, Option<&'a [u8]>);

    fn build_charx_for_name(name: &str, first_mes: &str, assets: &[PackedAsset<'_>]) -> Vec<u8> {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};

        let card = json!({
            "spec": "chara_card_v3",
            "spec_version": "3.0",
            "name": name,
            "first_mes": first_mes,
            "data": {
                "name": name,
                "first_mes": first_mes,
                "assets": assets
                    .iter()
                    .map(|(kind, asset_name, ext, entry, _)| {
                        json!({
                            "type": kind,
                            "name": asset_name,
                            "ext": ext,
                            "uri": format!("embeded://{entry}")
                        })
                    })
                    .collect::<Vec<_>>()
            }
        });

        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let mut add = |entry_name: &str, bytes: &[u8]| {
            writer.start_file(entry_name, options).expect("start entry");
            writer.write_all(bytes).expect("write entry");
        };
        for (_, _, _, entry, content) in assets {
            if let Some(content) = content {
                add(entry, content);
            }
        }
        add("card.json", card.to_string().as_bytes());
        writer.finish().expect("finish archive").into_inner()
    }

    fn build_charx(assets: &[PackedAsset<'_>]) -> Vec<u8> {
        build_charx_for_name("Alice", "packed", assets)
    }

    fn collect_stored_card_files(default_user: &Path) -> Vec<String> {
        fn walk(directory: &Path, root: &Path, files: &mut Vec<String>) {
            for entry in std::fs::read_dir(directory).into_iter().flatten() {
                let path = entry.expect("read entry").path();
                if path.is_dir() {
                    walk(&path, root, files);
                } else {
                    let rel = path.strip_prefix(root).expect("path in root");
                    files.push(rel.to_str().expect("UTF-8 path").replace('\\', "/"));
                }
            }
        }
        let mut files = Vec::new();
        walk(&default_user.join("characters"), default_user, &mut files);
        walk(&default_user.join("user/images"), default_user, &mut files);
        files.sort();
        files
    }

    fn charx_test_repo(root: &Path) -> (Arc<SqliteLibrary>, PathBuf, SqliteCharacterRepository) {
        let default_user = root.join("default-user");
        let chars_dir = default_user.join("characters");
        let user_images_dir = default_user.join("user/images");
        let default_avatar = default_user.join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).expect("create chars dir");
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).expect("write default avatar");
        let lib = SqliteLibrary::open(root).expect("open sqlite");
        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            user_images_dir,
            default_avatar,
            Arc::new(DecodingPngAvatarProcessor),
        );
        (lib, default_user, repo)
    }

    #[tokio::test]
    async fn charx_import_stores_pure_avatar_and_each_asset_where_it_is_shown() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_lib, default_user, repo) = charx_test_repo(temp.path());
        let sprites = default_user.join("characters/Alice");
        std::fs::create_dir_all(&sprites).expect("create sprite folder");
        std::fs::write(sprites.join("sad.gif"), b"old").expect("write old sprite");

        // Embed metadata into the icon PNG to verify CHARX import still stores a pure avatar.
        let avatar_raw = make_solid_png(40, 160, 220);
        let dirty_avatar =
            write_character_data_to_png(&avatar_raw, &sample_card("DirtyIcon", "strip me"))
                .expect("dirty icon");
        let mut archive = b"\xff\xd8 a JPEG in front of the archive \xff\xd9".to_vec();
        archive.extend(build_charx(&[
            ("icon", "other", "png", "icon/other.png", Some(b"other")),
            ("icon", "main", "png", "icon/main.png", Some(&dirty_avatar)),
            ("emotion", "기쁨", "png", "emotion/기쁨.png", Some(b"joy")),
            (
                "emotion",
                "Happy Face.png",
                "png",
                "emotion/1.png",
                Some(b"1"),
            ),
            ("emotion", "happy face", "png", "emotion/2.png", Some(b"2")),
            (
                "emotion",
                "sad",
                "unknown",
                "emotion/sad.webp",
                Some(b"sad"),
            ),
            (
                "background",
                "Rainy Night",
                "jpg",
                "night.jpg",
                Some(b"night"),
            ),
            ("x-risu-asset", "雨夜", "webp", "雨夜.webp", Some(b"rain")),
            (
                "x-risu-asset",
                "../?",
                "png",
                "unnamed.png",
                Some(b"unnamed"),
            ),
            ("x-risu-asset", "clip", "mp4", "clip.mp4", Some(b"clip")),
            ("x-risu-asset", "theme", "mp3", "theme.mp3", Some(b"theme")),
            ("x-risu-asset", "missing", "png", "missing.png", None),
        ]));
        let import_path = temp.path().join("upload.charx");
        std::fs::write(&import_path, archive).expect("write archive");

        let imported = repo
            .import_character(&import_path, None)
            .await
            .expect("import archive")
            .character;

        assert_eq!(imported.first_mes, "packed");
        assert_eq!(
            collect_stored_card_files(&default_user),
            [
                "characters/Alice.png",
                "characters/Alice/backgrounds/rainy_night.jpg",
                "characters/Alice/happy-face-1.png",
                "characters/Alice/happy-face.png",
                "characters/Alice/sad.webp",
                "characters/Alice/기쁨.png",
                "user/images/Alice/clip.mp4",
                "user/images/Alice/misc-8.png",
                "user/images/Alice/雨夜.webp",
            ]
        );
        let stored_png =
            std::fs::read(default_user.join("characters/Alice.png")).expect("read stored avatar");
        assert!(
            read_character_data_from_png(&stored_png).is_err(),
            "CHARX disk avatar PNG must be pure avatar with zero chara/ccv3 metadata"
        );
        assert_eq!(
            image::load_from_memory(&stored_png).expect("decode stored avatar"),
            image::load_from_memory(&avatar_raw).expect("decode original avatar")
        );
    }

    #[tokio::test]
    async fn charx_replace_and_delete_lifecycle_prunes_removed_assets_and_respects_shared_folders()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_lib, default_user, repo) = charx_test_repo(temp.path());
        let import_path = temp.path().join("upload.charx");

        std::fs::write(
            &import_path,
            build_charx(&[
                ("emotion", "joy", "png", "joy.png", Some(b"first joy")),
                ("emotion", "sad", "png", "sad.png", Some(b"sad")),
                ("background", "night", "png", "night.png", Some(b"night")),
                ("x-risu-asset", "old", "png", "old.png", Some(b"old")),
            ]),
        )
        .expect("write first archive");
        repo.import_character(&import_path, None)
            .await
            .expect("import first archive");
        let sprites = default_user.join("characters/Alice");
        let gallery = default_user.join("user/images/Alice");
        std::fs::write(gallery.join("new.jpg"), b"own").expect("write own picture");
        std::fs::rename(sprites.join("sad.png"), sprites.join("sad.gif")).expect("change format");
        let before = collect_stored_card_files(&default_user);

        let second = build_charx(&[
            ("icon", "main", "avif", "main.avif", Some(b"no decoder")),
            ("emotion", "joy", "webp", "joy.webp", Some(b"second joy")),
            (
                "x-risu-asset",
                "new",
                "png",
                "new.png",
                Some(b"new picture"),
            ),
        ]);
        let mut damaged = second.clone();
        let content = second
            .windows(11)
            .position(|bytes| bytes == b"new picture")
            .expect("find entry content");
        damaged[content] ^= 1;
        std::fs::write(&import_path, damaged).expect("write damaged archive");
        repo.replace_character(&import_path, "Alice", "")
            .await
            .expect_err("a damaged archive must be rejected");
        assert_eq!(collect_stored_card_files(&default_user), before);

        std::fs::write(&import_path, second).expect("write second archive");
        repo.replace_character(&import_path, "Alice", "")
            .await
            .expect("replace from second archive");
        let replaced = [
            "characters/Alice.png",
            "characters/Alice/joy.webp",
            "user/images/Alice/new.jpg",
            "user/images/Alice/new.png",
        ];
        assert_eq!(collect_stored_card_files(&default_user), replaced);

        // Undecodable avif icon fell back to pure default avatar.
        let stored_avatar =
            std::fs::read(default_user.join("characters/Alice.png")).expect("read fallback avatar");
        assert_eq!(
            stored_avatar,
            strip_character_data_from_png(PLACEHOLDER_AVATAR_PNG).unwrap()
        );

        let copy_stem = repo.duplicate("Alice").await.expect("duplicate");
        repo.delete(&copy_stem, true)
            .await
            .expect("delete duplicate");
        assert_eq!(collect_stored_card_files(&default_user), replaced);

        std::fs::rename(sprites.join("joy.webp"), sprites.join("joy.png")).expect("change format");
        repo.delete("Alice", true).await.expect("delete character");
        assert_eq!(
            collect_stored_card_files(&default_user),
            ["user/images/Alice/new.jpg"]
        );
        assert!(!sprites.exists());
    }

    #[tokio::test]
    async fn charx_replace_keeps_removed_assets_when_another_character_shares_sanitized_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_lib, default_user, repo) = charx_test_repo(temp.path());
        let first_path = temp.path().join("first.charx");
        let second_char_path = temp.path().join("second_char.charx");
        let replacement_path = temp.path().join("replacement.charx");

        std::fs::write(
            &first_path,
            build_charx_for_name(
                "Alice",
                "v1",
                &[
                    ("emotion", "joy", "png", "joy.png", Some(b"joy")),
                    ("emotion", "sad", "png", "sad.png", Some(b"sad")),
                    ("x-risu-asset", "old", "png", "old.png", Some(b"old")),
                ],
            ),
        )
        .unwrap();
        repo.import_character(&first_path, Some("Alice.png".to_string()))
            .await
            .expect("import Alice");

        // Second character with sanitized name "Alice?" -> same folder_key ("alice")!
        std::fs::write(
            &second_char_path,
            build_charx_for_name(
                "Alice?",
                "sibling",
                &[("emotion", "sad", "png", "sad.png", Some(b"sad"))],
            ),
        )
        .unwrap();
        repo.import_character(&second_char_path, Some("AliceSibling.png".to_string()))
            .await
            .expect("import Alice?");

        // Replace Alice with a card lacking `sad` and `old`: shared folder must keep them!
        std::fs::write(
            &replacement_path,
            build_charx_for_name(
                "Alice",
                "v2",
                &[
                    ("emotion", "joy", "webp", "joy.webp", Some(b"joy v2")),
                    ("x-risu-asset", "new", "png", "new.png", Some(b"new")),
                ],
            ),
        )
        .unwrap();
        repo.replace_character(&replacement_path, "Alice", "")
            .await
            .expect("replace Alice");

        assert_eq!(
            collect_stored_card_files(&default_user),
            [
                "characters/Alice.png",
                "characters/Alice/joy.webp",
                "characters/Alice/sad.png",
                "characters/AliceSibling.png",
                "user/images/Alice/new.png",
                "user/images/Alice/old.png",
            ]
        );
    }

    #[tokio::test]
    async fn charx_rejects_malicious_archives_without_mutating_existing_card() {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};

        let temp = tempfile::tempdir().expect("tempdir");
        let (_lib, default_user, repo) = charx_test_repo(temp.path());
        let good_path = temp.path().join("good.charx");
        std::fs::write(
            &good_path,
            build_charx_for_name(
                "Alice",
                "original greeting",
                &[
                    ("emotion", "joy", "png", "joy.png", Some(b"original joy")),
                    (
                        "x-risu-asset",
                        "pic",
                        "png",
                        "pic.png",
                        Some(b"original pic"),
                    ),
                ],
            ),
        )
        .unwrap();
        repo.import_character(&good_path, Some("Alice.png".to_string()))
            .await
            .expect("import good charx");
        let before_files = collect_stored_card_files(&default_user);

        // 1. Archive missing `card.json`
        let no_card = temp.path().join("no_card.charx");
        {
            let file = std::fs::File::create(&no_card).unwrap();
            let mut writer = ZipWriter::new(file);
            writer
                .start_file(
                    "joy.png",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .unwrap();
            writer.write_all(b"evil").unwrap();
            writer.finish().unwrap();
        }
        let err = repo
            .replace_character(&no_card, "Alice", "")
            .await
            .expect_err("missing card.json must be rejected");
        assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

        // 2. Archive with symlink asset entry
        let symlink_charx = temp.path().join("symlink.charx");
        {
            let card = json!({
                "spec": "chara_card_v3",
                "spec_version": "3.0",
                "name": "Alice",
                "first_mes": "pwned",
                "data": {
                    "name": "Alice",
                    "first_mes": "pwned",
                    "assets": [
                        { "type": "emotion", "name": "joy", "ext": "png", "uri": "embeded://joy.png" },
                        { "type": "emotion", "name": "evil", "ext": "png", "uri": "embeded://evil.png" }
                    ]
                }
            });
            let file = std::fs::File::create(&symlink_charx).unwrap();
            let mut writer = ZipWriter::new(file);
            let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer.start_file("card.json", stored).unwrap();
            writer.write_all(card.to_string().as_bytes()).unwrap();
            writer.start_file("joy.png", stored).unwrap();
            writer.write_all(b"overwritten joy").unwrap();
            writer
                .add_symlink("evil.png", "/etc/passwd", SimpleFileOptions::default())
                .unwrap();
            writer.finish().unwrap();
        }
        let err = repo
            .replace_character(&symlink_charx, "Alice", "")
            .await
            .expect_err("symlink asset must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
            "{err:?}"
        );

        // 3. Archive with 100x zip bomb asset entry
        let bomb_charx = temp.path().join("bomb.charx");
        {
            let card = json!({
                "spec": "chara_card_v3",
                "spec_version": "3.0",
                "name": "Alice",
                "first_mes": "bombed",
                "data": {
                    "name": "Alice",
                    "first_mes": "bombed",
                    "assets": [
                        { "type": "emotion", "name": "bomb", "ext": "png", "uri": "embeded://bomb.png" }
                    ]
                }
            });
            let file = std::fs::File::create(&bomb_charx).unwrap();
            let mut writer = ZipWriter::new(file);
            let deflated =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            writer.start_file("card.json", deflated).unwrap();
            writer.write_all(card.to_string().as_bytes()).unwrap();
            writer.start_file("bomb.png", deflated).unwrap();
            writer.write_all(&vec![0u8; 512 * 1024]).unwrap();
            writer.finish().unwrap();
        }
        let err = repo
            .replace_character(&bomb_charx, "Alice", "")
            .await
            .expect_err("zip bomb must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("100 times"),
            "{err:?}"
        );

        // Existing card in SQLite AND all existing disk assets must be 100% intact!
        assert_eq!(
            repo.find_by_name("Alice")
                .await
                .unwrap()
                .character
                .first_mes,
            "original greeting"
        );
        assert_eq!(collect_stored_card_files(&default_user), before_files);
        assert_eq!(
            std::fs::read(default_user.join("characters/Alice/joy.png")).unwrap(),
            b"original joy"
        );
        assert_eq!(
            std::fs::read(default_user.join("user/images/Alice/pic.png")).unwrap(),
            b"original pic"
        );
    }

    #[tokio::test]
    async fn charx_import_and_replace_clean_up_staged_assets_when_sqlite_commit_fails() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (lib, default_user, mut repo) = charx_test_repo(temp.path());

        // Case 1: New import fails during SQLite commit (simulated concurrent insert of same stem).
        let fresh_charx = temp.path().join("fresh.charx");
        std::fs::write(
            &fresh_charx,
            build_charx_for_name(
                "Charlie",
                "new",
                &[
                    ("emotion", "joy", "png", "joy.png", Some(b"charlie joy")),
                    (
                        "x-risu-asset",
                        "art",
                        "png",
                        "art.png",
                        Some(b"charlie art"),
                    ),
                ],
            ),
        )
        .unwrap();
        let lib_for_hook = Arc::clone(&lib);
        repo.before_import_sql_hook = Some(Arc::new(move || {
            lib_for_hook
                .with_tx(|tx| {
                    tx.execute(
                        "INSERT INTO characters (
                            avatar, name, chat_stem, shallow_json, full_card_json,
                            png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
                         ) VALUES ('Charlie.png', 'Charlie', NULL, '{}', '{}', 1, 1, 1, 1, 1)",
                        [],
                    )
                    .map_err(|e| map_sqlite_error("inject conflict", e))?;
                    Ok(())
                })
                .expect("inject conflict row");
        }));

        let err = repo
            .import_character(&fresh_charx, Some("Charlie.png".to_string()))
            .await
            .expect_err("SQLite conflict must fail import");
        assert!(matches!(err, DomainError::Conflict(_)), "{err:?}");
        assert!(
            !default_user.join("characters/Charlie").exists(),
            "staged sprite dir must be cleaned up on SQLite failure"
        );
        assert!(
            !default_user.join("user/images/Charlie").exists(),
            "staged gallery dir must be cleaned up on SQLite failure"
        );
        assert!(
            !default_user.join("characters/Charlie.png").exists(),
            "avatar must not be published on SQLite failure"
        );

        // Case 2: Replace fails during SQLite commit (simulated concurrent delete) -> existing files stay intact!
        repo.before_import_sql_hook = None;
        let first_alice = temp.path().join("alice_v1.charx");
        std::fs::write(
            &first_alice,
            build_charx_for_name(
                "Alice",
                "v1",
                &[("emotion", "joy", "png", "joy.png", Some(b"alice v1 joy"))],
            ),
        )
        .unwrap();
        repo.import_character(&first_alice, Some("Alice.png".to_string()))
            .await
            .expect("import Alice v1");

        let second_alice = temp.path().join("alice_v2.charx");
        std::fs::write(
            &second_alice,
            build_charx_for_name(
                "Alice",
                "v2",
                &[("emotion", "joy", "png", "joy.png", Some(b"alice v2 joy"))],
            ),
        )
        .unwrap();
        let lib_for_delete = Arc::clone(&lib);
        repo.before_import_sql_hook = Some(Arc::new(move || {
            lib_for_delete
                .with_tx(|tx| {
                    tx.execute("DELETE FROM characters WHERE avatar = 'Alice.png'", [])
                        .map_err(|e| map_sqlite_error("inject delete", e))?;
                    Ok(())
                })
                .expect("inject concurrent delete");
        }));

        let err = repo
            .replace_character(&second_alice, "Alice", "")
            .await
            .expect_err("SQLite NotFound must fail replace");
        assert!(matches!(err, DomainError::NotFound(_)), "{err:?}");
        assert_eq!(
            std::fs::read(default_user.join("characters/Alice/joy.png")).unwrap(),
            b"alice v1 joy",
            "existing asset must NOT be overwritten when SQLite commit fails"
        );
        let sprite_entries: Vec<_> = std::fs::read_dir(default_user.join("characters/Alice"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            sprite_entries,
            vec!["joy.png"],
            "zero stray staged temp files may remain after SQLite failure"
        );
    }

    #[tokio::test]
    async fn charx_replace_with_png_preserves_existing_charx_assets() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_lib, default_user, repo) = charx_test_repo(temp.path());
        let charx_path = temp.path().join("alice.charx");
        std::fs::write(
            &charx_path,
            build_charx_for_name(
                "Alice",
                "from charx",
                &[
                    ("emotion", "joy", "png", "joy.png", Some(b"joy")),
                    ("x-risu-asset", "pic", "png", "pic.png", Some(b"pic")),
                ],
            ),
        )
        .unwrap();
        repo.import_character(&charx_path, Some("Alice.png".to_string()))
            .await
            .expect("import charx");

        let png_path = temp.path().join("replacement.png");
        std::fs::write(
            &png_path,
            write_character_data_to_png(
                &make_solid_png(10, 200, 10),
                &sample_card("Alice", "from png"),
            )
            .unwrap(),
        )
        .unwrap();
        repo.replace_character(&png_path, "Alice", "")
            .await
            .expect("replace charx with png");

        assert_eq!(
            collect_stored_card_files(&default_user),
            [
                "characters/Alice.png",
                "characters/Alice/joy.png",
                "user/images/Alice/pic.png",
            ]
        );
    }

    #[test]
    fn export_character_structured_files_streams_pngs_and_honors_cancellation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user/characters");
        std::fs::create_dir_all(&chars_dir).unwrap();

        let disk_avatar = make_solid_png(30, 120, 210);
        std::fs::write(chars_dir.join("Alice.png"), &disk_avatar).unwrap();

        let card_alice = sample_card("Alice", "Disk avatar character");
        let card_bob = sample_card("Bob", "Placeholder fallback character");
        lib.with_tx(|tx| {
            tx.execute(
                "INSERT INTO characters (avatar, name, chat_stem, shallow_json, full_card_json, png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision)
                 VALUES ('Alice.png', 'Alice', NULL, '{\"name\":\"Alice\"}', ?1, ?2, 100, 100, 100, 1),
                        ('Bob.png', 'Bob', NULL, '{\"name\":\"Bob\"}', ?3, 50, 100, 100, 100, 2)",
                params![&card_alice, disk_avatar.len() as i64, &card_bob],
            )
            .map_err(|e| map_sqlite_error("seed characters", e))?;
            Ok(())
        })
        .unwrap();

        assert_eq!(
            estimate_character_structured_bytes(&lib).unwrap(),
            disk_avatar.len() as u64 + 50
        );

        let mut sink = crate::test_support::VecStructuredExportSink::default();
        export_character_structured_files(&lib, &chars_dir, &mut sink)
            .expect("stream character backup entries");
        assert_eq!(sink.entries.len(), 2);
        assert_eq!(sink.entries[0].0, "characters/Alice.png");
        assert_eq!(
            sink.entries[0].1,
            write_character_data_to_png(&disk_avatar, &card_alice).unwrap()
        );
        assert_eq!(sink.entries[1].0, "characters/Bob.png");
        assert_eq!(
            sink.entries[1].1,
            write_character_data_to_png(PLACEHOLDER_AVATAR_PNG, &card_bob).unwrap()
        );

        struct CancelAfterOneSink {
            written: AtomicUsize,
        }
        impl StructuredExportSink for CancelAfterOneSink {
            fn ensure_not_cancelled(&self) -> Result<(), DomainError> {
                if self.written.load(Ordering::SeqCst) >= 1 {
                    return Err(DomainError::cancelled("Job cancelled"));
                }
                Ok(())
            }
            fn write_entry_with(
                &mut self,
                _rel_path: &str,
                write_body: &mut dyn FnMut(&mut dyn std::io::Write) -> Result<(), DomainError>,
            ) -> Result<(), DomainError> {
                let mut sink = std::io::sink();
                write_body(&mut sink)?;
                self.written.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let mut cancel_sink = CancelAfterOneSink {
            written: AtomicUsize::new(0),
        };
        let err = export_character_structured_files(&lib, &chars_dir, &mut cancel_sink)
            .expect_err("second character must abort on cancellation");
        assert!(matches!(err, DomainError::Cancelled(ref msg) if msg == "Job cancelled"));
        assert_eq!(cancel_sink.written.load(Ordering::SeqCst), 1);
    }
}
