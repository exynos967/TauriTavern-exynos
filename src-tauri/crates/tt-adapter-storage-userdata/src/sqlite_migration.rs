use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tt_adapter_storage_core::file_system::persist_bytes_file_blocking;
use tt_adapter_storage_core::sqlite::migration::{
    CoreMigrationOptions, CoreMigrationSummary, META_FLAT_MIGRATION_BACKUP_DIR,
    META_FLAT_MIGRATION_LEGACY_UNVERIFIED_CLEANUP, META_FLAT_MIGRATION_PENDING_CLEANUP,
    META_FLAT_MIGRATION_REPORT, META_FLAT_MIGRATION_STATE, MIGRATION_STATE_CLEANUP_PENDING,
    MIGRATION_STATE_COMPLETED, MigratedFileRecord, MigrationMode, cleanup_migrated_files_strict,
    collect_existing_legacy_unverified_paths, create_legacy_flat_backup, existing_dir,
    existing_file, file_mtime_ms, has_legacy_flat_data, migrate_core_flat_data_in_tx,
    migrate_core_flat_data_in_tx_with_options, parse_pending_cleanup_manifest, probe_path_metadata,
    read_dir_entries_sorted, read_utf8_json_file, record_migrated_file_bytes, sha256_hex,
    sorted_json_files,
};
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, Transaction, params};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
use tt_domain::errors::DomainError;
use uuid::Uuid;

use crate::png_card_metadata::read_character_data_from_png;
use crate::repositories::character_card_codec::{
    decode_character, file_ctime_millis, file_modified_millis,
};
use crate::repositories::world_info_doc::parse_world_info_for_sqlite;

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct UserdataMigrationCounts {
    pub characters: usize,
    pub world_infos: usize,
    pub world_info_entries: usize,
    pub agent_profiles: usize,
    pub agent_sessions: usize,
    pub agent_session_messages: usize,
    pub agent_runs: usize,
    pub agent_run_events: usize,
    pub agent_run_invocations: usize,
    pub agent_run_tasks: usize,
    pub agent_persistent_state_manifests: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct FullMigrationReport {
    pub core: CoreMigrationSummary,
    pub userdata: UserdataMigrationCounts,
    pub world_info_digest: String,
    pub backup_dir: Option<String>,
    /// Legacy path-only cleanup entries from pre-fingerprint interrupted migrations
    /// that still existed on disk and were intentionally retained without deletion.
    #[serde(default)]
    pub retained_legacy_cleanup_paths: Vec<String>,
}

struct StagingDirGuard {
    path: PathBuf,
    preserve: bool,
}

impl StagingDirGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            preserve: false,
        }
    }

    fn preserve_for_recovery(&mut self) {
        self.preserve = true;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if !self.preserve {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Runs the complete single-transaction flat→SQLite migration (both `storage-core`
/// and `storage-userdata`) on first startup when legacy flat data exists.
///
/// Guarantees:
/// - Full backup (including `User Avatars/` and `settings.json`) is created BEFORE
///   mutating any user file or SQLite table.
/// - Legacy Persona conversion runs strictly in a temporary staging directory;
///   live `User Avatars/` and `settings.json` remain byte-for-byte untouched on any
///   conversion or SQLite migration failure.
/// - Single `IMMEDIATE` transaction covers all domains with full count + SHA-256
///   verification before staged avatars are published and committed.
/// - Only exact verified migrated files are removed; any cleanup failure keeps state
///   at `cleanup_pending` and retries cleanly on next startup without losing DB rows.
pub fn run_full_flat_migration_if_needed(
    library: &SqliteLibrary,
) -> Result<Option<FullMigrationReport>, DomainError> {
    run_full_flat_migration_if_needed_with_personas(library, |_, _| Ok(()))
}

/// Same as [`run_full_flat_migration_if_needed`] with a staged persona converter
/// callback `(staged_user_root, live_user_root) -> Result<(), DomainError>`.
pub fn run_full_flat_migration_if_needed_with_personas<F>(
    library: &SqliteLibrary,
    stage_personas: F,
) -> Result<Option<FullMigrationReport>, DomainError>
where
    F: FnOnce(&Path, &Path) -> Result<(), DomainError>,
{
    let data_root = library.data_root().to_path_buf();

    match library.get_meta(META_FLAT_MIGRATION_STATE)?.as_deref() {
        Some(MIGRATION_STATE_COMPLETED) => return Ok(None),
        Some(MIGRATION_STATE_CLEANUP_PENDING) => {
            let pending_json = library
                .get_meta(META_FLAT_MIGRATION_PENDING_CLEANUP)?
                .ok_or_else(|| {
                    DomainError::InternalError(
                        "Interrupted SQLite migration is missing pending cleanup manifest"
                            .to_string(),
                    )
                })?;
            let (fingerprinted_files, legacy_paths) =
                parse_pending_cleanup_manifest(&pending_json)?;
            cleanup_migrated_files_strict(&data_root, &fingerprinted_files)?;
            let retained_legacy =
                collect_existing_legacy_unverified_paths(&data_root, &legacy_paths)?;
            let retained_json = if retained_legacy.is_empty() {
                None
            } else {
                tracing::warn!(
                    count = retained_legacy.len(),
                    paths = ?retained_legacy,
                    "Retained legacy flat file(s) from pre-fingerprint interrupted migration because original bytes cannot be proven without a stored digest"
                );
                Some(serde_json::to_string(&retained_legacy).map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to serialize retained legacy cleanup paths: {e}"
                    ))
                })?)
            };
            library.with_tx(|tx| {
                if let Some(json) = retained_json.as_deref() {
                    tx.execute(
                        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                        params![META_FLAT_MIGRATION_LEGACY_UNVERIFIED_CLEANUP, json],
                    )
                    .map_err(|e| map_sqlite_error("Record retained legacy cleanup paths", e))?;
                }
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                    params![META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED],
                )
                .map_err(|e| map_sqlite_error("Record migration completion state", e))?;
                tx.execute(
                    "DELETE FROM schema_meta WHERE key = ?1",
                    params![META_FLAT_MIGRATION_PENDING_CLEANUP],
                )
                .map_err(|e| map_sqlite_error("Clear pending migration cleanup manifest", e))?;
                Ok(())
            })?;
            if let Err(error) = library.checkpoint_truncate(false) {
                tracing::warn!("Failed to truncate SQLite WAL after migration resume: {error}");
            }
            let mut saved_report = library
                .get_meta(META_FLAT_MIGRATION_REPORT)?
                .and_then(|json| serde_json::from_str::<FullMigrationReport>(&json).ok());
            if !retained_legacy.is_empty() {
                match saved_report.as_mut() {
                    Some(report) => report.retained_legacy_cleanup_paths = retained_legacy,
                    None => {
                        saved_report = Some(FullMigrationReport {
                            retained_legacy_cleanup_paths: retained_legacy,
                            ..Default::default()
                        });
                    }
                }
            }
            return Ok(saved_report);
        }
        _ => {}
    }

    if !has_legacy_flat_data(&data_root)? {
        library.set_meta(META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED)?;
        return Ok(None);
    }

    // 1. Snapshot ALL legacy structured files + User Avatars BEFORE any mutation.
    let backup_dir = create_legacy_flat_backup(&data_root)?;
    let backup_str = backup_dir.display().to_string();

    // 2. Run legacy Persona conversion strictly inside an isolated staging directory.
    let staging_root = data_root
        .join("_tauritavern")
        .join(format!(".migration-staging-{}", Uuid::new_v4().simple()));
    let mut staging_guard = StagingDirGuard::new(staging_root.clone());

    let live_user_root = data_root.join("default-user");
    let live_settings_path = live_user_root.join("settings.json");
    let mut staged_settings_override: Option<PathBuf> = None;
    let mut staged_settings_source_bytes: Option<Vec<u8>> = None;
    let mut staged_avatars_dir: Option<PathBuf> = None;
    if existing_file(&live_settings_path)? {
        let staged_user_root = staging_root.join("default-user");
        fs::create_dir_all(&staged_user_root).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create persona migration staging dir {}: {}",
                staged_user_root.display(),
                error
            ))
        })?;
        let staged_settings = staged_user_root.join("settings.json");
        let live_settings_bytes = fs::read(&live_settings_path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read live settings.json for persona conversion: {}",
                error
            ))
        })?;
        fs::write(&staged_settings, &live_settings_bytes).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to stage settings.json for persona conversion: {}",
                error
            ))
        })?;
        stage_personas(&staged_user_root, &live_user_root)?;
        staged_settings_override = Some(staged_settings);
        staged_settings_source_bytes = Some(live_settings_bytes);

        let candidate_avatars = staged_user_root.join("User Avatars");
        if existing_dir(&candidate_avatars)? {
            staged_avatars_dir = Some(candidate_avatars);
        }
    }

    // 3. Migrate & verify all core + userdata records inside one SQLite transaction,
    // publishing staged User Avatars only after SQL verification passes and rolling
    // them back from backup if publish or commit fails.
    let live_avatars_dir = live_user_root.join("User Avatars");
    let backup_avatars_dir = backup_dir.join("default-user").join("User Avatars");
    let mut touched_avatar_names: Vec<OsString> = Vec::new();

    let tx_result = library.with_tx(|tx| {
        let core_options = CoreMigrationOptions {
            settings_json_override: staged_settings_override.as_deref(),
            settings_json_source_bytes: staged_settings_source_bytes.as_deref(),
        };
        let (core, mut migrated_files) = migrate_core_flat_data_in_tx_with_options(
            tx,
            &data_root,
            MigrationMode::StartupAutoMigrate,
            &core_options,
        )?;
        let (userdata, world_info_digest, userdata_files) =
            migrate_userdata_flat_data_in_tx(tx, &data_root, MigrationMode::StartupAutoMigrate)?;
        migrated_files.extend(userdata_files);

        let report = FullMigrationReport {
            core,
            userdata,
            world_info_digest,
            backup_dir: Some(backup_str.clone()),
            retained_legacy_cleanup_paths: Vec::new(),
        };

        let pending_json = serde_json::to_string(&migrated_files).map_err(|e| {
            DomainError::InternalError(format!("Failed to serialize pending cleanup manifest: {e}"))
        })?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_STATE, MIGRATION_STATE_CLEANUP_PENDING],
        )
        .map_err(|e| map_sqlite_error("Record cleanup_pending migration state", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_PENDING_CLEANUP, pending_json],
        )
        .map_err(|e| map_sqlite_error("Record pending migration cleanup manifest", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_BACKUP_DIR, backup_str],
        )
        .map_err(|e| map_sqlite_error("Record migration backup directory", e))?;
        let report_json = serde_json::to_string(&report).unwrap_or_default();
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_REPORT, report_json],
        )
        .map_err(|e| map_sqlite_error("Record migration report JSON", e))?;

        if let Some(ref staged_avatars) = staged_avatars_dir {
            publish_staged_avatars(
                staged_avatars,
                &live_avatars_dir,
                &backup_avatars_dir,
                &mut touched_avatar_names,
            )?;
        }

        Ok((report, migrated_files))
    });

    let (report, migrated_files) = match tx_result {
        Ok(output) => output,
        Err(error) => {
            if !touched_avatar_names.is_empty()
                && let Err(rollback_errors) = restore_avatars_from_backup(
                    &live_avatars_dir,
                    &backup_avatars_dir,
                    &touched_avatar_names,
                )
            {
                staging_guard.preserve_for_recovery();
                return Err(DomainError::InternalError(format!(
                    "{error}; additionally failed to restore User Avatars from backup {}: {}; staging preserved at {}",
                    backup_avatars_dir.display(),
                    rollback_errors.join("; "),
                    staging_root.display()
                )));
            }
            if error
                .to_string()
                .contains("additionally failed to restore User Avatars")
            {
                staging_guard.preserve_for_recovery();
            }
            return Err(error);
        }
    };

    // 4. Strictly delete ONLY the verified migrated flat files. Any error leaves
    // `schema_meta[flat_migration_state] = cleanup_pending` for clean startup retry.
    cleanup_migrated_files_strict(&data_root, &migrated_files)?;

    // 5. Mark migration completed and drop the pending cleanup manifest.
    library.with_tx(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED],
        )
        .map_err(|e| map_sqlite_error("Record migration completion state", e))?;
        tx.execute(
            "DELETE FROM schema_meta WHERE key = ?1",
            params![META_FLAT_MIGRATION_PENDING_CLEANUP],
        )
        .map_err(|e| map_sqlite_error("Clear pending migration cleanup manifest", e))?;
        Ok(())
    })?;

    if let Err(error) = library.checkpoint_truncate(false) {
        tracing::warn!("Failed to truncate SQLite WAL after migration: {error}");
    }

    Ok(Some(report))
}

