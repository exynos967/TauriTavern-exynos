use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Transaction, params};
use tt_adapter_storage_core::sqlite::{exec, map_sqlite_error, now_epoch_ms, query_optional};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_domain::errors::DomainError;
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use crate::repositories::character_avatar_outbox::{
    enqueue_pending_avatar_delete_in_tx, enqueue_pending_avatar_write_in_tx,
    next_character_revision_in_tx, raise_character_revision_watermark_in_tx,
    strip_png_extension_ci,
};

use super::envelope::{
    LumenRecordPayload, MAX_RECORD_COMPRESSED_BYTES, RECORD_SCHEMA_VERSION, encode_record,
    validate_json_str,
};
use super::key_codec::encode_record_path;
use super::meta_cache::{DOMAIN_CHARACTER, ProjectionScanCache};
use super::non_negative_ms;
use super::targets::{PREFIX_CHARACTER_AVATAR_PNG, PREFIX_CHARACTERS};

struct CharacterRow {
    avatar: String,
    name: String,
    chat_stem: Option<String>,
    shallow_json: String,
    full_card_json: String,
    png_ctime_ms: i64,
    updated_at_ms: i64,
}

fn build_character_bytes(row: CharacterRow) -> Result<(Vec<u8>, u64), DomainError> {
    let modified_ms = non_negative_ms(row.updated_at_ms);
    let payload = LumenRecordPayload::Character {
        schema_version: RECORD_SCHEMA_VERSION,
        avatar: row.avatar,
        name: row.name,
        chat_stem: row.chat_stem,
        shallow_json: row.shallow_json,
        full_card_json: row.full_card_json,
        png_ctime_ms: row.png_ctime_ms,
        updated_at_ms: row.updated_at_ms,
    };
    let bytes = encode_record(&payload)?;
    Ok((bytes, modified_ms))
}

fn load_character_row(
    conn: &Connection,
    avatar: &str,
) -> Result<Option<CharacterRow>, DomainError> {
    query_optional(
        conn,
        "SELECT avatar, name, chat_stem, shallow_json, full_card_json, png_ctime_ms, updated_at_ms
         FROM characters
         WHERE avatar = ?1",
        [avatar],
        |r| {
            Ok(CharacterRow {
                avatar: r.get(0)?,
                name: r.get(1)?,
                chat_stem: r.get(2)?,
                shallow_json: r.get(3)?,
                full_card_json: r.get(4)?,
                png_ctime_ms: r.get(5)?,
                updated_at_ms: r.get(6)?,
            })
        },
        "Read character row for LREC projection",
    )
}

pub(super) fn project_characters(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare("SELECT avatar FROM characters ORDER BY avatar ASC")
        .map_err(|e| map_sqlite_error("Prepare project characters keys", e))?;
    let avatars: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|e| map_sqlite_error("Query project characters keys", e))?
        .collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read project character key", e))?;

    for avatar in avatars {
        if avatar.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_CHARACTERS, &[&avatar]);
        if !include_path(&rel_path) {
            continue;
        }
        let Some(row) = load_character_row(conn, &avatar)? else {
            continue;
        };
        let (bytes, modified_ms) = build_character_bytes(row)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms,
        });
    }
    Ok(())
}

