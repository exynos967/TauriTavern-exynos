use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Transaction, params};
use tt_adapter_storage_core::sqlite::world_info_sql::{
    list_world_books_meta_conn, read_world_book_meta, read_world_entries_for_book,
};
use tt_adapter_storage_core::sqlite::{
    WORLD_BOOKS_REVISION_WATERMARK_KEY, exec, map_sqlite_error, query_optional,
    raise_revision_watermark_in_tx,
};
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::codec::serialize_world_book_json;
use tt_domain::models::world_info::distill::build_l1_card;
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use crate::sqlite_migration::upsert_world_info_in_tx;

use super::{non_negative_ms, validate_utf8_json};

const WORLD_INFO_SYNC_DIR: &str = "default-user/worlds";
const WORLD_INFO_L1_OVERLAY_DIR: &str = "default-user/worlds/.tauritavern";
const PENDING_WORLD_L1_KEY_PREFIX: &str = "sync_pending_world_l1:";

fn pending_world_l1_key(book_name: &str) -> String {
    format!("{PENDING_WORLD_L1_KEY_PREFIX}{book_name}")
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorldInfoL1OverlayDoc {
    #[serde(default)]
    entries: BTreeMap<String, WorldInfoL1OverlayEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorldInfoL1OverlayEntry {
    l1_card: String,
    l1_source: String,
    #[serde(default)]
    l1_content_sha256: String,
}

pub(super) fn project_world_books(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path(&format!("{WORLD_INFO_SYNC_DIR}/_probe.json")) {
        return Ok(());
    }
    let books = list_world_books_meta_conn(conn)?;
    for meta in books {
        let rel_path = format!("{WORLD_INFO_SYNC_DIR}/{}.json", meta.name);
        if !include_path(&rel_path) {
            continue;
        }
        let entries = read_world_entries_for_book(conn, &meta.name)?;
        let bytes = serialize_world_book_json(&meta, &entries)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: meta.updated_at_ms.max(0) as u64,
        });
    }
    Ok(())
}

pub(super) fn scan_world_books_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    if !include_path(&format!("{WORLD_INFO_SYNC_DIR}/_probe.json")) {
        return Ok(());
    }
    let books = list_world_books_meta_conn(conn)?;
    for meta in books {
        let rel_path = format!("{WORLD_INFO_SYNC_DIR}/{}.json", meta.name);
        if !include_path(&rel_path) {
            continue;
        }
        let entries = read_world_entries_for_book(conn, &meta.name)?;
        let bytes = serialize_world_book_json(&meta, &entries)?;
        entries_out.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes: bytes.len() as u64,
            modified_ms: meta.updated_at_ms.max(0) as u64,
        });
    }
    Ok(())
}

pub(super) fn read_world_book_file(
    conn: &Connection,
    name: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(meta) = read_world_book_meta(conn, name)? else {
        return Ok(None);
    };
    let entries = read_world_entries_for_book(conn, &meta.name)?;
    let bytes = serialize_world_book_json(&meta, &entries)?;
    Ok(Some(SyncProjectedFile {
        relative_path: format!("{WORLD_INFO_SYNC_DIR}/{}.json", meta.name),
        bytes,
        modified_ms: meta.updated_at_ms.max(0) as u64,
    }))
}

pub(super) fn project_world_info_l1_overlays(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path(&format!("{WORLD_INFO_L1_OVERLAY_DIR}/_probe.l1.json")) {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT book_name, entry_key, l1_card, l1_source, l1_content_sha256, updated_at_ms
             FROM world_entries
             WHERE l1_source IN ('manual', 'llm')
             ORDER BY book_name ASC, entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project world_entries L1 overlays", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project world_entries L1 overlays", e))?;

    let mut by_book = BTreeMap::<String, (WorldInfoL1OverlayDoc, i64)>::new();
    for row in rows {
        let (book_name, entry_key, l1_card, l1_source, l1_content_sha256, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project world_entries L1 overlay row", e))?;
        let entry = by_book.entry(book_name).or_insert_with(|| {
            (
                WorldInfoL1OverlayDoc {
                    entries: BTreeMap::new(),
                },
                0,
            )
        });
        entry.0.entries.insert(
            entry_key,
            WorldInfoL1OverlayEntry {
                l1_card,
                l1_source,
                l1_content_sha256,
            },
        );
        entry.1 = entry.1.max(updated_at_ms);
    }

    for (book_name, (doc, modified_ms)) in by_book {
        let rel_path = format!("{WORLD_INFO_L1_OVERLAY_DIR}/{book_name}.l1.json");
        if !include_path(&rel_path) {
            continue;
        }
        let bytes = serde_json::to_vec(&doc).map_err(|e| {
            DomainError::InternalError(format!("Serialize world info L1 overlay {book_name}: {e}"))
        })?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(modified_ms),
        });
    }
    Ok(())
}