fn publish_staged_avatars(
    staged_avatars_dir: &Path,
    live_avatars_dir: &Path,
    backup_avatars_dir: &Path,
    touched_avatar_names: &mut Vec<OsString>,
) -> Result<(), DomainError> {
    let entries = read_dir_entries_sorted(staged_avatars_dir)?;
    if entries.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(live_avatars_dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to create live User Avatars dir {}: {}",
            live_avatars_dir.display(),
            error
        ))
    })?;

    for src in entries {
        let Some(meta) = probe_path_metadata(&src)? else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(file_name) = src.file_name().map(OsString::from) else {
            continue;
        };
        let bytes = match fs::read(&src) {
            Ok(bytes) => bytes,
            Err(error) => {
                let rollback_result = restore_avatars_from_backup(
                    live_avatars_dir,
                    backup_avatars_dir,
                    touched_avatar_names,
                );
                touched_avatar_names.clear();
                let base_msg = format!("Failed to read staged avatar {}: {}", src.display(), error);
                if let Err(rollback_errors) = rollback_result {
                    return Err(DomainError::InternalError(format!(
                        "{base_msg}; additionally failed to restore User Avatars from backup {}: {}",
                        backup_avatars_dir.display(),
                        rollback_errors.join("; ")
                    )));
                }
                return Err(DomainError::InternalError(base_msg));
            }
        };
        let dst = live_avatars_dir.join(&file_name);
        touched_avatar_names.push(file_name);
        if let Err(error) = persist_bytes_file_blocking(&dst, &bytes) {
            let rollback_result = restore_avatars_from_backup(
                live_avatars_dir,
                backup_avatars_dir,
                touched_avatar_names,
            );
            touched_avatar_names.clear();
            if let Err(rollback_errors) = rollback_result {
                return Err(DomainError::InternalError(format!(
                    "{error}; additionally failed to restore User Avatars from backup {}: {}",
                    backup_avatars_dir.display(),
                    rollback_errors.join("; ")
                )));
            }
            return Err(error);
        }
    }

    Ok(())
}