pub(super) fn scan_characters_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    // Uses covering index `idx_characters_sync_meta` so warm cache hits never touch table
    // leaf pages or `full_card_json` overflow chains. SQLite triggers on `characters`
    // auto-invalidate `sync_projection_meta_cache` on any row mutation.
    let mut stmt = conn
        .prepare(
            "SELECT avatar, revision, updated_at_ms
             FROM characters
             ORDER BY avatar ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan characters metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan characters metadata", e))?;

    for row in rows {
        let (avatar, revision, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan character metadata row", e))?;
        if avatar.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_CHARACTERS, &[&avatar]);
        if !include_path(&rel_path) {
            continue;
        }
        let fingerprint = format!("lrec:v1:char:{avatar}:{revision}:{updated_at_ms}");
        let modified_ms = non_negative_ms(updated_at_ms);
        let size_bytes = if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
            hit.projected_size
        } else {
            let Some(full_row) = load_character_row(conn, &avatar)? else {
                continue;
            };
            let (bytes, computed_ms) = build_character_bytes(full_row)?;
            let len = bytes.len() as u64;
            cache.record_computed_with_handoff(
                rel_path.clone(),
                DOMAIN_CHARACTER,
                avatar,
                fingerprint,
                bytes,
                computed_ms,
            );
            len
        };
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

pub(super) fn read_character_file(
    conn: &Connection,
    avatar: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    if avatar.is_empty() {
        return Ok(None);
    }
    let Some(row) = load_character_row(conn, avatar)? else {
        return Ok(None);
    };
    let (bytes, modified_ms) = build_character_bytes(row)?;
    Ok(Some(SyncProjectedFile {
        relative_path: encode_record_path(PREFIX_CHARACTERS, &[avatar]),
        bytes,
        modified_ms,
    }))
}

fn inspect_disk_avatar_stats(characters_dir: Option<&Path>, avatar: &str) -> Option<(i64, i64)> {
    let dir = characters_dir?;
    if avatar.contains('/') || avatar.contains('\\') || avatar == "." || avatar == ".." {
        return None;
    }
    let path = dir.join(avatar);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let size = meta.len() as i64;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some((size, mtime_ms))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_character_upsert_in_tx(
    tx: &Transaction<'_>,
    characters_dir: Option<&Path>,
    target_avatar: &str,
    avatar: String,
    name: String,
    chat_stem: Option<String>,
    shallow_json: String,
    full_card_json: String,
    payload_png_ctime_ms: i64,
    payload_updated_at_ms: i64,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if avatar != target_avatar {
        return Err(DomainError::InvalidData(format!(
            "Character sync payload key mismatch: path expects '{target_avatar}', payload has '{avatar}'"
        )));
    }
    if avatar.is_empty() {
        return Err(DomainError::InvalidData(
            "Character sync payload has empty avatar key".to_owned(),
        ));
    }
    validate_json_str("character.shallow_json", &shallow_json)?;
    validate_json_str("character.full_card_json", &full_card_json)?;

    let existing: Option<(i64, i64, i64, i64)> = query_optional(
        tx,
        "SELECT png_size, png_mtime_ms, png_ctime_ms, revision FROM characters WHERE avatar = ?1",
        [&avatar],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        "Load existing character metadata for LREC sync upsert",
    )?;
    let (existing_png_size, existing_png_mtime, existing_ctime, existing_revision) =
        existing.unwrap_or((0, 0, 0, 1));

    let (png_size, png_mtime_ms) = inspect_disk_avatar_stats(characters_dir, &avatar)
        .unwrap_or((existing_png_size, existing_png_mtime));

    let effective_updated_at_ms = if payload_updated_at_ms > 0 {
        payload_updated_at_ms
    } else {
        mtime_ms
    };
    let png_ctime_ms = if payload_png_ctime_ms > 0 {
        payload_png_ctime_ms
    } else if existing_ctime > 0 {
        existing_ctime
    } else {
        effective_updated_at_ms
    };
    let next_revision = next_character_revision_in_tx(tx, existing_revision)?;

    exec(
        tx,
        "INSERT OR REPLACE INTO characters (
            avatar, name, chat_stem, shallow_json, full_card_json,
            png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            avatar,
            name,
            chat_stem,
            shallow_json,
            full_card_json,
            png_size,
            png_mtime_ms,
            png_ctime_ms,
            effective_updated_at_ms,
            next_revision,
        ],
        "Apply LREC sync character row",
    )?;
    Ok(())
}

pub(super) fn apply_character_delete_in_tx(
    tx: &Transaction<'_>,
    target_avatar: &str,
) -> Result<(), DomainError> {
    if target_avatar.is_empty() {
        return Err(DomainError::InvalidData(
            "Character sync delete has empty avatar key".to_owned(),
        ));
    }
    let existing_revision: Option<i64> = query_optional(
        tx,
        "SELECT revision FROM characters WHERE avatar = ?1",
        [target_avatar],
        |r| r.get(0),
        "Read character revision before LREC sync delete",
    )?;
    if let Some(rev) = existing_revision {
        let _ = raise_character_revision_watermark_in_tx(tx, rev)?;
    }
    tx.execute("DELETE FROM characters WHERE avatar = ?1", [target_avatar])
        .map_err(|e| map_sqlite_error("Delete LREC sync character row", e))?;
    Ok(())
}

// =========================================================================
// Character Avatar Pure PNGs (`default-user/characters/<file>.png`)
// =========================================================================

fn metadata_modified_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn list_regular_character_avatar_pngs(
    characters_dir: &Path,
) -> Result<Vec<(String, PathBuf, u64, u64)>, DomainError> {
    let entries = match std::fs::read_dir(characters_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read characters directory {}: {error}",
                characters_dir.display()
            )));
        }
    };

    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to iterate characters directory {}: {error}",
                characters_dir.display()
            ))
        })?;
        let file_type = entry.file_type().map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to inspect character directory entry {}: {error}",
                entry.path().display()
            ))
        })?;
        // Strictly regular files only: skip symlinks, sprite subdirectories, and special files.
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = strip_png_extension_ci(file_name) else {
            continue;
        };
        if stem.is_empty() || !validate_path_segment(stem) || !validate_path_segment(file_name) {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => meta,
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to stat character avatar PNG {}: {error}",
                    path.display()
                )));
            }
        };
        out.push((
            file_name.to_owned(),
            path,
            meta.len(),
            metadata_modified_ms(&meta),
        ));
    }

    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn read_regular_avatar_png_bytes(
    path: &Path,
    relative_path: &str,
) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to stat character avatar PNG {} for {relative_path}: {error}",
                path.display()
            )));
        }
    };
    if !meta.file_type().is_file() {
        return Ok(None);
    }

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match open_opts.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP) | Some(libc::EMLINK)) => {
            return Ok(None);
        }
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to open character avatar PNG {} for {relative_path}: {error}",
                path.display()
            )));
        }
    };

    let opened_meta = file.metadata().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to inspect opened character avatar PNG {} for {relative_path}: {error}",
            path.display()
        ))
    })?;
    if !opened_meta.file_type().is_file() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if opened_meta.dev() != meta.dev() || opened_meta.ino() != meta.ino() {
            return Err(DomainError::InvalidData(format!(
                "Character avatar PNG {} for {relative_path} changed identity during open",
                path.display()
            )));
        }
    }

    let max_bytes = MAX_RECORD_COMPRESSED_BYTES as u64;
    if opened_meta.len() > max_bytes {
        return Err(DomainError::InvalidData(format!(
            "Character avatar PNG {} for {relative_path} exceeds maximum allowed size of {max_bytes} bytes",
            path.display()
        )));
    }

    let mut bytes = Vec::with_capacity(opened_meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read character avatar PNG {} for {relative_path}: {error}",
                path.display()
            ))
        })?;
    if (bytes.len() as u64) > max_bytes {
        return Err(DomainError::InvalidData(format!(
            "Character avatar PNG {} for {relative_path} exceeds maximum allowed size of {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(Some((bytes, metadata_modified_ms(&opened_meta))))
}

pub(super) fn project_character_avatar_pngs(
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let Some(dir) = characters_dir else {
        return Ok(());
    };
    for (file_name, path, _, _) in list_regular_character_avatar_pngs(dir)? {
        let rel_path = format!("{PREFIX_CHARACTER_AVATAR_PNG}/{file_name}");
        if !include_path(&rel_path) {
            continue;
        }
        let Some((bytes, modified_ms)) = read_regular_avatar_png_bytes(&path, &rel_path)? else {
            continue;
        };
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms,
        });
    }
    Ok(())
}

pub(super) fn scan_character_avatar_pngs_metadata(
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let Some(dir) = characters_dir else {
        return Ok(());
    };
    for (file_name, _, size_bytes, modified_ms) in list_regular_character_avatar_pngs(dir)? {
        let rel_path = format!("{PREFIX_CHARACTER_AVATAR_PNG}/{file_name}");
        if !include_path(&rel_path) {
            continue;
        }
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

pub(super) fn read_character_avatar_png_file(
    characters_dir: Option<&Path>,
    file_name: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(dir) = characters_dir else {
        return Ok(None);
    };
    let rel_path = format!("{PREFIX_CHARACTER_AVATAR_PNG}/{file_name}");
    let path = dir.join(file_name);
    let Some((bytes, modified_ms)) = read_regular_avatar_png_bytes(&path, &rel_path)? else {
        return Ok(None);
    };
    Ok(Some(SyncProjectedFile {
        relative_path: rel_path,
        bytes,
        modified_ms,
    }))
}

pub(super) fn apply_character_avatar_png_upsert_in_tx(
    tx: &Transaction<'_>,
    target_avatar: &str,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if target_avatar.is_empty() {
        return Err(DomainError::InvalidData(
            "Character avatar PNG sync upsert has empty avatar key".to_owned(),
        ));
    }
    let effective_mtime = if mtime_ms > 0 {
        mtime_ms
    } else {
        now_epoch_ms()
    };
    // Queue raw pure PNG bytes directly into the SQLite outbox inside the same transaction —
    // ZERO PNG re-encoding or chunk stripping, and ZERO disk writes before commit!
    let _ = enqueue_pending_avatar_write_in_tx(tx, target_avatar, bytes, effective_mtime)?;

    if let Some(existing_revision) = query_optional(
        tx,
        "SELECT revision FROM characters WHERE avatar = ?1",
        [target_avatar],
        |r| r.get::<_, i64>(0),
        "Check character row for avatar PNG sync metadata refresh",
    )? {
        let next_revision = next_character_revision_in_tx(tx, existing_revision)?;
        exec(
            tx,
            "UPDATE characters
             SET png_size = ?1,
                 png_mtime_ms = ?2,
                 revision = ?3
             WHERE avatar = ?4",
            params![
                bytes.len() as i64,
                effective_mtime,
                next_revision,
                target_avatar,
            ],
            "Refresh character png_size/png_mtime_ms for synced avatar PNG",
        )?;
    }
    Ok(())
}

pub(super) fn apply_character_avatar_png_delete_in_tx(
    tx: &Transaction<'_>,
    target_avatar: &str,
) -> Result<(), DomainError> {
    if target_avatar.is_empty() {
        return Err(DomainError::InvalidData(
            "Character avatar PNG sync delete has empty avatar key".to_owned(),
        ));
    }
    let _ = enqueue_pending_avatar_delete_in_tx(tx, target_avatar, now_epoch_ms())?;

    if let Some(existing_revision) = query_optional(
        tx,
        "SELECT revision FROM characters WHERE avatar = ?1",
        [target_avatar],
        |r| r.get::<_, i64>(0),
        "Check character row for avatar PNG sync delete refresh",
    )? {
        let next_revision = next_character_revision_in_tx(tx, existing_revision)?;
        exec(
            tx,
            "UPDATE characters
             SET png_size = 0,
                 png_mtime_ms = 0,
                 revision = ?1
             WHERE avatar = ?2",
            params![next_revision, target_avatar],
            "Clear character png_size/png_mtime_ms after synced avatar PNG delete",
        )?;
    }
    Ok(())
}