pub(super) fn scan_world_info_l1_overlays_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut files = Vec::new();
    project_world_info_l1_overlays(conn, include_path, &mut files)?;
    entries_out.extend(files.into_iter().map(|file| SyncProjectedEntry {
        relative_path: file.relative_path,
        size_bytes: file.bytes.len() as u64,
        modified_ms: file.modified_ms,
    }));
    Ok(())
}

pub(super) fn read_world_info_l1_overlay_file(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT entry_key, l1_card, l1_source, l1_content_sha256, updated_at_ms
             FROM world_entries
             WHERE book_name = ?1 AND l1_source IN ('manual', 'llm')
             ORDER BY entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare read world_entries L1 overlay", e))?;
    let rows = stmt
        .query_map([book_name], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query read world_entries L1 overlay", e))?;

    let mut doc = WorldInfoL1OverlayDoc {
        entries: BTreeMap::new(),
    };
    let mut modified_ms = 0i64;
    for row in rows {
        let (entry_key, l1_card, l1_source, l1_content_sha256, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read world_entries L1 overlay row", e))?;
        doc.entries.insert(
            entry_key,
            WorldInfoL1OverlayEntry {
                l1_card,
                l1_source,
                l1_content_sha256,
            },
        );
        modified_ms = modified_ms.max(updated_at_ms);
    }
    if doc.entries.is_empty() {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(&doc).map_err(|e| {
        DomainError::InternalError(format!("Serialize world info L1 overlay {book_name}: {e}"))
    })?;
    Ok(Some(SyncProjectedFile {
        relative_path: format!("{WORLD_INFO_L1_OVERLAY_DIR}/{book_name}.l1.json"),
        bytes,
        modified_ms: non_negative_ms(modified_ms),
    }))
}

pub(super) fn apply_world_info_upsert_in_tx(
    tx: &Transaction<'_>,
    name: &str,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    let _ = upsert_world_info_in_tx(tx, name, bytes, mtime_ms)?;
    let pending_key = pending_world_l1_key(name);
    if let Some((pending_raw, pending_mtime)) = query_optional(
        tx,
        "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
        [&pending_key],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        "Read pending world L1 overlay during world book sync",
    )? {
        let overlay_path = format!("{WORLD_INFO_L1_OVERLAY_DIR}/{name}.l1.json");
        apply_world_info_l1_overlay_upsert_in_tx(
            tx,
            &overlay_path,
            name,
            pending_raw.as_bytes(),
            pending_mtime,
            false,
        )?;
    }
    Ok(())
}

pub(super) fn apply_world_info_l1_overlay_upsert_in_tx(
    tx: &Transaction<'_>,
    relative_path: &str,
    book_name: &str,
    bytes: &[u8],
    mtime_ms: i64,
    stage_unmatched: bool,
) -> Result<(), DomainError> {
    let raw = validate_utf8_json(relative_path, bytes)?;
    let doc: WorldInfoL1OverlayDoc = serde_json::from_str(&raw).map_err(|e| {
        DomainError::InvalidData(format!("Invalid sync world info L1 overlay: {e}"))
    })?;
    for (entry_key, entry) in &doc.entries {
        if !matches!(entry.l1_source.as_str(), "manual" | "llm") {
            return Err(DomainError::InvalidData(format!(
                "Unsupported sync L1 source '{}' for {book_name}/{entry_key}",
                entry.l1_source
            )));
        }
        if entry.l1_card.trim().is_empty() {
            return Err(DomainError::InvalidData(format!(
                "Empty sync L1 card for {book_name}/{entry_key}"
            )));
        }
    }

    let book_exists: Option<i64> = query_optional(
        tx,
        "SELECT 1 FROM world_books WHERE name = ?1",
        [book_name],
        |r| r.get(0),
        "Check world_book existence for L1 overlay",
    )?;
    let pending_key = pending_world_l1_key(book_name);
    if book_exists.is_none() {
        if stage_unmatched {
            // Sidecar arrived in an earlier sync batch before `<book>.json`; stage it until the book lands.
            exec(
                tx,
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![pending_key, raw, mtime_ms],
                "Stage pending world L1 overlay",
            )?;
        }
        return Ok(());
    }
    exec(
        tx,
        "DELETE FROM native_settings WHERE key = ?1",
        [&pending_key],
        "Clear applied pending world L1 overlay",
    )?;

    let rows: Vec<(String, String, String, String, i64, String, String)> = {
        let mut stmt = tx
            .prepare(
                "SELECT entry_key, comment, keys_json, content, token_count, content_sha256, l1_source
                 FROM world_entries
                 WHERE book_name = ?1",
            )
            .map_err(|e| map_sqlite_error("Prepare read world_entries for L1 overlay", e))?;
        let mapped = stmt
            .query_map([book_name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })
            .map_err(|e| map_sqlite_error("Query world_entries for L1 overlay", e))?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Read world_entry row for L1 overlay", e))?
    };

    let mut matched_keys = HashSet::<String>::with_capacity(rows.len());
    for (entry_key, comment, keys_json, content, token_count, content_sha256, current_source) in
        rows
    {
        if let Some(overlay) = doc.entries.get(&entry_key)
            && (overlay.l1_content_sha256.is_empty() || overlay.l1_content_sha256 == content_sha256)
        {
            matched_keys.insert(entry_key.clone());
            exec(
                tx,
                "UPDATE world_entries
                 SET l1_card = ?1, l1_source = ?2, l1_content_sha256 = ?3, updated_at_ms = ?4
                 WHERE book_name = ?5 AND entry_key = ?6",
                params![
                    overlay.l1_card,
                    overlay.l1_source,
                    content_sha256,
                    mtime_ms,
                    book_name,
                    entry_key
                ],
                "Apply sync world_entry L1 overlay",
            )?;
        } else if current_source != "auto" {
            let keys: Vec<String> = serde_json::from_str(&keys_json).unwrap_or_default();
            let auto_l1 = build_l1_card(&comment, &keys, &content, token_count.max(0) as usize);
            exec(
                tx,
                "UPDATE world_entries
                 SET l1_card = ?1, l1_source = 'auto', l1_content_sha256 = ?2, updated_at_ms = ?3
                 WHERE book_name = ?4 AND entry_key = ?5",
                params![auto_l1, content_sha256, mtime_ms, book_name, entry_key],
                "Revert removed sync world_entry L1 overlay to auto",
            )?;
        }
    }
    if stage_unmatched {
        let unmatched: BTreeMap<String, WorldInfoL1OverlayEntry> = doc
            .entries
            .into_iter()
            .filter(|(k, _)| !matched_keys.contains(k))
            .collect();
        if !unmatched.is_empty() {
            let pending_doc = WorldInfoL1OverlayDoc { entries: unmatched };
            let pending_raw = serde_json::to_string(&pending_doc).map_err(|e| {
                DomainError::InternalError(format!("Serialize pending world L1 overlay: {e}"))
            })?;
            exec(
                tx,
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![pending_key, pending_raw, mtime_ms],
                "Stage unmatched world L1 overlay entries",
            )?;
        }
    }
    Ok(())
}

pub(super) fn apply_world_info_delete_in_tx(
    tx: &Transaction<'_>,
    name: &str,
) -> Result<(), DomainError> {
    if let Some(existing_revision) = query_optional(
        tx,
        "SELECT revision FROM world_books WHERE name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
        "Read sync world_book revision before delete",
    )? {
        raise_revision_watermark_in_tx(tx, WORLD_BOOKS_REVISION_WATERMARK_KEY, existing_revision)?;
    }
    exec(
        tx,
        "DELETE FROM world_books WHERE name = ?1",
        [name],
        "Delete sync world_book",
    )?;
    exec(
        tx,
        "DELETE FROM native_settings WHERE key = ?1",
        [pending_world_l1_key(name)],
        "Delete pending world L1 overlay for deleted book",
    )?;
    Ok(())
}

pub(super) fn apply_world_info_l1_overlay_delete_in_tx(
    tx: &Transaction<'_>,
    name: &str,
) -> Result<(), DomainError> {
    exec(
        tx,
        "DELETE FROM native_settings WHERE key = ?1",
        [pending_world_l1_key(name)],
        "Delete pending world L1 overlay",
    )?;
    revert_world_info_l1_to_auto_in_tx(tx, name, None)
}

fn revert_world_info_l1_to_auto_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    mtime_ms: Option<i64>,
) -> Result<(), DomainError> {
    let rows: Vec<(String, String, String, String, i64, String, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT entry_key, comment, keys_json, content, token_count, content_sha256, updated_at_ms
                 FROM world_entries
                 WHERE book_name = ?1 AND l1_source != 'auto'",
            )
            .map_err(|e| map_sqlite_error("Prepare read manual world_entries for L1 delete", e))?;
        let mapped = stmt
            .query_map([book_name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(|e| map_sqlite_error("Query manual world_entries for L1 delete", e))?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Read manual world_entry row for L1 delete", e))?
    };

    for (entry_key, comment, keys_json, content, token_count, content_sha256, existing_mtime) in
        rows
    {
        let keys: Vec<String> = serde_json::from_str(&keys_json).unwrap_or_default();
        let auto_l1 = build_l1_card(&comment, &keys, &content, token_count.max(0) as usize);
        exec(
            tx,
            "UPDATE world_entries
             SET l1_card = ?1, l1_source = 'auto', l1_content_sha256 = ?2, updated_at_ms = ?3
             WHERE book_name = ?4 AND entry_key = ?5",
            params![
                auto_l1,
                content_sha256,
                mtime_ms.unwrap_or(existing_mtime),
                book_name,
                entry_key
            ],
            "Revert deleted sync world_entry L1 overlay to auto",
        )?;
    }
    Ok(())
}