fn restore_avatars_from_backup(
    live_avatars_dir: &Path,
    backup_avatars_dir: &Path,
    touched_avatar_names: &[OsString],
) -> Result<(), Vec<String>> {
    let mut errors = Vec::<String>::new();
    for file_name in touched_avatar_names {
        let live_path = live_avatars_dir.join(file_name);
        let backup_path = backup_avatars_dir.join(file_name);
        if backup_path.exists() {
            match fs::read(&backup_path) {
                Ok(original_bytes) => {
                    if let Err(err) = persist_bytes_file_blocking(&live_path, &original_bytes) {
                        errors.push(format!(
                            "restore {} from {} failed: {err}",
                            live_path.display(),
                            backup_path.display()
                        ));
                    }
                }
                Err(err) => {
                    errors.push(format!(
                        "read backup avatar {} failed: {err}",
                        backup_path.display()
                    ));
                }
            }
        } else if let Err(err) = fs::remove_file(&live_path)
            && err.kind() != ErrorKind::NotFound
        {
            errors.push(format!(
                "remove newly staged avatar {} failed: {err}",
                live_path.display()
            ));
        }
    }
    if !backup_avatars_dir.is_dir() {
        match fs::remove_dir(live_avatars_dir) {
            Ok(()) => {}
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    || error.kind() == ErrorKind::DirectoryNotEmpty
                    || error.raw_os_error() == Some(145) => {}
            Err(error) => {
                errors.push(format!(
                    "remove empty live User Avatars dir {} failed: {error}",
                    live_avatars_dir.display()
                ));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Imports a normalized legacy flat directory (e.g., from a legacy SillyTavern or
/// pre-SQLite TauriTavern Data Archive) into an existing `SqliteLibrary` as an
/// atomic overlay transaction, returning the report and exact migrated file list.
pub fn import_flat_directory_overlay(
    library: &SqliteLibrary,
    normalized_root: &Path,
) -> Result<(FullMigrationReport, Vec<MigratedFileRecord>), DomainError> {
    library.with_tx(|tx| {
        let (core, mut migrated_files) =
            migrate_core_flat_data_in_tx(tx, normalized_root, MigrationMode::ArchiveOverlayImport)?;
        let (userdata, world_info_digest, userdata_files) = migrate_userdata_flat_data_in_tx(
            tx,
            normalized_root,
            MigrationMode::ArchiveOverlayImport,
        )?;
        migrated_files.extend(userdata_files);
        Ok((
            FullMigrationReport {
                core,
                userdata,
                world_info_digest,
                backup_dir: None,
                retained_legacy_cleanup_paths: Vec::new(),
            },
            migrated_files,
        ))
    })
}

/// Inserts or incrementally updates a world info document (preserving exact UTF-8 `raw_json`)
/// along with its indexed entries. Unchanged entries skip SQL/FTS5 writes completely.
pub fn upsert_world_info_in_tx(
    tx: &Transaction<'_>,
    name: &str,
    raw_bytes: &[u8],
    updated_at_ms: i64,
) -> Result<usize, DomainError> {
    let parsed = parse_world_info_for_sqlite(name, raw_bytes)?;

    let exists = tx
        .query_row("SELECT 1 FROM world_infos WHERE name = ?1", [name], |_| {
            Ok(true)
        })
        .optional()
        .map_err(|e| map_sqlite_error("Check existing world_info row", e))?
        .unwrap_or(false);

    if exists {
        tx.execute(
            "UPDATE world_infos
             SET display_name = ?1,
                 extensions_raw = ?2,
                 raw_json = ?3,
                 entry_count = ?4,
                 updated_at_ms = ?5
             WHERE name = ?6",
            params![
                parsed.display_name,
                parsed.extensions_raw,
                parsed.raw_json,
                parsed.entries.len() as i64,
                updated_at_ms,
                name,
            ],
        )
        .map_err(|e| map_sqlite_error("Update world_info row", e))?;

        let mut existing_entries = HashMap::<String, (String, i64)>::new();
        {
            let mut select_stmt = tx
                .prepare_cached(
                    "SELECT uid, entry_raw_json, entry_order
                     FROM world_info_entries
                     WHERE world_name = ?1",
                )
                .map_err(|e| map_sqlite_error("Prepare world_info_entries diff scan", e))?;
            let rows = select_stmt
                .query_map([name], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| map_sqlite_error("Scan existing world_info_entries", e))?;
            for row in rows {
                let (uid, raw, order) =
                    row.map_err(|e| map_sqlite_error("Read existing world_info_entry", e))?;
                existing_entries.insert(uid, (raw, order));
            }
        }

        let mut update_stmt = tx
            .prepare_cached(
                "UPDATE world_info_entries
                 SET comment = ?1,
                     keys_text = ?2,
                     secondary_keys_text = ?3,
                     content = ?4,
                     entry_raw_json = ?5,
                     entry_order = ?6
                 WHERE world_name = ?7 AND uid = ?8",
            )
            .map_err(|e| map_sqlite_error("Prepare world_info_entries update", e))?;
        let mut insert_stmt = tx
            .prepare_cached(
                "INSERT INTO world_info_entries
                    (world_name, uid, comment, keys_text, secondary_keys_text, content, entry_raw_json, entry_order)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(|e| map_sqlite_error("Prepare world_info_entries insert", e))?;

        for entry in &parsed.entries {
            match existing_entries.remove(&entry.uid) {
                Some((prev_raw, prev_order))
                    if prev_raw == entry.entry_raw_json && prev_order == entry.entry_order =>
                {
                    continue;
                }
                Some(_) => {
                    update_stmt
                        .execute(params![
                            entry.comment,
                            entry.keys_text,
                            entry.secondary_keys_text,
                            entry.content,
                            entry.entry_raw_json,
                            entry.entry_order,
                            name,
                            entry.uid,
                        ])
                        .map_err(|e| map_sqlite_error("Update changed world_info_entry", e))?;
                }
                None => {
                    insert_stmt
                        .execute(params![
                            name,
                            entry.uid,
                            entry.comment,
                            entry.keys_text,
                            entry.secondary_keys_text,
                            entry.content,
                            entry.entry_raw_json,
                            entry.entry_order,
                        ])
                        .map_err(|e| map_sqlite_error("Insert new world_info_entry", e))?;
                }
            }
        }

        if !existing_entries.is_empty() {
            let mut delete_stmt = tx
                .prepare_cached("DELETE FROM world_info_entries WHERE world_name = ?1 AND uid = ?2")
                .map_err(|e| map_sqlite_error("Prepare world_info_entries delete", e))?;
            for removed_uid in existing_entries.keys() {
                delete_stmt
                    .execute(params![name, removed_uid])
                    .map_err(|e| map_sqlite_error("Delete removed world_info_entry", e))?;
            }
        }

        return Ok(parsed.entries.len());
    }

    tx.execute(
        "INSERT INTO world_infos (name, display_name, extensions_raw, raw_json, entry_count, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            name,
            parsed.display_name,
            parsed.extensions_raw,
            parsed.raw_json,
            parsed.entries.len() as i64,
            updated_at_ms,
        ],
    )
    .map_err(|e| map_sqlite_error("Insert world_info row", e))?;

    let mut stmt = tx
        .prepare_cached(
            "INSERT INTO world_info_entries
                (world_name, uid, comment, keys_text, secondary_keys_text, content, entry_raw_json, entry_order)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(|e| map_sqlite_error("Prepare world_info_entries insert", e))?;

    for entry in &parsed.entries {
        stmt.execute(params![
            name,
            entry.uid,
            entry.comment,
            entry.keys_text,
            entry.secondary_keys_text,
            entry.content,
            entry.entry_raw_json,
            entry.entry_order,
        ])
        .map_err(|e| map_sqlite_error("Insert world_info_entry row", e))?;
    }

    Ok(parsed.entries.len())
}

pub fn migrate_userdata_flat_data_in_tx(
    tx: &Transaction<'_>,
    source_root: &Path,
    mode: MigrationMode,
) -> Result<(UserdataMigrationCounts, String, Vec<MigratedFileRecord>), DomainError> {
    let default_user = source_root.join("default-user");
    let private_root = source_root.join("_tauritavern");
    let mut counts = UserdataMigrationCounts::default();
    let mut expected_world_hashes = BTreeMap::<String, String>::new();
    let mut migrated_files = Vec::<MigratedFileRecord>::new();

    // 1. World infos (`default-user/worlds/*.json`, strict lowercase `.json`, exact whitespace preserved)
    let worlds_dir = default_user.join("worlds");
    if existing_dir(&worlds_dir)? {
        for file_path in read_dir_entries_sorted(&worlds_dir)? {
            let Some(meta) = probe_path_metadata(&file_path)? else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(name) = file_name.strip_suffix(".json") else {
                continue;
            };
            let bytes = fs::read(&file_path).map_err(|e| {
                DomainError::InternalError(format!(
                    "Failed to read world info {}: {e}",
                    file_path.display()
                ))
            })?;
            let mtime_ms = file_mtime_ms(&file_path);
            let entry_count = upsert_world_info_in_tx(tx, name, &bytes, mtime_ms).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Migration failed parsing world info {}: {}",
                    file_path.display(),
                    e
                ))
            })?;
            record_migrated_file_bytes(&mut migrated_files, source_root, &file_path, &bytes)?;
            expected_world_hashes.insert(name.to_string(), sha256_hex(&bytes));
            counts.world_infos += 1;
            counts.world_info_entries += entry_count;
        }
    }

    // 2. Character PNG metadata index (physical PNG files stay on disk untouched)
    let characters_dir = default_user.join("characters");
    if existing_dir(&characters_dir)? {
        for png_path in read_dir_entries_sorted(&characters_dir)? {
            let Some(meta) = probe_path_metadata(&png_path)? else {
                continue;
            };
            if !meta.is_file()
                || !png_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
            {
                continue;
            }
            let Some(avatar) = png_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let bytes = fs::read(&png_path).map_err(|e| {
                DomainError::InternalError(format!(
                    "Failed to read character PNG {}: {e}",
                    png_path.display()
                ))
            })?;
            let Ok(card_json) = read_character_data_from_png(&bytes) else {
                // Non-character PNG assets inside `characters/` are skipped safely.
                continue;
            };
            let parsed_value: Value = match serde_json::from_str(&card_json) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let char_name = parsed_value
                .get("data")
                .and_then(|d| d.get("name"))
                .and_then(|v| v.as_str())
                .or_else(|| parsed_value.get("name").and_then(|v| v.as_str()))
                .unwrap_or_else(|| avatar.strip_suffix(".png").unwrap_or(avatar))
                .to_string();
            let chat_stem = parsed_value
                .get("chat")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned);
            let png_size = meta.len() as i64;
            let png_mtime_ms = file_modified_millis(&meta);
            let png_ctime_ms = file_ctime_millis(&meta).unwrap_or(png_mtime_ms);
            let stem = png_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_else(|| avatar.strip_suffix(".png").unwrap_or(avatar));
            let shallow_json = match decode_character(card_json.clone()) {
                Ok(mut decoded) => {
                    if png_ctime_ms > 0 {
                        decoded.date_added = png_ctime_ms;
                    } else if png_mtime_ms > 0 {
                        decoded.date_added = png_mtime_ms;
                    }
                    decoded.avatar = avatar.to_owned();
                    decoded.file_name = Some(stem.to_owned());
                    let shallow = decoded.into_shallow();
                    serde_json::to_string(&shallow).unwrap_or_else(|_| {
                        serde_json::json!({
                            "name": char_name,
                            "avatar": avatar,
                            "chat": chat_stem,
                        })
                        .to_string()
                    })
                }
                Err(_) => serde_json::json!({
                    "name": char_name,
                    "avatar": avatar,
                    "chat": chat_stem,
                })
                .to_string(),
            };

            tx.execute(
                "INSERT OR REPLACE INTO characters (
                    avatar, name, chat_stem, shallow_json, full_card_json,
                    png_size, png_mtime_ms, png_ctime_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    avatar,
                    char_name,
                    chat_stem,
                    shallow_json,
                    card_json,
                    png_size,
                    png_mtime_ms,
                    png_ctime_ms,
                    png_mtime_ms,
                ],
            )
            .map_err(|e| map_sqlite_error("Insert migrated character metadata", e))?;
            counts.characters += 1;
        }
    }

    // 3. Agent profiles (`_tauritavern/agent-profiles/profiles/*.json`)
    let profiles_dir = private_root.join("agent-profiles").join("profiles");
    if existing_dir(&profiles_dir)? {
        for file_path in sorted_json_files(&profiles_dir)? {
            let Some(id) = file_path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let raw = read_utf8_json_file(&file_path)?;
            let mtime_ms = file_mtime_ms(&file_path);
            tx.execute(
                "INSERT OR REPLACE INTO agent_profiles (id, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![id, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Insert agent_profile", e))?;
            record_migrated_file_bytes(
                &mut migrated_files,
                source_root,
                &file_path,
                raw.as_bytes(),
            )?;
            counts.agent_profiles += 1;
        }
    }

    // 4. Agent workspaces structured data (`_tauritavern/agent-workspaces/`)
    let ws_root = private_root.join("agent-workspaces");
    if existing_dir(&ws_root)? {
        migrate_agent_workspaces_in_tx(
            tx,
            &ws_root,
            source_root,
            &mut counts,
            &mut migrated_files,
        )?;
    }

    // 5. Verification gate for world_info raw byte SHA-256 & counts
    let digest_material: String = expected_world_hashes
        .iter()
        .map(|(name, hash)| format!("{name}={hash}"))
        .collect::<Vec<_>>()
        .join("\n");
    let world_info_digest = sha256_hex(digest_material.as_bytes());

    if mode == MigrationMode::StartupAutoMigrate {
        verify_userdata_migration_in_tx(tx, &counts, &expected_world_hashes)?;
    }

    Ok((counts, world_info_digest, migrated_files))
}

