use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tt_adapter_storage_core::sqlite::migration::{
    CoreMigrationSummary, META_FLAT_MIGRATION_BACKUP_DIR, META_FLAT_MIGRATION_REPORT,
    META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED, MigrationMode, create_legacy_flat_backup,
    file_mtime_ms, has_legacy_flat_data, is_flat_migration_completed, migrate_core_flat_data_in_tx,
    read_utf8_json_file, sha256_hex, sorted_json_files,
};
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, Transaction, params};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
use tt_domain::errors::DomainError;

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
}

/// Runs the complete single-transaction flat→SQLite migration (both `storage-core`
/// and `storage-userdata`) on first startup when legacy flat data exists.
///
/// Guarantees:
/// - Full backup created under `<data_root>/_tauritavern/legacy-flat-backup-<ts>/` before writing.
/// - Single `IMMEDIATE` transaction covers all domains with count + SHA-256 verification.
/// - On any failure, the transaction rolls back cleanly and legacy files remain untouched.
pub fn run_full_flat_migration_if_needed(
    library: &SqliteLibrary,
) -> Result<Option<FullMigrationReport>, DomainError> {
    if is_flat_migration_completed(library)? {
        return Ok(None);
    }

    let data_root = library.data_root().to_path_buf();
    if !has_legacy_flat_data(&data_root) {
        library.set_meta(META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED)?;
        return Ok(None);
    }

    let backup_dir = create_legacy_flat_backup(&data_root)?;
    let backup_str = backup_dir.display().to_string();

    let report = library.with_tx(|tx| {
        let core = migrate_core_flat_data_in_tx(tx, &data_root, MigrationMode::StartupAutoMigrate)?;
        let (userdata, world_info_digest) =
            migrate_userdata_flat_data_in_tx(tx, &data_root, MigrationMode::StartupAutoMigrate)?;

        let report = FullMigrationReport {
            core,
            userdata,
            world_info_digest,
            backup_dir: Some(backup_str.clone()),
        };

        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED],
        )
        .map_err(|e| map_sqlite_error("Record migration completion state", e))?;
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

        Ok(report)
    })?;

    Ok(Some(report))
}

/// Imports a normalized legacy flat directory (e.g., from a legacy SillyTavern or
/// pre-SQLite TauriTavern Data Archive) into an existing `SqliteLibrary` as an
/// atomic overlay transaction.
pub fn import_flat_directory_overlay(
    library: &SqliteLibrary,
    normalized_root: &Path,
) -> Result<FullMigrationReport, DomainError> {
    library.with_tx(|tx| {
        let core =
            migrate_core_flat_data_in_tx(tx, normalized_root, MigrationMode::ArchiveOverlayImport)?;
        let (userdata, world_info_digest) = migrate_userdata_flat_data_in_tx(
            tx,
            normalized_root,
            MigrationMode::ArchiveOverlayImport,
        )?;
        Ok(FullMigrationReport {
            core,
            userdata,
            world_info_digest,
            backup_dir: None,
        })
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
) -> Result<(UserdataMigrationCounts, String), DomainError> {
    let default_user = source_root.join("default-user");
    let private_root = source_root.join("_tauritavern");
    let mut counts = UserdataMigrationCounts::default();
    let mut expected_world_hashes = BTreeMap::<String, String>::new();

    // 1. World infos (`default-user/worlds/*.json`, strict lowercase `.json`, exact whitespace preserved)
    let worlds_dir = default_user.join("worlds");
    if worlds_dir.is_dir() {
        let mut world_files: Vec<PathBuf> = fs::read_dir(&worlds_dir)
            .map_err(|e| DomainError::InternalError(format!("Failed to read worlds dir: {e}")))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(".json"))
            })
            .collect();
        world_files.sort();

        for file_path in world_files {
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
            expected_world_hashes.insert(name.to_string(), sha256_hex(&bytes));
            counts.world_infos += 1;
            counts.world_info_entries += entry_count;
        }
    }

    // 2. Character PNG metadata index (physical PNG files stay on disk untouched)
    let characters_dir = default_user.join("characters");
    if characters_dir.is_dir() {
        let mut pngs: Vec<PathBuf> = fs::read_dir(&characters_dir)
            .map_err(|e| DomainError::InternalError(format!("Failed to read characters dir: {e}")))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
            })
            .collect();
        pngs.sort();

        for png_path in pngs {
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
            let meta = fs::metadata(&png_path).ok();
            let png_size = meta.as_ref().map(|m| m.len() as i64).unwrap_or(0);
            let png_mtime_ms = meta.as_ref().map(file_modified_millis).unwrap_or(0);
            let png_ctime_ms = meta
                .as_ref()
                .and_then(file_ctime_millis)
                .unwrap_or(png_mtime_ms);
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
    if profiles_dir.is_dir() {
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
            counts.agent_profiles += 1;
        }
    }

    // 4. Agent workspaces structured data (`_tauritavern/agent-workspaces/`)
    let ws_root = private_root.join("agent-workspaces");
    if ws_root.is_dir() {
        migrate_agent_workspaces_in_tx(tx, &ws_root, &mut counts)?;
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

    Ok((counts, world_info_digest))
}

