use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;
use std::time::UNIX_EPOCH;

use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Transaction, params};
use tt_adapter_storage_core::sqlite::{exec, map_sqlite_error, now_epoch_ms, query_optional};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_domain::errors::DomainError;
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use crate::png_card_metadata::{read_character_data_from_png, strip_character_data_from_png};
use crate::repositories::character_avatar_outbox::{
    avatar_stem, canonical_character_avatar, enqueue_pending_avatar_delete_in_tx,
    enqueue_pending_avatar_write_in_tx, ensure_no_pending_character_avatars_in_conn,
    next_character_revision_in_tx, raise_character_revision_watermark_in_tx,
    wipe_character_ownership_in_tx,
};
use crate::repositories::character_card_codec::decode_character;
use crate::repositories::{SqliteCharacterRepository, project_character_png_bytes_blocking};

use super::meta_cache::{DOMAIN_CHARACTER, ProjectionScanCache};
use super::non_negative_ms;

const CHARACTERS_SYNC_DIR: &str = "default-user/characters";

/// Streams authoritative character rows from SQLite in a SINGLE query (no N+1) and
/// invokes `on_file` one encoded PNG at a time so metadata scans drop each PNG buffer
/// immediately rather than retaining all encoded character PNGs in memory simultaneously
/// (P2-03). Also enforces the fail-closed pending-avatar gate (P1-02/P1-03) and rejects
/// case-variant duplicate avatar keys (P2-02).
fn for_each_projected_character(
    conn: &Connection,
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    mut on_file: impl FnMut(SyncProjectedFile),
) -> Result<(), DomainError> {
    let Some(characters_dir) = characters_dir else {
        return Ok(());
    };
    ensure_no_pending_character_avatars_in_conn(conn, None)?;

    let mut stmt = conn
        .prepare(
            "SELECT avatar, full_card_json, png_mtime_ms, updated_at_ms
             FROM characters
             ORDER BY avatar ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare stream projected characters", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query stream projected characters", e))?;

    let mut seen_rel_paths = BTreeSet::<String>::new();
    for row in rows {
        let (avatar, full_card_json, png_mtime_ms, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read projected character row", e))?;
        let stem = avatar_stem(&avatar);
        if stem.is_empty() || !validate_path_segment(stem) {
            continue;
        }
        let rel_path = format!("{CHARACTERS_SYNC_DIR}/{stem}.png");
        if !seen_rel_paths.insert(rel_path.clone()) {
            return Err(DomainError::Conflict(format!(
                "Duplicate case-variant character rows map to `{rel_path}` in SQLite"
            )));
        }
        if !include_path(&rel_path) {
            continue;
        }
        let bytes = project_character_png_bytes_blocking(characters_dir, stem, &full_card_json)?;
        on_file(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(updated_at_ms.max(png_mtime_ms)),
        });
    }
    Ok(())
}

pub(super) fn project_characters(
    conn: &Connection,
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    for_each_projected_character(conn, characters_dir, include_path, |file| {
        files.push(file);
    })
}

fn disk_avatar_stat_fingerprint(characters_dir: &Path, stem: &str) -> Result<String, DomainError> {
    let avatar_path = characters_dir.join(format!("{stem}.png"));
    match std::fs::symlink_metadata(&avatar_path) {
        Ok(meta) if meta.file_type().is_file() => {
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                Ok(format!(
                    "file:{}:{}:{}:{}:{}",
                    meta.len(),
                    mtime_nanos,
                    meta.ino(),
                    meta.ctime(),
                    meta.ctime_nsec()
                ))
            }
            #[cfg(not(unix))]
            {
                Ok(format!("file:{}:{}", meta.len(), mtime_nanos))
            }
        }
        Ok(_) => Err(DomainError::InvalidData(format!(
            "Refusing to project non-regular character avatar path (symlink or directory): {}",
            avatar_path.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok("placeholder".to_owned()),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to inspect character avatar {} during sync metadata scan: {error}",
            avatar_path.display()
        ))),
    }
}