fn migrate_agent_workspaces_in_tx(
    tx: &Transaction<'_>,
    ws_root: &Path,
    source_root: &Path,
    counts: &mut UserdataMigrationCounts,
    migrated_files: &mut Vec<MigratedFileRecord>,
) -> Result<(), DomainError> {
    let sessions_root = ws_root.join("sessions");
    if existing_dir(&sessions_root)? {
        let profile_path = sessions_root.join("profile.json");
        if existing_file(&profile_path)? {
            let raw = read_utf8_json_file(&profile_path)?;
            let mtime_ms = file_mtime_ms(&profile_path);
            tx.execute(
                "INSERT OR REPLACE INTO agent_session_meta (key, raw_json, updated_at_ms)
                 VALUES ('profile', ?1, ?2)",
                params![raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Insert agent_session_meta", e))?;
            record_migrated_file_bytes(migrated_files, source_root, &profile_path, raw.as_bytes())?;
        }

        for session_dir in read_dir_entries_sorted(&sessions_root)? {
            let Some(meta) = probe_path_metadata(&session_dir)? else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let Some(session_id) = session_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let session_file = session_dir.join("session.json");
            if existing_file(&session_file)? {
                let raw = read_utf8_json_file(&session_file)?;
                let mtime_ms = file_mtime_ms(&session_file);
                tx.execute(
                    "INSERT OR REPLACE INTO agent_sessions (session_id, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![session_id, raw, mtime_ms],
                )
                .map_err(|e| map_sqlite_error("Insert agent_session", e))?;
                record_migrated_file_bytes(
                    migrated_files,
                    source_root,
                    &session_file,
                    raw.as_bytes(),
                )?;
                counts.agent_sessions += 1;

                let history_file = session_dir.join("history.jsonl");
                if existing_file(&history_file)? {
                    let (msg_count, history_text) =
                        import_agent_session_history_in_tx(tx, session_id, &history_file)?;
                    counts.agent_session_messages += msg_count;
                    record_migrated_file_bytes(
                        migrated_files,
                        source_root,
                        &history_file,
                        history_text.as_bytes(),
                    )?;
                }
            }

            let runs_dir = session_dir.join("runs");
            if existing_dir(&runs_dir)? {
                import_agent_runs_dir_in_tx(
                    tx,
                    "session",
                    session_id,
                    Some(session_id),
                    &runs_dir,
                    ws_root,
                    source_root,
                    counts,
                    migrated_files,
                )?;
            }
        }
    }

    let chats_root = ws_root.join("chats");
    if existing_dir(&chats_root)? {
        for chat_dir in read_dir_entries_sorted(&chats_root)? {
            let Some(meta) = probe_path_metadata(&chat_dir)? else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let Some(workspace_key) = chat_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let runs_dir = chat_dir.join("runs");
            if existing_dir(&runs_dir)? {
                import_agent_runs_dir_in_tx(
                    tx,
                    "chat",
                    workspace_key,
                    None,
                    &runs_dir,
                    ws_root,
                    source_root,
                    counts,
                    migrated_files,
                )?;
            }
            let persistent_dir = chat_dir.join("persistent-states");
            if existing_dir(&persistent_dir)? {
                for state_dir in read_dir_entries_sorted(&persistent_dir)? {
                    let Some(state_meta) = probe_path_metadata(&state_dir)? else {
                        continue;
                    };
                    if !state_meta.is_dir() {
                        continue;
                    }
                    let Some(state_id) = state_dir.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let manifest_file = state_dir.join("manifest.json");
                    if existing_file(&manifest_file)? {
                        let raw = read_utf8_json_file(&manifest_file)?;
                        let mtime_ms = file_mtime_ms(&manifest_file);
                        tx.execute(
                            "INSERT OR REPLACE INTO agent_persistent_state_manifests
                                (workspace_key, state_id, raw_json, updated_at_ms)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![workspace_key, state_id, raw, mtime_ms],
                        )
                        .map_err(|e| {
                            map_sqlite_error("Insert agent_persistent_state_manifest", e)
                        })?;
                        // Physical persistent-state files (including manifest.json) stay on disk.
                        counts.agent_persistent_state_manifests += 1;
                    }
                }
            }
        }
    }

    Ok(())
}

fn import_agent_session_history_in_tx(
    tx: &Transaction<'_>,
    session_id: &str,
    history_file: &Path,
) -> Result<(usize, String), DomainError> {
    let text = fs::read_to_string(history_file).map_err(|e| {
        DomainError::InternalError(format!(
            "Failed to read agent session history {}: {e}",
            history_file.display()
        ))
    })?;
    tx.execute(
        "DELETE FROM agent_session_messages WHERE session_id = ?1",
        [session_id],
    )
    .map_err(|e| map_sqlite_error("Clear existing agent_session_messages", e))?;

    let mut stmt = tx
        .prepare_cached(
            "INSERT INTO agent_session_messages (session_id, seq, raw_json) VALUES (?1, ?2, ?3)",
        )
        .map_err(|e| map_sqlite_error("Prepare agent_session_messages insert", e))?;

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).map_err(|e| {
            DomainError::InvalidData(format!(
                "Invalid JSON in {} line {}: {e}",
                history_file.display(),
                idx + 1
            ))
        })?;
        let seq = val
            .get("seq")
            .and_then(|v| v.as_i64())
            .unwrap_or((count + 1) as i64);
        stmt.execute(params![session_id, seq, trimmed])
            .map_err(|e| map_sqlite_error("Insert agent_session_message", e))?;
        count += 1;
    }
    Ok((count, text))
}