fn migrate_agent_workspaces_in_tx(
    tx: &Transaction<'_>,
    ws_root: &Path,
    counts: &mut UserdataMigrationCounts,
) -> Result<(), DomainError> {
    let sessions_root = ws_root.join("sessions");
    if sessions_root.is_dir() {
        let profile_path = sessions_root.join("profile.json");
        if profile_path.is_file() {
            let raw = read_utf8_json_file(&profile_path)?;
            let mtime_ms = file_mtime_ms(&profile_path);
            tx.execute(
                "INSERT OR REPLACE INTO agent_session_meta (key, raw_json, updated_at_ms)
                 VALUES ('profile', ?1, ?2)",
                params![raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Insert agent_session_meta", e))?;
        }

        let mut session_dirs: Vec<PathBuf> = fs::read_dir(&sessions_root)
            .map_err(|e| {
                DomainError::InternalError(format!("Failed to read agent sessions dir: {e}"))
            })?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.is_dir())
            .collect();
        session_dirs.sort();

        for session_dir in session_dirs {
            let Some(session_id) = session_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let session_file = session_dir.join("session.json");
            if session_file.is_file() {
                let raw = read_utf8_json_file(&session_file)?;
                let mtime_ms = file_mtime_ms(&session_file);
                tx.execute(
                    "INSERT OR REPLACE INTO agent_sessions (session_id, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![session_id, raw, mtime_ms],
                )
                .map_err(|e| map_sqlite_error("Insert agent_session", e))?;
                counts.agent_sessions += 1;

                let history_file = session_dir.join("history.jsonl");
                if history_file.is_file() {
                    counts.agent_session_messages +=
                        import_agent_session_history_in_tx(tx, session_id, &history_file)?;
                }
            }

            let runs_dir = session_dir.join("runs");
            if runs_dir.is_dir() {
                import_agent_runs_dir_in_tx(
                    tx,
                    "session",
                    session_id,
                    Some(session_id),
                    &runs_dir,
                    ws_root,
                    counts,
                )?;
            }
        }
    }

    let chats_root = ws_root.join("chats");
    if chats_root.is_dir() {
        let mut chat_dirs: Vec<PathBuf> = fs::read_dir(&chats_root)
            .map_err(|e| {
                DomainError::InternalError(format!("Failed to read agent chats dir: {e}"))
            })?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.is_dir())
            .collect();
        chat_dirs.sort();

        for chat_dir in chat_dirs {
            let Some(workspace_key) = chat_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let runs_dir = chat_dir.join("runs");
            if runs_dir.is_dir() {
                import_agent_runs_dir_in_tx(
                    tx,
                    "chat",
                    workspace_key,
                    None,
                    &runs_dir,
                    ws_root,
                    counts,
                )?;
            }
            let persistent_dir = chat_dir.join("persistent-states");
            if persistent_dir.is_dir() {
                let mut state_dirs: Vec<PathBuf> = fs::read_dir(&persistent_dir)
                    .map_err(|e| {
                        DomainError::InternalError(format!(
                            "Failed to read persistent-states dir: {e}"
                        ))
                    })?
                    .filter_map(|entry| entry.ok().map(|e| e.path()))
                    .filter(|path| path.is_dir())
                    .collect();
                state_dirs.sort();
                for state_dir in state_dirs {
                    let Some(state_id) = state_dir.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let manifest_file = state_dir.join("manifest.json");
                    if manifest_file.is_file() {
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
) -> Result<usize, DomainError> {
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
    Ok(count)
}

fn import_agent_runs_dir_in_tx(
    tx: &Transaction<'_>,
    scope_kind: &str,
    scope_id: &str,
    session_id: Option<&str>,
    runs_dir: &Path,
    ws_root: &Path,
    counts: &mut UserdataMigrationCounts,
) -> Result<(), DomainError> {
    let mut run_dirs: Vec<PathBuf> = fs::read_dir(runs_dir)
        .map_err(|e| DomainError::InternalError(format!("Failed to read runs dir: {e}")))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_dir())
        .collect();
    run_dirs.sort();

    for run_dir in run_dirs {
        let Some(run_id) = run_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let run_file = run_dir.join("run.json");
        if !run_file.is_file() {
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
        let summary_json = optional_json_file(&summary_path)?;
        let checkpoint_json = optional_json_file(&run_dir.join("checkpoints/latest.json"))?;
        let manifest_json = optional_json_file(&run_dir.join("manifest.json"))?;
        let input_prompt_json = optional_json_file(&run_dir.join("input/prompt_snapshot.json"))?;
        let input_profile_json = optional_json_file(&run_dir.join("input/resolved_profile.json"))?;
        let input_persist_json = optional_json_file(&run_dir.join("input/persist_snapshot.json"))?;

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
        counts.agent_runs += 1;

        let events_file = run_dir.join("events.jsonl");
        if events_file.is_file() {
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
        }

        let inv_dir = run_dir.join("invocations");
        if inv_dir.is_dir() {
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
                counts.agent_run_invocations += 1;
            }
        }

        let tasks_dir = run_dir.join("tasks");
        if tasks_dir.is_dir() {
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
                counts.agent_run_tasks += 1;
            }
        }
    }

    Ok(())
}

fn optional_json_file(path: &Path) -> Result<Option<String>, DomainError> {
    if path.is_file() {
        Ok(Some(read_utf8_json_file(path)?))
    } else {
        Ok(None)
    }
}

fn verify_userdata_migration_in_tx(
    tx: &Transaction<'_>,
    expected: &UserdataMigrationCounts,
    expected_world_hashes: &BTreeMap<String, String>,
) -> Result<(), DomainError> {
    let actual_worlds: i64 = tx
        .query_row("SELECT COUNT(*) FROM world_infos", [], |r| r.get(0))
        .map_err(|e| map_sqlite_error("Verify world_infos count", e))?;
    let actual_entries: i64 = tx
        .query_row("SELECT COUNT(*) FROM world_info_entries", [], |r| r.get(0))
        .map_err(|e| map_sqlite_error("Verify world_info_entries count", e))?;
    let actual_chars: i64 = tx
        .query_row("SELECT COUNT(*) FROM characters", [], |r| r.get(0))
        .map_err(|e| map_sqlite_error("Verify characters count", e))?;
    let actual_runs: i64 = tx
        .query_row("SELECT COUNT(*) FROM agent_runs", [], |r| r.get(0))
        .map_err(|e| map_sqlite_error("Verify agent_runs count", e))?;
    let actual_events: i64 = tx
        .query_row("SELECT COUNT(*) FROM agent_run_events", [], |r| r.get(0))
        .map_err(|e| map_sqlite_error("Verify agent_run_events count", e))?;

    if actual_worlds as usize != expected.world_infos
        || actual_entries as usize != expected.world_info_entries
        || actual_chars as usize != expected.characters
        || actual_runs as usize != expected.agent_runs
        || actual_events as usize != expected.agent_run_events
    {
        return Err(DomainError::InternalError(format!(
            "SQLite userdata migration count verification mismatch: expected ({}, {}, {}, {}, {}), got ({}, {}, {}, {}, {})",
            expected.world_infos,
            expected.world_info_entries,
            expected.characters,
            expected.agent_runs,
            expected.agent_run_events,
            actual_worlds,
            actual_entries,
            actual_chars,
            actual_runs,
            actual_events,
        )));
    }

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
}