pub(super) fn scan_characters_metadata(
    conn: &Connection,
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let Some(characters_dir) = characters_dir else {
        return Ok(());
    };
    ensure_no_pending_character_avatars_in_conn(conn, None)?;

    let mut stmt = conn
        .prepare(
            "SELECT avatar, revision, png_size, png_mtime_ms, updated_at_ms,
                    LENGTH(CAST(full_card_json AS BLOB))
             FROM characters
             ORDER BY avatar ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan projected characters metadata", e))?;
    let mut card_stmt = conn
        .prepare("SELECT full_card_json FROM characters WHERE avatar = ?1")
        .map_err(|e| map_sqlite_error("Prepare scan character card fallback", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan projected characters metadata", e))?;

    let mut seen_rel_paths = BTreeSet::<String>::new();
    for row in rows {
        let (avatar, revision, png_size, png_mtime_ms, updated_at_ms, card_len) =
            row.map_err(|e| map_sqlite_error("Read scan projected character row", e))?;
        let stem = avatar_stem(&avatar);
        if stem.is_empty() || !validate_path_segment(stem) {
            continue;
        }
        let rel_path = format!("{CHARACTERS_SYNC_DIR}/{stem}.png");
        if !seen_rel_paths.insert(rel_path.clone()) {
            return Err(DomainError::Conflict(format!(
                "Duplicate case-variant character rows map to `{rel_path}` in SQLite"
            )));
        }
        if !include_path(&rel_path) {
            continue;
        }
        let disk_sig = disk_avatar_stat_fingerprint(characters_dir, stem)?;
        let fingerprint = format!(
            "char:v1:{avatar}:{revision}:{png_size}:{png_mtime_ms}:{updated_at_ms}:{card_len}:{disk_sig}"
        );
        let size_bytes = if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
            hit.projected_size
        } else {
            let full_card_json: String = card_stmt
                .query_row([&avatar], |r| r.get(0))
                .map_err(|e| map_sqlite_error("Read character full_card_json on cache miss", e))?;
            let bytes =
                project_character_png_bytes_blocking(characters_dir, stem, &full_card_json)?;
            let len = bytes.len() as u64;
            cache.record_computed(
                rel_path.clone(),
                DOMAIN_CHARACTER,
                avatar,
                fingerprint,
                &bytes,
            );
            // `bytes` drops here immediately, keeping peak RAM O(1 avatar).
            len
        };
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms: non_negative_ms(updated_at_ms.max(png_mtime_ms)),
        });
    }
    Ok(())
}

pub(super) fn read_character_file(
    conn: &Connection,
    characters_dir: Option<&Path>,
    stem: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(characters_dir) = characters_dir else {
        return Ok(None);
    };
    if stem.is_empty() || !validate_path_segment(stem) {
        return Ok(None);
    }
    let avatar = canonical_character_avatar(stem);
    ensure_no_pending_character_avatars_in_conn(conn, Some(&avatar))?;

    let Some((full_card_json, png_mtime_ms, updated_at_ms)) = query_optional(
        conn,
        "SELECT full_card_json, png_mtime_ms, updated_at_ms FROM characters WHERE avatar = ?1",
        [&avatar],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
        "Read projected character row",
    )?
    else {
        return Ok(None);
    };
    let bytes = project_character_png_bytes_blocking(characters_dir, stem, &full_card_json)?;
    Ok(Some(SyncProjectedFile {
        relative_path: format!("{CHARACTERS_SYNC_DIR}/{stem}.png"),
        bytes,
        modified_ms: non_negative_ms(updated_at_ms.max(png_mtime_ms)),
    }))
}