#[allow(clippy::too_many_arguments)]
fn import_agent_runs_dir_in_tx(
    tx: &Transaction<'_>,
    scope_kind: &str,
    scope_id: &str,
    session_id: Option<&str>,
    runs_dir: &Path,
    ws_root: &Path,
    source_root: &Path,
    counts: &mut UserdataMigrationCounts,
    migrated_files: &mut Vec<MigratedFileRecord>,
) -> Result<(), DomainError> {
    for run_dir in read_dir_entries_sorted(runs_dir)? {
        let Some(meta) = probe_path_metadata(&run_dir)? else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let Some(run_id) = run_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let run_file = run_dir.join("run.json");
        if !existing_file(&run_file)? {
            continue;
        }
        let raw_json = read_utf8_json_file(&run_file)?;
        let parsed_run: Value = serde_json::from_str(&raw_json).map_err(|e| {
            DomainError::InvalidData(format!(
                "Invalid agent run JSON {}: {e}",
                run_file.display()
            ))
        })?;
        let status = parsed_run
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let mtime_ms = file_mtime_ms(&run_file);
        let created_at_ms = parsed_run
            .get("created_at_ms")
            .or_else(|| parsed_run.get("createdAtMs"))
            .and_then(|v| v.as_i64())
            .unwrap_or(mtime_ms);
        let updated_at_ms = parsed_run
            .get("updated_at_ms")
            .or_else(|| parsed_run.get("updatedAtMs"))
            .and_then(|v| v.as_i64())
            .unwrap_or(mtime_ms);

        let summary_path = ws_root
            .join("index")
            .join("run-summaries")
            .join(format!("{run_id}.json"));
        let checkpoint_path = run_dir.join("checkpoints/latest.json");
        let manifest_path = run_dir.join("manifest.json");
        let input_prompt_path = run_dir.join("input/prompt_snapshot.json");
        let input_profile_path = run_dir.join("input/resolved_profile.json");
        let input_persist_path = run_dir.join("input/persist_snapshot.json");

        let summary_json = optional_json_file(&summary_path, source_root, migrated_files)?;
        let checkpoint_json = optional_json_file(&checkpoint_path, source_root, migrated_files)?;
        let manifest_json = optional_json_file(&manifest_path, source_root, migrated_files)?;
        let input_prompt_json =
            optional_json_file(&input_prompt_path, source_root, migrated_files)?;
        let input_profile_json =
            optional_json_file(&input_profile_path, source_root, migrated_files)?;
        let input_persist_json =
            optional_json_file(&input_persist_path, source_root, migrated_files)?;

        tx.execute("DELETE FROM agent_runs WHERE run_id = ?1", [run_id])
            .map_err(|e| map_sqlite_error("Clear existing agent_run", e))?;
        tx.execute(
            "INSERT INTO agent_runs (
                run_id, scope_kind, scope_id, session_id, status,
                created_at_ms, updated_at_ms, raw_json, summary_json,
                checkpoint_json, manifest_json, input_prompt_json,
                input_profile_json, input_persist_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                run_id,
                scope_kind,
                scope_id,
                session_id,
                status,
                created_at_ms,
                updated_at_ms,
                raw_json,
                summary_json,
                checkpoint_json,
                manifest_json,
                input_prompt_json,
                input_profile_json,
                input_persist_json,
            ],
        )
        .map_err(|e| map_sqlite_error("Insert agent_run", e))?;
        record_migrated_file_bytes(migrated_files, source_root, &run_file, raw_json.as_bytes())?;
        counts.agent_runs += 1;

        let events_file = run_dir.join("events.jsonl");
        if existing_file(&events_file)? {
            let text = fs::read_to_string(&events_file).map_err(|e| {
                DomainError::InternalError(format!("Failed to read {}: {e}", events_file.display()))
            })?;
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO agent_run_events (run_id, seq, invocation_id, raw_json)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| map_sqlite_error("Prepare agent_run_events insert", e))?;
            let mut seq_counter = 0i64;
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let val: Value = serde_json::from_str(trimmed).map_err(|e| {
                    DomainError::InvalidData(format!(
                        "Invalid event JSON in {} line {}: {e}",
                        events_file.display(),
                        idx + 1
                    ))
                })?;
                seq_counter += 1;
                let seq = val
                    .get("seq")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(seq_counter);
                let invocation_id = val
                    .get("invocation_id")
                    .or_else(|| val.get("invocationId"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                stmt.execute(params![run_id, seq, invocation_id, trimmed])
                    .map_err(|e| map_sqlite_error("Insert agent_run_event", e))?;
                counts.agent_run_events += 1;
            }
            record_migrated_file_bytes(migrated_files, source_root, &events_file, text.as_bytes())?;
        }

        let inv_dir = run_dir.join("invocations");
        if existing_dir(&inv_dir)? {
            for inv_path in sorted_json_files(&inv_dir)? {
                let Some(inv_id) = inv_path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let raw = read_utf8_json_file(&inv_path)?;
                tx.execute(
                    "INSERT OR REPLACE INTO agent_run_invocations (run_id, invocation_id, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![run_id, inv_id, raw],
                )
                .map_err(|e| map_sqlite_error("Insert agent_run_invocation", e))?;
                record_migrated_file_bytes(migrated_files, source_root, &inv_path, raw.as_bytes())?;
                counts.agent_run_invocations += 1;
            }
        }

        let tasks_dir = run_dir.join("tasks");
        if existing_dir(&tasks_dir)? {
            for task_path in sorted_json_files(&tasks_dir)? {
                let Some(task_id) = task_path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let raw = read_utf8_json_file(&task_path)?;
                tx.execute(
                    "INSERT OR REPLACE INTO agent_run_tasks (run_id, task_id, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![run_id, task_id, raw],
                )
                .map_err(|e| map_sqlite_error("Insert agent_run_task", e))?;
                record_migrated_file_bytes(
                    migrated_files,
                    source_root,
                    &task_path,
                    raw.as_bytes(),
                )?;
                counts.agent_run_tasks += 1;
            }
        }
    }

    Ok(())
}

fn optional_json_file(
    path: &Path,
    source_root: &Path,
    migrated_files: &mut Vec<MigratedFileRecord>,
) -> Result<Option<String>, DomainError> {
    if existing_file(path)? {
        let raw = read_utf8_json_file(path)?;
        record_migrated_file_bytes(migrated_files, source_root, path, raw.as_bytes())?;
        Ok(Some(raw))
    } else {
        Ok(None)
    }
}

fn verify_userdata_table_count(
    tx: &Transaction<'_>,
    table: &str,
    expected: usize,
) -> Result<(), DomainError> {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    let actual: i64 = tx
        .query_row(&sql, [], |r| r.get(0))
        .map_err(|e| map_sqlite_error(&format!("Verify {table} count"), e))?;
    if actual as usize != expected {
        return Err(DomainError::InternalError(format!(
            "SQLite userdata migration count verification mismatch for {table}: expected {expected}, got {actual}"
        )));
    }
    Ok(())
}

fn verify_userdata_migration_in_tx(
    tx: &Transaction<'_>,
    expected: &UserdataMigrationCounts,
    expected_world_hashes: &BTreeMap<String, String>,
) -> Result<(), DomainError> {
    verify_userdata_table_count(tx, "world_infos", expected.world_infos)?;
    verify_userdata_table_count(tx, "world_info_entries", expected.world_info_entries)?;
    verify_userdata_table_count(tx, "characters", expected.characters)?;
    verify_userdata_table_count(tx, "agent_profiles", expected.agent_profiles)?;
    verify_userdata_table_count(tx, "agent_sessions", expected.agent_sessions)?;
    verify_userdata_table_count(
        tx,
        "agent_session_messages",
        expected.agent_session_messages,
    )?;
    verify_userdata_table_count(tx, "agent_runs", expected.agent_runs)?;
    verify_userdata_table_count(tx, "agent_run_events", expected.agent_run_events)?;
    verify_userdata_table_count(tx, "agent_run_invocations", expected.agent_run_invocations)?;
    verify_userdata_table_count(tx, "agent_run_tasks", expected.agent_run_tasks)?;
    verify_userdata_table_count(
        tx,
        "agent_persistent_state_manifests",
        expected.agent_persistent_state_manifests,
    )?;

    // Verify every world_info document retained exact byte-for-byte SHA-256 fidelity.
    let mut stmt = tx
        .prepare("SELECT name, raw_json FROM world_infos")
        .map_err(|e| map_sqlite_error("Prepare world_info byte verification", e))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| map_sqlite_error("Query world_info byte verification", e))?;
    for row in rows {
        let (name, raw_json) =
            row.map_err(|e| map_sqlite_error("Read world_info verification row", e))?;
        let Some(expected_hash) = expected_world_hashes.get(&name) else {
            return Err(DomainError::InternalError(format!(
                "Unexpected world_info '{}' in verification",
                name
            )));
        };
        let actual_hash = sha256_hex(raw_json.as_bytes());
        if &actual_hash != expected_hash {
            return Err(DomainError::InternalError(format!(
                "World info '{}' byte hash mismatch during migration",
                name
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::png_card_metadata::write_character_data_to_png;
    use tt_adapter_storage_core::sqlite::migration::is_flat_migration_completed;

    fn minimal_png_with_card(card_json: &str) -> Vec<u8> {
        let mut png_bytes = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
        image::ImageEncoder::write_image(
            encoder,
            &[0u8, 0, 0, 255],
            1,
            1,
            image::ExtendedColorType::Rgba8,
        )
        .expect("encode 1x1 png");
        write_character_data_to_png(&png_bytes, card_json).expect("embed card")
    }

    #[test]
    fn full_flat_migration_preserves_world_info_raw_bytes_and_fts_and_agent_records() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let user = root.join("default-user");
        fs::create_dir_all(user.join("worlds")).unwrap();
        fs::create_dir_all(user.join("characters")).unwrap();
        fs::create_dir_all(user.join("chats/Alice")).unwrap();
        fs::create_dir_all(root.join("_tauritavern/agent-profiles/profiles")).unwrap();
        fs::create_dir_all(root.join("_tauritavern/agent-workspaces/sessions/s1/runs/r1")).unwrap();

        // Exact key order, big integer > 2^53, and leading-space name must stay intact.
        let raw_lore = r#"{"z_custom":9007199254740993,"name":"Star Lore","entries":{"0":{"uid":0,"comment":"星穹设定","key":["star","星穹"],"keysecondary":["cosmos"],"content":"银河深处的古老遗迹"}}}"#;
        fs::write(user.join("worlds/ StarLore.json"), raw_lore).unwrap();
        // Uppercase `.JSON` must be ignored per lowercase `.json` contract.
        fs::write(user.join("worlds/Ignored.JSON"), r#"{"entries":{}}"#).unwrap();

        let png_bytes = minimal_png_with_card(r#"{"name":"Alice","data":{"name":"Alice"}}"#);
        fs::write(user.join("characters/Alice.png"), png_bytes).unwrap();
        fs::write(
            user.join("chats/Alice/c1.jsonl"),
            "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"Alice\",\"mes\":\"Hello\"}\n",
        )
        .unwrap();
        fs::write(
            root.join("_tauritavern/agent-profiles/profiles/p1.json"),
            r#"{"id":"p1","name":"Default"}"#,
        )
        .unwrap();
        fs::write(
            root.join("_tauritavern/agent-workspaces/sessions/s1/session.json"),
            r#"{"id":"s1","title":"Session 1"}"#,
        )
        .unwrap();
        fs::write(
            root.join("_tauritavern/agent-workspaces/sessions/s1/history.jsonl"),
            "{\"seq\":1,\"role\":\"user\",\"content\":\"hi\"}\n",
        )
        .unwrap();
        fs::write(
            root.join("_tauritavern/agent-workspaces/sessions/s1/runs/r1/run.json"),
            r#"{"id":"r1","status":"completed"}"#,
        )
        .unwrap();
        fs::write(
            root.join("_tauritavern/agent-workspaces/sessions/s1/runs/r1/events.jsonl"),
            "{\"seq\":1,\"kind\":\"started\"}\n",
        )
        .unwrap();

        let library = SqliteLibrary::open(root).expect("open library");
        let report = run_full_flat_migration_if_needed(&library)
            .expect("full migration")
            .expect("should execute");

        assert!(report.backup_dir.is_some());
        assert_eq!(report.core.counts.character_chats, 1);
        assert_eq!(report.userdata.world_infos, 1);
        assert_eq!(report.userdata.world_info_entries, 1);
        assert_eq!(report.userdata.characters, 1);
        assert_eq!(report.userdata.agent_profiles, 1);
        assert_eq!(report.userdata.agent_sessions, 1);
        assert_eq!(report.userdata.agent_session_messages, 1);
        assert_eq!(report.userdata.agent_runs, 1);
        assert_eq!(report.userdata.agent_run_events, 1);

        // Verify byte-exact world_info raw_json & FTS5 search hit.
        let (stored_raw, fts_hits): (String, i64) = library
            .with_read(|conn| {
                let raw: String = conn
                    .query_row(
                        "SELECT raw_json FROM world_infos WHERE name = ' StarLore'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read raw world info", e))?;
                let hits: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM world_info_entries_fts WHERE world_info_entries_fts MATCH '\"古老遗迹\"'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("query world_info fts", e))?;
                Ok((raw, hits))
            })
            .unwrap();
        assert_eq!(stored_raw, raw_lore);
        assert_eq!(fts_hits, 1);

        // Verify physical PNG file untouched.
        assert!(user.join("characters/Alice.png").is_file());

        // Second call is an O(1) no-op.
        assert!(
            run_full_flat_migration_if_needed(&library)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn full_migration_rolls_back_core_and_userdata_atomically_on_bad_world_info() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let user = root.join("default-user");
        fs::create_dir_all(user.join("worlds")).unwrap();
        fs::create_dir_all(user.join("chats/Alice")).unwrap();

        fs::write(
            user.join("chats/Alice/c1.jsonl"),
            "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"Alice\",\"mes\":\"Hello\"}\n",
        )
        .unwrap();
        // Missing required `entries` key -> must fail & roll back BOTH core and userdata!
        fs::write(user.join("worlds/Broken.json"), r#"{"name":"Broken"}"#).unwrap();

        let library = SqliteLibrary::open(root).expect("open library");
        let err = run_full_flat_migration_if_needed(&library).unwrap_err();
        assert!(matches!(err, DomainError::InvalidData(_)));

        assert!(!is_flat_migration_completed(&library).unwrap());
        let chat_count: i64 = library
            .with_read(|conn| {
                conn.query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count chats", e))
            })
            .unwrap();
        assert_eq!(
            chat_count, 0,
            "core chats must roll back with userdata failure"
        );
    }

    #[test]
    fn persona_avatar_rollback_failure_propagates_context_and_preserves_retry_materials() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let user = root.join("default-user");
        let live_avatars = user.join("User Avatars");
        fs::create_dir_all(&live_avatars).unwrap();
        fs::write(user.join("settings.json"), r#"{"theme":"orig"}"#).unwrap();
        fs::write(live_avatars.join("a.png"), b"orig-a-bytes").unwrap();
        // Pre-create `b.png` as a non-empty directory so publishing staged `b.png` fails AFTER `a.png` was written!
        fs::create_dir_all(live_avatars.join("b.png")).unwrap();
        fs::write(live_avatars.join("b.png/keep"), b"dir-blocker").unwrap();

        let library = SqliteLibrary::open(root).expect("open library");
        let root_for_cb = root.to_path_buf();
        let err = run_full_flat_migration_if_needed_with_personas(
            &library,
            move |staged_user_root, _live_user_root| {
                let staged_avatars = staged_user_root.join("User Avatars");
                fs::create_dir_all(&staged_avatars).unwrap();
                fs::write(staged_avatars.join("a.png"), b"new-a-bytes").unwrap();
                fs::write(staged_avatars.join("b.png"), b"new-b-bytes").unwrap();

                // Simulate backup avatar becoming unreadable/corrupted (replace backup `a.png` with a directory)
                // so rollback of `a.png` fails when `b.png` publish fails.
                let private_root = root_for_cb.join("_tauritavern");
                for entry in fs::read_dir(&private_root).unwrap() {
                    let p = entry.unwrap().path();
                    if p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("legacy-flat-backup-"))
                    {
                        let bk_a = p.join("default-user/User Avatars/a.png");
                        fs::remove_file(&bk_a).unwrap();
                        fs::create_dir_all(&bk_a).unwrap();
                    }
                }
                Ok(())
            },
        )
        .expect_err("avatar publish + rollback failure must propagate full error context");

        let msg = err.to_string();
        assert!(
            msg.contains("additionally failed to restore User Avatars from backup"),
            "missing rollback error context: {msg}"
        );

        // Retry materials (staging dir + backup dir) MUST be preserved on disk when rollback fails.
        let private_entries: Vec<String> = fs::read_dir(root.join("_tauritavern"))
            .unwrap()
            .filter_map(|e| e.ok().and_then(|d| d.file_name().into_string().ok()))
            .collect();
        assert!(
            private_entries
                .iter()
                .any(|n| n.starts_with(".migration-staging-")),
            "staging retry materials must be preserved on rollback failure: {private_entries:?}"
        );
        assert!(
            private_entries
                .iter()
                .any(|n| n.starts_with("legacy-flat-backup-")),
            "backup directory must remain intact: {private_entries:?}"
        );
    }

    #[test]
    fn persona_migration_retains_same_length_settings_replaced_during_staging() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let user_dir = root.join("default-user");
        fs::create_dir_all(&user_dir).unwrap();
        let live_settings = user_dir.join("settings.json");
        let original = br#"{"username":"Alice-AAA"}"#;
        let replacement = br#"{"username":"Alice-BBB"}"#;
        assert_eq!(original.len(), replacement.len());
        fs::write(&live_settings, original).unwrap();

        let lib = SqliteLibrary::open(root).expect("open sqlite");
        let err = run_full_flat_migration_if_needed_with_personas(
            &lib,
            |staged_user_root, live_user_root| {
                // Convert staged settings to converted form.
                fs::write(
                    staged_user_root.join("settings.json"),
                    br#"{"username":"Alice-CONVERTED"}"#,
                )
                .unwrap();
                // Concurrently replace live settings.json with a same-length file B BEFORE SQL import.
                fs::write(live_user_root.join("settings.json"), replacement).unwrap();
                Ok(())
            },
        )
        .expect_err("cleanup must detect live settings.json replaced during persona staging");
        assert!(err.to_string().contains("default-user/settings.json"));
        assert_eq!(
            fs::read(&live_settings).unwrap(),
            replacement,
            "replaced same-length live settings.json must be preserved on disk"
        );
    }

    #[test]
    fn legacy_v2_cleanup_pending_vec_string_manifest_retains_existing_files_and_reports_them() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let chat_dir = root.join("default-user/chats/Alice");
        fs::create_dir_all(&chat_dir).unwrap();
        let legacy_file = chat_dir.join("c1.jsonl");
        let verified_file = chat_dir.join("verified.jsonl");
        fs::write(&legacy_file, b"keep-me-untouched").unwrap();
        let verified_bytes = b"safe-to-delete-verified";
        fs::write(&verified_file, verified_bytes).unwrap();

        // Seed a database matching revision `33cac00e` interrupted cleanup state:
        // user_version = 2, missing `chat_store_kv_v1_conflicts`, and path-only Vec<String>
        // entries (plus one fingerprinted entry to confirm mixed handling).
        let lib = SqliteLibrary::open(root).expect("open sqlite");
        let legacy_manifest = serde_json::json!([
            "default-user/chats/Alice/c1.jsonl",
            "default-user/chats/Alice/already_gone.jsonl",
            {
                "relative_path": "default-user/chats/Alice/verified.jsonl",
                "byte_len": verified_bytes.len(),
                "sha256": sha256_hex(verified_bytes)
            }
        ])
        .to_string();
        lib.with_write(|conn| {
            conn.execute("DROP TABLE chat_store_kv_v1_conflicts", [])
                .map_err(|e| map_sqlite_error("drop conflicts table", e))?;
            conn.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![META_FLAT_MIGRATION_STATE, MIGRATION_STATE_CLEANUP_PENDING],
            )
            .map_err(|e| map_sqlite_error("set cleanup_pending", e))?;
            conn.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![META_FLAT_MIGRATION_PENDING_CLEANUP, legacy_manifest],
            )
            .map_err(|e| map_sqlite_error("set legacy pending cleanup manifest", e))?;
            conn.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', '2')",
                [],
            )
            .map_err(|e| map_sqlite_error("set schema_version 2", e))?;
            conn.pragma_update(None, "user_version", 2i64)
                .map_err(|e| map_sqlite_error("set user_version 2", e))?;
            Ok(())
        })
        .unwrap();
        lib.close_all_connections().unwrap();
        drop(lib);

        // Reopen and resume migration: must NOT fail deserialization, must upgrade v2->v3,
        // must remove only the fingerprinted file, and must retain + report the legacy file.
        let reopened = SqliteLibrary::open(root).expect("reopen legacy cleanup_pending DB");
        assert_eq!(reopened.unresolved_v1_kv_conflicts().unwrap(), Vec::new());

        let report = run_full_flat_migration_if_needed(&reopened)
            .expect("resume must succeed without crashing on Vec<String> manifest")
            .expect("resume returns report listing retained legacy paths");
        assert_eq!(
            report.retained_legacy_cleanup_paths,
            vec!["default-user/chats/Alice/c1.jsonl".to_string()]
        );
        assert_eq!(
            fs::read(&legacy_file).unwrap(),
            b"keep-me-untouched",
            "legacy unverified file MUST remain untouched on disk"
        );
        assert!(
            !verified_file.exists(),
            "fingerprinted file whose digest matched MUST be cleaned up"
        );
        assert_eq!(
            reopened.legacy_unverified_cleanup_paths().unwrap(),
            vec!["default-user/chats/Alice/c1.jsonl".to_string()]
        );
        assert_eq!(
            reopened
                .get_meta(META_FLAT_MIGRATION_STATE)
                .unwrap()
                .as_deref(),
            Some(MIGRATION_STATE_COMPLETED)
        );
        assert_eq!(
            reopened
                .get_meta(META_FLAT_MIGRATION_PENDING_CLEANUP)
                .unwrap(),
            None
        );

        // Second reopen is strictly idempotent and preserves the explicit report list.
        assert_eq!(run_full_flat_migration_if_needed(&reopened).unwrap(), None);
        assert_eq!(
            reopened.legacy_unverified_cleanup_paths().unwrap(),
            vec!["default-user/chats/Alice/c1.jsonl".to_string()]
        );
    }
}