/// Removes any non-canonical extension-case sibling rows (e.g. `Alice.PNG` when canonical is
/// `Alice.png`) inside the active sync transaction so lookup keys stay strictly canonical.
fn delete_non_canonical_case_variant_rows_in_tx(
    tx: &Transaction<'_>,
    stem: &str,
    canonical_avatar: &str,
) -> Result<(), DomainError> {
    let mut stmt = tx
        .prepare("SELECT avatar FROM characters WHERE avatar != ?1")
        .map_err(|e| map_sqlite_error("Prepare check case-variant character rows", e))?;
    let variants: Vec<String> = stmt
        .query_map([canonical_avatar], |r| r.get::<_, String>(0))
        .map_err(|e| map_sqlite_error("Query case-variant character rows", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| map_sqlite_error("Read case-variant character row", e))?
        .into_iter()
        .filter(|existing| avatar_stem(existing) == stem)
        .collect();
    drop(stmt);

    for variant in variants {
        tx.execute("DELETE FROM characters WHERE avatar = ?1", [&variant])
            .map_err(|e| map_sqlite_error("Delete non-canonical case-variant character row", e))?;
    }
    Ok(())
}

pub(super) fn apply_character_upsert_in_tx(
    tx: &Transaction<'_>,
    characters_dir: Option<&Path>,
    stem: &str,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if characters_dir.is_none() {
        return Err(DomainError::InvalidData(format!(
            "Character sync upsert for `{stem}` requires configured characters_dir"
        )));
    }
    if stem.is_empty() || !validate_path_segment(stem) {
        return Err(DomainError::InvalidData(format!(
            "Invalid character stem in sync upsert: `{stem}`"
        )));
    }

    let card_json = read_character_data_from_png(bytes)?;
    let mut decoded = decode_character(card_json.clone())?;
    let pure_avatar = strip_character_data_from_png(bytes)?;

    let avatar = canonical_character_avatar(stem);
    delete_non_canonical_case_variant_rows_in_tx(tx, stem, &avatar)?;

    let existing_meta: Option<(i64, i64)> = query_optional(
        tx,
        "SELECT png_ctime_ms, revision FROM characters WHERE avatar = ?1",
        [&avatar],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Load existing character ctime and revision for sync upsert",
    )?;
    let (existing_ctime, existing_revision) = existing_meta.unwrap_or((0, 1));
    let png_ctime_ms = if existing_ctime > 0 {
        existing_ctime
    } else {
        mtime_ms
    };
    if png_ctime_ms > 0 {
        decoded.date_added = png_ctime_ms;
    }
    decoded.avatar = avatar.clone();
    decoded.file_name = Some(stem.to_owned());

    let db_row = SqliteCharacterRepository::build_db_row(
        &decoded,
        &card_json,
        &avatar,
        pure_avatar.len() as i64,
        mtime_ms,
        png_ctime_ms,
    )?;
    let next_revision = next_character_revision_in_tx(tx, existing_revision)?;

    exec(
        tx,
        "INSERT OR REPLACE INTO characters (
            avatar, name, chat_stem, shallow_json, full_card_json,
            png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            db_row.avatar,
            db_row.name,
            db_row.chat_stem,
            db_row.shallow_json,
            db_row.full_card_json,
            db_row.png_size,
            db_row.png_mtime_ms,
            db_row.png_ctime_ms,
            mtime_ms,
            next_revision,
        ],
        "Apply sync character row",
    )?;

    // P1-01: Atomically wipe prior character script ownership, device-local approvals,
    // seed state, and any legacy replace quarantine marker. Because `coalesce_sync_mutations`
    // executes Character Upserts (priority 0) BEFORE ScriptScope Upserts (priority 1), any
    // same-batch remote scripts are imported freshly right afterward without inheriting old
    // device-local approvals.
    wipe_character_ownership_in_tx(tx, stem)?;

    // P1-03: Durably queue pure avatar publication inside the SAME SQLite transaction so
    // any partial disk failure or crash after commit is recoverable on retry/restart and
    // blocks inconsistent projections until published.
    let _ = enqueue_pending_avatar_write_in_tx(tx, &avatar, &pure_avatar, now_epoch_ms())?;
    Ok(())
}

pub(super) fn apply_character_delete_in_tx(
    tx: &Transaction<'_>,
    characters_dir: Option<&Path>,
    stem: &str,
) -> Result<(), DomainError> {
    if characters_dir.is_none() {
        return Err(DomainError::InvalidData(format!(
            "Character sync delete for `{stem}` requires configured characters_dir"
        )));
    }
    if stem.is_empty() || !validate_path_segment(stem) {
        return Err(DomainError::InvalidData(format!(
            "Invalid character stem in sync delete: `{stem}`"
        )));
    }
    let avatar = canonical_character_avatar(stem);
    let existing_revision: i64 = query_optional(
        tx,
        "SELECT revision FROM characters WHERE avatar = ?1",
        [&avatar],
        |r| r.get(0),
        "Read character revision before sync delete",
    )?
    .unwrap_or(1);
    delete_non_canonical_case_variant_rows_in_tx(tx, stem, &avatar)?;
    tx.execute("DELETE FROM characters WHERE avatar = ?1", [&avatar])
        .map_err(|e| map_sqlite_error("Delete sync character row", e))?;
    let _ = raise_character_revision_watermark_in_tx(tx, existing_revision)?;

    // P1-01: Wipe character scripts, approvals, seed state, and quarantine markers so a
    // subsequent same-name character creation cannot inherit orphaned scripts or approvals.
    wipe_character_ownership_in_tx(tx, stem)?;

    // P1-03: Durably queue disk avatar removal inside the SAME SQLite transaction.
    let _ = enqueue_pending_avatar_delete_in_tx(tx, &avatar, now_epoch_ms())?;
    Ok(())
}
