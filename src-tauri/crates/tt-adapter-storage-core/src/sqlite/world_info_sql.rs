//! Single-truth SQL helpers for `world_books`, `world_entries`, and `world_entries_fts`.
//! Shared by schema migration, archive export, `SqliteWorldInfoRepository`, flat migration,
//! and sync projection to avoid duplicating the 35-column mapping across adapters.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params, params_from_iter};
use serde_json::Value;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::world_info::codec::{
    parse_single_world_entry, parse_world_book_json, serialize_world_book_json,
    sync_entry_fields_into_extra_raw,
};
use tt_domain::models::world_info::distill::{refresh_entry_derived_fields, sha256_hex};
use tt_domain::models::world_info::{
    SelectiveLogic, WorldBookMeta, WorldEntry, WorldEntryCharacterFilter, WorldEntryKeyRef,
    WorldEntryL1Source, build_book_graph_edges, build_book_mention_edges_for_sources,
};
use tt_ports::repositories::world_info_repository::{
    RawWorldEntryInput, WorldBookReplaceMode, WorldEntryHeader,
};

use super::{
    WORLD_BOOKS_REVISION_WATERMARK_KEY, map_sqlite_error, next_monotonic_revision_in_tx,
    query_optional, query_vec,
};

const SQLITE_IN_BATCH_SIZE: usize = 500;

pub const WORLD_ENTRY_SELECT_COLUMNS: &str = "
    id, book_name, entry_key, uid, display_order, comment, content, content_sha256,
    token_count, l0_line, l1_card, l1_source, l1_content_sha256,
    disabled, constant, vectorized, selective, selective_logic,
    keys_json, keys_text, secondary_keys_json, position, depth, role, outlet_name,
    probability, use_probability, ignore_budget, scan_depth, case_sensitive, match_whole_words,
    exclude_recursion, prevent_recursion, delay_until_recursion, sticky, cooldown, delay,
    inclusion_group, group_override, group_weight, use_group_scoring,
    triggers_json, character_filter_json, decorators_json, match_sources_mask,
    extra_raw_json, updated_at_ms
";

pub const WORLD_ENTRY_HEADER_SELECT_COLUMNS: &str = "
    book_name, entry_key, uid, display_order, comment, content_sha256,
    token_count, disabled, constant, selective, selective_logic,
    keys_json, secondary_keys_json, position, depth, role, outlet_name,
    probability, use_probability, ignore_budget, scan_depth, case_sensitive, match_whole_words,
    exclude_recursion, prevent_recursion, delay_until_recursion, sticky, cooldown, delay,
    inclusion_group, group_override, group_weight, use_group_scoring,
    triggers_json, character_filter_json, decorators_json, match_sources_mask,
    updated_at_ms
";

pub fn decode_world_book_meta_row(row: &Row<'_>) -> rusqlite::Result<WorldBookMeta> {
    let order_json: String = row.get(3)?;
    let entry_key_order: Vec<String> = serde_json::from_str(&order_json).unwrap_or_default();
    let entry_count = row.get::<_, i64>(4)?.max(0) as usize;
    let constant_tokens = row.get::<_, i64>(7)?.max(0) as usize;
    Ok(WorldBookMeta {
        name: row.get(0)?,
        display_name: row.get(1)?,
        book_meta_raw: row.get(2)?,
        entry_key_order,
        entry_count,
        constant_tokens,
        revision: row.get(5)?,
        updated_at_ms: row.get(6)?,
    })
}

pub fn decode_world_entry_row(row: &Row<'_>) -> rusqlite::Result<WorldEntry> {
    let keys_json: String = row.get(18)?;
    let secondary_keys_json: String = row.get(20)?;
    let triggers_json: String = row.get(41)?;
    let char_filter_json: Option<String> = row.get(42)?;
    let decorators_json: String = row.get(43)?;

    Ok(WorldEntry {
        id: Some(row.get(0)?),
        book_name: row.get(1)?,
        entry_key: row.get(2)?,
        uid: row.get(3)?,
        display_order: row.get(4)?,
        comment: row.get(5)?,
        content: row.get(6)?,
        content_sha256: row.get(7)?,
        token_count: row.get::<_, i64>(8)?.max(0) as usize,
        l0_line: row.get(9)?,
        l1_card: row.get(10)?,
        l1_source: WorldEntryL1Source::parse_str(&row.get::<_, String>(11)?),
        l1_content_sha256: row.get(12)?,
        disabled: row.get::<_, i64>(13)? != 0,
        constant: row.get::<_, i64>(14)? != 0,
        vectorized: row.get::<_, i64>(15)? != 0,
        selective: row.get::<_, i64>(16)? != 0,
        selective_logic: SelectiveLogic::from_i32(row.get(17)?),
        keys: serde_json::from_str(&keys_json).unwrap_or_default(),
        keys_text: row.get(19)?,
        secondary_keys: serde_json::from_str(&secondary_keys_json).unwrap_or_default(),
        position: row.get(21)?,
        depth: row.get(22)?,
        role: row.get(23)?,
        outlet_name: row.get(24)?,
        probability: row.get(25)?,
        use_probability: row.get::<_, i64>(26)? != 0,
        ignore_budget: row.get::<_, i64>(27)? != 0,
        scan_depth: row.get(28)?,
        case_sensitive: row.get::<_, Option<i64>>(29)?.map(|v| v != 0),
        match_whole_words: row.get::<_, Option<i64>>(30)?.map(|v| v != 0),
        exclude_recursion: row.get::<_, i64>(31)? != 0,
        prevent_recursion: row.get::<_, i64>(32)? != 0,
        delay_until_recursion: row.get(33)?,
        sticky: row.get(34)?,
        cooldown: row.get(35)?,
        delay: row.get(36)?,
        inclusion_group: row.get(37)?,
        group_override: row.get::<_, i64>(38)? != 0,
        group_weight: row.get(39)?,
        use_group_scoring: row.get::<_, Option<i64>>(40)?.map(|v| v != 0),
        triggers: serde_json::from_str(&triggers_json).unwrap_or_default(),
        character_filter: char_filter_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<WorldEntryCharacterFilter>(raw).ok()),
        decorators: serde_json::from_str(&decorators_json).unwrap_or_default(),
        match_sources_mask: row.get::<_, i64>(44)?.max(0) as u32,
        extra_raw_json: row.get(45)?,
        updated_at_ms: row.get(46)?,
    })
}

pub fn decode_world_entry_header_row(row: &Row<'_>) -> rusqlite::Result<WorldEntryHeader> {
    let keys_json: String = row.get(11)?;
    let secondary_keys_json: String = row.get(12)?;
    let triggers_json: String = row.get(33)?;
    let char_filter_json: Option<String> = row.get(34)?;
    let decorators_json: String = row.get(35)?;

    Ok(WorldEntryHeader {
        book_name: row.get(0)?,
        entry_key: row.get(1)?,
        uid: row.get(2)?,
        display_order: row.get(3)?,
        comment: row.get(4)?,
        content_sha256: row.get(5)?,
        token_count: row.get::<_, i64>(6)?.max(0) as usize,
        disabled: row.get::<_, i64>(7)? != 0,
        constant: row.get::<_, i64>(8)? != 0,
        selective: row.get::<_, i64>(9)? != 0,
        selective_logic: SelectiveLogic::from_i32(row.get(10)?),
        keys: serde_json::from_str(&keys_json).unwrap_or_default(),
        secondary_keys: serde_json::from_str(&secondary_keys_json).unwrap_or_default(),
        position: row.get(13)?,
        depth: row.get(14)?,
        role: row.get(15)?,
        outlet_name: row.get(16)?,
        probability: row.get(17)?,
        use_probability: row.get::<_, i64>(18)? != 0,
        ignore_budget: row.get::<_, i64>(19)? != 0,
        scan_depth: row.get(20)?,
        case_sensitive: row.get::<_, Option<i64>>(21)?.map(|v| v != 0),
        match_whole_words: row.get::<_, Option<i64>>(22)?.map(|v| v != 0),
        exclude_recursion: row.get::<_, i64>(23)? != 0,
        prevent_recursion: row.get::<_, i64>(24)? != 0,
        delay_until_recursion: row.get(25)?,
        sticky: row.get(26)?,
        cooldown: row.get(27)?,
        delay: row.get(28)?,
        inclusion_group: row.get(29)?,
        group_override: row.get::<_, i64>(30)? != 0,
        group_weight: row.get(31)?,
        use_group_scoring: row.get::<_, Option<i64>>(32)?.map(|v| v != 0),
        triggers: serde_json::from_str(&triggers_json).unwrap_or_default(),
        character_filter: char_filter_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<WorldEntryCharacterFilter>(raw).ok()),
        decorators: serde_json::from_str(&decorators_json).unwrap_or_default(),
        match_sources_mask: row.get::<_, i64>(36)?.max(0) as u32,
        updated_at_ms: row.get(37)?,
    })
}

fn sql_numbered_placeholders(start_index: usize, count: usize) -> String {
    let mut placeholders = String::with_capacity(count.saturating_mul(5));
    for offset in 0..count {
        if offset > 0 {
            placeholders.push_str(", ");
        }
        let _ = write!(&mut placeholders, "?{}", start_index + offset);
    }
    placeholders
}

pub fn read_world_book_meta(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<WorldBookMeta>, DomainError> {
    query_optional(
        conn,
        "SELECT wb.name, wb.display_name, wb.book_meta_raw, wb.entry_key_order_json,
                wb.entry_count, wb.revision, wb.updated_at_ms,
                COALESCE(
                    (SELECT SUM(MAX(we.token_count, 0))
                     FROM world_entries we
                     WHERE we.book_name = wb.name AND we.disabled = 0 AND we.constant = 1),
                    0
                ) AS constant_tokens
         FROM world_books wb
         WHERE wb.name = ?1",
        [book_name],
        decode_world_book_meta_row,
        "Read world_book metadata",
    )
}

pub fn list_world_books_meta_conn(conn: &Connection) -> Result<Vec<WorldBookMeta>, DomainError> {
    query_vec(
        conn,
        "SELECT wb.name, wb.display_name, wb.book_meta_raw, wb.entry_key_order_json,
                wb.entry_count, wb.revision, wb.updated_at_ms,
                COALESCE(ct.constant_tokens, 0) AS constant_tokens
         FROM world_books wb
         LEFT JOIN (
             SELECT book_name, SUM(MAX(token_count, 0)) AS constant_tokens
             FROM world_entries
             WHERE disabled = 0 AND constant = 1
             GROUP BY book_name
         ) ct ON ct.book_name = wb.name
         ORDER BY wb.name ASC",
        [],
        decode_world_book_meta_row,
        [
            "Prepare list world_books",
            "Query list world_books",
            "Read world_book row",
        ],
    )
}

pub fn read_world_entries_for_book(
    conn: &Connection,
    book_name: &str,
) -> Result<Vec<WorldEntry>, DomainError> {
    let sql = format!(
        "SELECT {WORLD_ENTRY_SELECT_COLUMNS} FROM world_entries WHERE book_name = ?1 ORDER BY id ASC"
    );
    query_vec(
        conn,
        &sql,
        [book_name],
        decode_world_entry_row,
        [
            "Prepare read world_entries",
            "Query read world_entries",
            "Read world_entry row",
        ],
    )
}

/// Narrow-column projection of `world_entries` for `book_names` that skips `content`, `l0_line`,
/// `l1_card`, and `extra_raw_json`.
pub fn list_entry_headers_for_books_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<WorldEntryHeader>, DomainError> {
    if book_names.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {WORLD_ENTRY_HEADER_SELECT_COLUMNS}
         FROM world_entries
         WHERE book_name = ?1
         ORDER BY id ASC"
    );
    let mut seen_books = HashSet::<&str>::with_capacity(book_names.len());
    let mut results = Vec::new();
    for book_name in book_names {
        if book_name.is_empty() || !seen_books.insert(book_name.as_str()) {
            continue;
        }
        results.extend(query_vec(
            conn,
            &sql,
            [book_name.as_str()],
            decode_world_entry_header_row,
            [
                "Prepare read world_entry headers",
                "Query read world_entry headers",
                "Read world_entry header row",
            ],
        )?);
    }
    Ok(results)
}

/// Batch-fetches full `WorldEntry` rows for `(book_name, uid)` keys grouped by book in chunks of
/// `SQLITE_IN_BATCH_SIZE` via `idx_world_entries_book_uid`.
pub fn get_entries_by_keys_conn(
    conn: &Connection,
    keys: &[(String, i64)],
) -> Result<Vec<WorldEntry>, DomainError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut grouped = BTreeMap::<&str, BTreeSet<i64>>::new();
    for (book_name, uid) in keys {
        if !book_name.is_empty() {
            grouped.entry(book_name.as_str()).or_default().insert(*uid);
        }
    }
    if grouped.is_empty() {
        return Ok(Vec::new());
    }

    let mut results = Vec::new();
    for (book_name, uid_set) in grouped {
        let uids: Vec<i64> = uid_set.into_iter().collect();
        for chunk in uids.chunks(SQLITE_IN_BATCH_SIZE) {
            let placeholders = sql_numbered_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT {WORLD_ENTRY_SELECT_COLUMNS}
                 FROM world_entries
                 WHERE book_name = ?1 AND uid IN ({placeholders})
                 ORDER BY id ASC"
            );
            let mut bound = Vec::<ValueRef<'_>>::with_capacity(1 + chunk.len());
            bound.push(ValueRef::Text(book_name.as_bytes()));
            for &uid in chunk {
                bound.push(ValueRef::Integer(uid));
            }
            results.extend(query_vec(
                conn,
                &sql,
                params_from_iter(bound),
                decode_world_entry_row,
                [
                    "Prepare batch read world_entries by keys",
                    "Query batch read world_entries by keys",
                    "Read batch world_entry row",
                ],
            )?);
        }
    }
    Ok(results)
}

/// Minimal sync-projection payload for a single world book: reads ONLY `book_meta_raw`,
/// `entry_key_order`, `updated_at_ms`, and `(entry_key, extra_raw_json)` pairs, skipping the
/// `SUM(token_count)` subquery, 45 unused entry columns, and per-entry JSON field decoding.
pub struct RawWorldBookSyncRecord {
    pub book_meta_raw: String,
    pub entry_key_order: Vec<String>,
    pub updated_at_ms: i64,
    pub entries: Vec<(String, String)>,
}

pub fn read_world_book_raw_for_sync(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<RawWorldBookSyncRecord>, DomainError> {
    let Some((book_meta_raw, order_json, updated_at_ms)) = query_optional(
        conn,
        "SELECT book_meta_raw, entry_key_order_json, updated_at_ms
         FROM world_books
         WHERE name = ?1",
        [book_name],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        },
        "Read raw world_book metadata for sync",
    )?
    else {
        return Ok(None);
    };
    let entry_key_order: Vec<String> = serde_json::from_str(&order_json).unwrap_or_default();
    let entries = query_vec(
        conn,
        "SELECT entry_key, extra_raw_json
         FROM world_entries
         WHERE book_name = ?1
         ORDER BY id ASC",
        [book_name],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        [
            "Prepare read raw world_entries for sync",
            "Query read raw world_entries for sync",
            "Read raw world_entry row for sync",
        ],
    )?;
    Ok(Some(RawWorldBookSyncRecord {
        book_meta_raw,
        entry_key_order,
        updated_at_ms,
        entries,
    }))
}

pub fn read_world_entry_by_uid(
    conn: &Connection,
    book_name: &str,
    uid: i64,
) -> Result<Option<WorldEntry>, DomainError> {
    let sql = format!(
        "SELECT {WORLD_ENTRY_SELECT_COLUMNS} FROM world_entries WHERE book_name = ?1 AND uid = ?2 LIMIT 1"
    );
    query_optional(
        conn,
        &sql,
        params![book_name, uid],
        decode_world_entry_row,
        "Read world_entry by uid",
    )
}

pub fn read_world_entry_by_key(
    conn: &Connection,
    book_name: &str,
    entry_key: &str,
) -> Result<Option<WorldEntry>, DomainError> {
    let sql = format!(
        "SELECT {WORLD_ENTRY_SELECT_COLUMNS} FROM world_entries WHERE book_name = ?1 AND entry_key = ?2 LIMIT 1"
    );
    query_optional(
        conn,
        &sql,
        params![book_name, entry_key],
        decode_world_entry_row,
        "Read world_entry by key",
    )
}

struct ExistingEntryPreserved {
    uid: i64,
    disabled: bool,
    keys_json: String,
    inclusion_group: String,
    content_sha256: String,
    l1_card: String,
    l1_source: String,
    l1_content_sha256: String,
    extra_raw_json: String,
}

fn read_existing_entry_preserved(
    tx: &Transaction<'_>,
    book_name: &str,
    entry_key: &str,
) -> Result<Option<ExistingEntryPreserved>, DomainError> {
    tx.query_row(
        "SELECT uid, disabled, keys_json, inclusion_group, content_sha256,
                l1_card, l1_source, l1_content_sha256, extra_raw_json
         FROM world_entries WHERE book_name = ?1 AND entry_key = ?2",
        params![book_name, entry_key],
        |r| {
            Ok(ExistingEntryPreserved {
                uid: r.get(0)?,
                disabled: r.get::<_, i64>(1)? != 0,
                keys_json: r.get(2)?,
                inclusion_group: r.get(3)?,
                content_sha256: r.get(4)?,
                l1_card: r.get(5)?,
                l1_source: r.get(6)?,
                l1_content_sha256: r.get(7)?,
                extra_raw_json: r.get(8)?,
            })
        },
    )
    .optional()
    .map_err(|e| map_sqlite_error("Read existing world_entry preserved fields", e))
}

enum BookEdgeUpdatePlan {
    None,
    /// Only active entries' `content` changed (uid, disabled, keys, and inclusion_group unchanged).
    /// Keyed by `source_uid -> (entry_key, content)`; if two distinct `entry_key`s share a `uid`
    /// in the same batch, the plan immediately escalates to `FullRebuild`.
    ContentOnly(BTreeMap<i64, (String, String)>),
    FullRebuild,
}

impl BookEdgeUpdatePlan {
    fn record_entry_change(
        &mut self,
        prev_uid: i64,
        prev_disabled: bool,
        prev_keys_json: &str,
        prev_inclusion_group: &str,
        prev_content_sha256: &str,
        next: &WorldEntry,
    ) {
        if matches!(self, Self::FullRebuild) {
            return;
        }
        let prev_keys: Vec<String> = serde_json::from_str(prev_keys_json).unwrap_or_default();
        if prev_uid != next.uid
            || prev_disabled != next.disabled
            || prev_inclusion_group != next.inclusion_group
            || prev_keys != next.keys
        {
            *self = Self::FullRebuild;
            return;
        }
        if prev_content_sha256 != next.content_sha256 && !next.disabled {
            match self {
                Self::None => {
                    let mut changed = BTreeMap::new();
                    changed.insert(next.uid, (next.entry_key.clone(), next.content.clone()));
                    *self = Self::ContentOnly(changed);
                }
                Self::ContentOnly(changed) => {
                    if let Some((existing_key, _)) = changed.get(&next.uid)
                        && existing_key != &next.entry_key
                    {
                        *self = Self::FullRebuild;
                        return;
                    }
                    changed.insert(next.uid, (next.entry_key.clone(), next.content.clone()));
                }
                Self::FullRebuild => {}
            }
        }
    }

    fn record_preserved_change(
        &mut self,
        prev: Option<&ExistingEntryPreserved>,
        next: &WorldEntry,
    ) {
        match prev {
            Some(prev) => self.record_entry_change(
                prev.uid,
                prev.disabled,
                &prev.keys_json,
                &prev.inclusion_group,
                &prev.content_sha256,
                next,
            ),
            None => *self = Self::FullRebuild,
        }
    }
}

fn json_id_as_string(value: &Value) -> Option<String> {
    if let Some(n) = value.as_i64() {
        return Some(n.to_string());
    }
    if let Some(n) = value.as_u64() {
        return Some(n.to_string());
    }
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn entry_original_id_string(elem: &Value) -> Option<String> {
    elem.get("uid")
        .filter(|v| !v.is_null())
        .and_then(json_id_as_string)
        .or_else(|| {
            elem.get("id")
                .filter(|v| !v.is_null())
                .and_then(json_id_as_string)
        })
}

fn array_entry_matches_key_or_id(elem: &Value, key: &str, id_hint: Option<&str>) -> bool {
    let Some(elem_id) = entry_original_id_string(elem) else {
        return false;
    };
    let trimmed_key = key.trim();
    (!trimmed_key.is_empty() && elem_id == trimmed_key)
        || id_hint.is_some_and(|hint| elem_id == hint)
}

fn patch_book_meta_original_data_entries(
    book_meta_raw: &str,
    patch: &BTreeMap<String, Value>,
) -> Result<String, DomainError> {
    if patch.is_empty() {
        return Ok(book_meta_raw.to_owned());
    }
    let base = if book_meta_raw.trim().is_empty() {
        "{}"
    } else {
        book_meta_raw
    };
    let mut root = JsonDocument::parse(base.as_bytes()).map_err(|error| {
        DomainError::InvalidData(format!("World book metadata is invalid JSON: {error}"))
    })?;

    let existing_entries_raw = root
        .object_mut(&["originalData"])
        .map_err(|error| {
            DomainError::InvalidData(format!("World book originalData is invalid JSON: {error}"))
        })?
        .and_then(|orig| orig.get_raw("entries"));

    if existing_entries_raw.is_none() && patch.values().all(Value::is_null) {
        return Ok(book_meta_raw.to_owned());
    }

    let is_array = existing_entries_raw
        .as_ref()
        .is_some_and(|raw| raw.get().trim_start().starts_with('['));

    if is_array {
        let orig = root
            .object_mut(&["originalData"])
            .map_err(|error| {
                DomainError::InvalidData(format!(
                    "World book originalData is invalid JSON: {error}"
                ))
            })?
            .expect("originalData object exists");
        let entries_raw = orig
            .get_raw("entries")
            .expect("originalData.entries array exists");
        let mut arr: Vec<Value> = serde_json::from_str(entries_raw.get()).map_err(|error| {
            DomainError::InvalidData(format!(
                "World book originalData.entries array is invalid JSON: {error}"
            ))
        })?;
        for (key, val) in patch {
            let id_hint = entry_original_id_string(val);
            if val.is_null() {
                arr.retain(|elem| !array_entry_matches_key_or_id(elem, key, id_hint.as_deref()));
            } else if let Some(idx) = arr
                .iter()
                .position(|elem| array_entry_matches_key_or_id(elem, key, id_hint.as_deref()))
            {
                arr[idx] = val.clone();
            } else {
                arr.push(val.clone());
            }
        }
        orig.set("entries", &Value::Array(arr));
    } else {
        let entries_obj = root
            .object_entry(&["originalData", "entries"])
            .map_err(|error| {
                DomainError::InvalidData(format!(
                    "World book originalData.entries is invalid JSON: {error}"
                ))
            })?;
        for (key, val) in patch {
            let id_hint = entry_original_id_string(val);
            let matched_key = if entries_obj.get_raw(key).is_some() {
                key.clone()
            } else {
                entries_obj
                    .iter_raw()
                    .into_iter()
                    .find_map(|(existing_key, raw)| {
                        serde_json::from_str::<Value>(raw.get())
                            .ok()
                            .filter(|parsed| {
                                array_entry_matches_key_or_id(parsed, key, id_hint.as_deref())
                            })
                            .map(|_| existing_key)
                    })
                    .unwrap_or_else(|| key.clone())
            };
            if val.is_null() {
                entries_obj.remove(&matched_key);
                if matched_key != *key {
                    entries_obj.remove(key);
                }
            } else {
                entries_obj.set(&matched_key, val);
            }
        }
    }

    Ok(root.to_string())
}

fn delete_book_meta_original_data_entries(
    book_meta_raw: &str,
    removed_keys: &HashSet<String>,
    removed_uids: &[i64],
) -> Result<Option<String>, DomainError> {
    if book_meta_raw.trim().is_empty() || (removed_keys.is_empty() && removed_uids.is_empty()) {
        return Ok(None);
    }
    let mut root = JsonDocument::parse(book_meta_raw.as_bytes()).map_err(|error| {
        DomainError::InvalidData(format!("World book metadata is invalid JSON: {error}"))
    })?;
    let Some(orig) = root.object_mut(&["originalData"]).map_err(|error| {
        DomainError::InvalidData(format!("World book originalData is invalid JSON: {error}"))
    })?
    else {
        return Ok(None);
    };
    let Some(entries_raw) = orig.get_raw("entries") else {
        return Ok(None);
    };

    let mut all_keys: HashSet<String> = removed_keys
        .iter()
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty())
        .collect();
    for key in removed_keys {
        all_keys.insert(key.clone());
    }
    for uid in removed_uids {
        all_keys.insert(uid.to_string());
    }

    let trimmed = entries_raw.get().trim_start();
    if trimmed.starts_with('[') {
        let mut arr: Vec<Value> = serde_json::from_str(entries_raw.get()).map_err(|error| {
            DomainError::InvalidData(format!(
                "World book originalData.entries array is invalid JSON: {error}"
            ))
        })?;
        let before = arr.len();
        arr.retain(|elem| !entry_original_id_string(elem).is_some_and(|id| all_keys.contains(&id)));
        if arr.len() == before {
            return Ok(None);
        }
        orig.set("entries", &Value::Array(arr));
        return Ok(Some(root.to_string()));
    }

    if trimmed.starts_with('{')
        && let Some(entries_obj) = orig.object_mut(&["entries"]).map_err(|error| {
            DomainError::InvalidData(format!(
                "World book originalData.entries object is invalid JSON: {error}"
            ))
        })?
    {
        let keys_to_remove: Vec<String> = entries_obj
            .iter_raw()
            .into_iter()
            .filter_map(|(k, raw)| {
                if all_keys.contains(&k) || all_keys.contains(k.trim()) {
                    return Some(k);
                }
                let matches_value = serde_json::from_str::<Value>(raw.get())
                    .ok()
                    .and_then(|parsed| entry_original_id_string(&parsed))
                    .is_some_and(|id| all_keys.contains(&id));
                matches_value.then_some(k)
            })
            .collect();
        if keys_to_remove.is_empty() {
            return Ok(None);
        }
        for key in &keys_to_remove {
            entries_obj.remove(key);
        }
        return Ok(Some(root.to_string()));
    }

    Ok(None)
}

/// Reconstructs a full lossless SillyTavern WorldInfo JSON document directly from
/// `world_books` + `world_entries`, together with its monotonic revision from the same read snapshot.
pub fn reconstruct_world_book_json_with_revision_from_conn(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<(Vec<u8>, i64)>, DomainError> {
    let Some(meta) = read_world_book_meta(conn, book_name)? else {
        return Ok(None);
    };
    let revision = meta.revision;
    let entries = read_world_entries_for_book(conn, book_name)?;
    let bytes = serialize_world_book_json(&meta, &entries)?;
    Ok(Some((bytes, revision)))
}

/// Reconstructs a full lossless SillyTavern WorldInfo JSON document directly from
/// `world_books` + `world_entries`.
pub fn reconstruct_world_book_json_from_conn(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<Vec<u8>>, DomainError> {
    reconstruct_world_book_json_with_revision_from_conn(conn, book_name)
        .map(|opt| opt.map(|(bytes, _)| bytes))
}

/// Inserts or incrementally diffs a whole WorldInfo JSON document into `world_books` + `world_entries`.
///
/// Unchanged entries (matching `entry_key` and identical `extra_raw_json`) are skipped so
/// FTS5 triggers do zero redundant work, and user/LLM-authored L1 summaries survive edits
/// when an entry's `content_sha256` did not change.
pub fn upsert_world_book_from_json_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    raw_bytes: &[u8],
    updated_at_ms: i64,
) -> Result<usize, DomainError> {
    upsert_world_book_from_json_with_revision_in_tx(tx, book_name, raw_bytes, updated_at_ms, None)
        .map(|(count, _)| count)
}

/// Inserts or incrementally diffs a whole WorldInfo JSON document with optional optimistic locking
/// (`expected_revision`, using `0` for newly created books) inside an active SQLite write transaction.
/// Returns `(entry_count, new_revision)`.
pub fn upsert_world_book_from_json_with_revision_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    raw_bytes: &[u8],
    updated_at_ms: i64,
    expected_revision: Option<i64>,
) -> Result<(usize, i64), DomainError> {
    let parsed = parse_world_book_json(book_name, raw_bytes, updated_at_ms)?;
    let existing_revision: Option<i64> = tx
        .query_row(
            "SELECT revision FROM world_books WHERE name = ?1",
            [book_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Read existing world_book revision", e))?;
    let current_revision = existing_revision.unwrap_or(0);
    if let Some(expected) = expected_revision
        && expected != current_revision
    {
        return Err(DomainError::Conflict(format!(
            "World book `{book_name}` revision conflict: expected revision {expected}, current revision {current_revision}"
        )));
    }
    let next_revision =
        next_monotonic_revision_in_tx(tx, WORLD_BOOKS_REVISION_WATERMARK_KEY, current_revision)?;

    let entry_key_order_json =
        serde_json::to_string(&parsed.meta.entry_key_order).map_err(|e| {
            DomainError::InternalError(format!("Failed to serialize entry_key_order: {e}"))
        })?;

    tx.execute(
        "INSERT INTO world_books
            (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(name) DO UPDATE SET
            display_name = excluded.display_name,
            book_meta_raw = excluded.book_meta_raw,
            entry_key_order_json = excluded.entry_key_order_json,
            entry_count = excluded.entry_count,
            revision = excluded.revision,
            updated_at_ms = excluded.updated_at_ms",
        params![
            parsed.meta.name,
            parsed.meta.display_name,
            parsed.meta.book_meta_raw,
            entry_key_order_json,
            parsed.entries.len() as i64,
            next_revision,
            updated_at_ms,
        ],
    )
    .map_err(|e| map_sqlite_error("Upsert world_books row", e))?;

    // Load existing entries keyed by `entry_key` for O(diff) incremental update, L1 preservation,
    // and graph edge dirty classification.
    let mut existing_by_key = HashMap::<String, ExistingEntryPreserved>::new();
    if existing_revision.is_some() {
        let mut stmt = tx
            .prepare(
                "SELECT entry_key, uid, disabled, keys_json, inclusion_group,
                        extra_raw_json, content_sha256, l1_card, l1_source, l1_content_sha256
                 FROM world_entries WHERE book_name = ?1",
            )
            .map_err(|e| map_sqlite_error("Prepare existing world_entries diff", e))?;
        let rows = stmt
            .query_map([book_name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ExistingEntryPreserved {
                        uid: r.get(1)?,
                        disabled: r.get::<_, i64>(2)? != 0,
                        keys_json: r.get(3)?,
                        inclusion_group: r.get(4)?,
                        extra_raw_json: r.get(5)?,
                        content_sha256: r.get(6)?,
                        l1_card: r.get(7)?,
                        l1_source: r.get(8)?,
                        l1_content_sha256: r.get(9)?,
                    },
                ))
            })
            .map_err(|e| map_sqlite_error("Query existing world_entries diff", e))?;
        for row in rows {
            let (ek, preserved) =
                row.map_err(|e| map_sqlite_error("Read existing world_entries diff", e))?;
            existing_by_key.insert(ek, preserved);
        }
    }

    let mut edge_plan = if existing_revision.is_some() {
        BookEdgeUpdatePlan::None
    } else {
        BookEdgeUpdatePlan::FullRebuild
    };
    let mut incoming_keys = HashSet::<String>::with_capacity(parsed.entries.len());
    for mut entry in parsed.entries {
        incoming_keys.insert(entry.entry_key.clone());
        let prev = existing_by_key.get(&entry.entry_key);
        if let Some(prev) = prev {
            if prev.extra_raw_json == entry.extra_raw_json {
                continue;
            }
            // Preserve user/LLM-authored L1 card when L2 content hash is unchanged.
            if prev.content_sha256 == entry.content_sha256
                && prev.l1_source != "auto"
                && !entry.is_short()
            {
                entry.l1_card = prev.l1_card.clone();
                entry.l1_source = WorldEntryL1Source::parse_str(&prev.l1_source);
                entry.l1_content_sha256 = prev.l1_content_sha256.clone();
            }
        }
        edge_plan.record_preserved_change(prev, &entry);
        upsert_world_entry_row_in_tx(tx, &entry)?;
    }

    for stale_key in existing_by_key.keys() {
        if !incoming_keys.contains(stale_key) {
            edge_plan = BookEdgeUpdatePlan::FullRebuild;
            tx.execute(
                "DELETE FROM world_entries WHERE book_name = ?1 AND entry_key = ?2",
                params![book_name, stale_key],
            )
            .map_err(|e| map_sqlite_error("Delete removed world_entry", e))?;
        }
    }

    apply_book_edge_update_plan_in_tx(tx, book_name, edge_plan, updated_at_ms)?;

    Ok((incoming_keys.len(), next_revision))
}

fn world_edges_table_exists(tx: &Transaction<'_>) -> Result<bool, DomainError> {
    Ok(tx
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'world_edges' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Check world_edges table", e))?
        .unwrap_or(false))
}

/// Removes any `world_edges` rows incident to `book_name` whose endpoint entry UID no longer
/// exists as an active (`disabled = 0`) row in `world_entries`, inside the caller's active
/// write transaction.
pub fn prune_orphan_world_edges_for_book_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
) -> Result<usize, DomainError> {
    if !world_edges_table_exists(tx)? {
        return Ok(0);
    }
    tx.execute(
        "DELETE FROM world_edges
         WHERE (source_book = ?1 AND NOT EXISTS (
             SELECT 1 FROM world_entries e
             WHERE e.book_name = world_edges.source_book
               AND e.uid = world_edges.source_uid
               AND e.disabled = 0
         ))
            OR (target_book = ?1 AND NOT EXISTS (
             SELECT 1 FROM world_entries e
             WHERE e.book_name = world_edges.target_book
               AND e.uid = world_edges.target_uid
               AND e.disabled = 0
         ))",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Prune orphan world_edges for world book", e))
}

/// Atomically rebuilds deterministic derived `world_edges` for `book_name` and prunes any
/// incoming edges targeting deleted or disabled entries in `book_name` inside the caller's
/// active SQLite write transaction.
pub fn rebuild_book_world_edges_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    updated_at_ms: i64,
) -> Result<usize, DomainError> {
    if !world_edges_table_exists(tx)? {
        return Ok(0);
    }

    // 1. Replace all outgoing derived edges owned by `book_name`.
    tx.execute(
        "DELETE FROM world_edges WHERE source_book = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Clear outgoing world_edges for world book", e))?;

    // 2. Prune incoming edges targeting deleted or disabled entries in `book_name`.
    tx.execute(
        "DELETE FROM world_edges
         WHERE target_book = ?1
           AND NOT EXISTS (
               SELECT 1 FROM world_entries e
               WHERE e.book_name = world_edges.target_book
                 AND e.uid = world_edges.target_uid
                 AND e.disabled = 0
           )",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Prune stale incoming world_edges for world book", e))?;

    // 3. Recompute deterministic edges from the exact same transaction snapshot.
    let entries = read_world_entries_for_book(tx, book_name)?;
    let edges = build_book_graph_edges(&entries);
    if edges.is_empty() {
        return Ok(0);
    }

    let mut insert_stmt = tx
        .prepare_cached(
            "INSERT INTO world_edges
                (source_book, source_uid, target_book, target_uid, edge_kind, weight, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(source_book, source_uid, target_book, target_uid, edge_kind) DO UPDATE SET
                weight = MAX(world_edges.weight, excluded.weight),
                updated_at_ms = excluded.updated_at_ms",
        )
        .map_err(|e| map_sqlite_error("Prepare insert derived world_edge", e))?;

    for edge in &edges {
        insert_stmt
            .execute(params![
                edge.source_book,
                edge.source_uid,
                edge.target_book,
                edge.target_uid,
                edge.edge_kind,
                f64::from(edge.weight),
                updated_at_ms,
            ])
            .map_err(|e| map_sqlite_error("Insert derived world_edge", e))?;
    }
    drop(insert_stmt);

    let stored: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM world_edges WHERE source_book = ?1",
            [book_name],
            |r| r.get(0),
        )
        .map_err(|e| map_sqlite_error("Count rebuilt world_edges", e))?;
    Ok(stored.max(0) as usize)
}

fn apply_book_edge_update_plan_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    plan: BookEdgeUpdatePlan,
    updated_at_ms: i64,
) -> Result<usize, DomainError> {
    match plan {
        BookEdgeUpdatePlan::None => Ok(0),
        BookEdgeUpdatePlan::ContentOnly(changed_sources) => {
            refresh_book_entry_mention_edges_in_tx(tx, book_name, &changed_sources, updated_at_ms)
        }
        BookEdgeUpdatePlan::FullRebuild => {
            rebuild_book_world_edges_in_tx(tx, book_name, updated_at_ms)
        }
    }
}

fn refresh_book_entry_mention_edges_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    changed_sources: &BTreeMap<i64, (String, String)>,
    updated_at_ms: i64,
) -> Result<usize, DomainError> {
    if changed_sources.is_empty() || !world_edges_table_exists(tx)? {
        return Ok(0);
    }

    // Read only `(uid, keys_json)` of active entries in `ORDER BY id ASC` so mention target
    // ordering matches `build_book_graph_edges` identically without scanning unrelated content.
    let active_keys: Vec<WorldEntryKeyRef> = query_vec(
        tx,
        "SELECT uid, keys_json
         FROM world_entries
         WHERE book_name = ?1 AND disabled = 0
         ORDER BY id ASC",
        [book_name],
        |r| {
            let uid: i64 = r.get(0)?;
            let keys_json: String = r.get(1)?;
            let keys: Vec<String> = serde_json::from_str(&keys_json).unwrap_or_default();
            Ok(WorldEntryKeyRef { uid, keys })
        },
        [
            "Prepare read active world_entry keys",
            "Query read active world_entry keys",
            "Read active world_entry key row",
        ],
    )?;

    // `world_entries` only enforces UNIQUE(book_name, entry_key), so multiple active entries
    // may share a `uid`. If any modified `uid` appears more than once, fall back to a full
    // book rebuild so sibling entries' `mentions` edges are never dropped.
    let mut changed_uid_counts = HashMap::<i64, usize>::with_capacity(changed_sources.len());
    for entry in &active_keys {
        if changed_sources.contains_key(&entry.uid) {
            let count = changed_uid_counts.entry(entry.uid).or_insert(0);
            *count += 1;
            if *count > 1 {
                return rebuild_book_world_edges_in_tx(tx, book_name, updated_at_ms);
            }
        }
    }

    let sources: Vec<(i64, &str)> = changed_sources
        .iter()
        .map(|(&uid, (_, content))| (uid, content.as_str()))
        .collect();
    let edges = build_book_mention_edges_for_sources(book_name, &active_keys, &sources);

    let mut delete_stmt = tx
        .prepare_cached(
            "DELETE FROM world_edges
             WHERE source_book = ?1 AND source_uid = ?2 AND edge_kind = 'mentions'",
        )
        .map_err(|e| map_sqlite_error("Prepare delete stale mention world_edges", e))?;
    for &source_uid in changed_sources.keys() {
        delete_stmt
            .execute(params![book_name, source_uid])
            .map_err(|e| map_sqlite_error("Delete stale mention world_edges", e))?;
    }
    drop(delete_stmt);

    if !edges.is_empty() {
        let mut insert_stmt = tx
            .prepare_cached(
                "INSERT INTO world_edges
                    (source_book, source_uid, target_book, target_uid, edge_kind, weight, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(source_book, source_uid, target_book, target_uid, edge_kind) DO UPDATE SET
                    weight = MAX(world_edges.weight, excluded.weight),
                    updated_at_ms = excluded.updated_at_ms",
            )
            .map_err(|e| map_sqlite_error("Prepare insert mention world_edge", e))?;
        for edge in &edges {
            insert_stmt
                .execute(params![
                    edge.source_book,
                    edge.source_uid,
                    edge.target_book,
                    edge.target_uid,
                    edge.edge_kind,
                    f64::from(edge.weight),
                    updated_at_ms,
                ])
                .map_err(|e| map_sqlite_error("Insert mention world_edge", e))?;
        }
    }

    Ok(edges.len())
}

/// Inserts or updates a single `WorldEntry` row inside an active transaction.
pub fn upsert_world_entry_row_in_tx(
    tx: &Transaction<'_>,
    entry: &WorldEntry,
) -> Result<(), DomainError> {
    let keys_json = serde_json::to_string(&entry.keys)
        .map_err(|e| DomainError::InternalError(format!("Serialize world entry keys: {e}")))?;
    let secondary_keys_json = serde_json::to_string(&entry.secondary_keys).map_err(|e| {
        DomainError::InternalError(format!("Serialize world entry secondary_keys: {e}"))
    })?;
    let triggers_json = serde_json::to_string(&entry.triggers)
        .map_err(|e| DomainError::InternalError(format!("Serialize world entry triggers: {e}")))?;
    let char_filter_json = entry
        .character_filter
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| {
            DomainError::InternalError(format!("Serialize world entry character_filter: {e}"))
        })?;
    let decorators_json = serde_json::to_string(&entry.decorators).map_err(|e| {
        DomainError::InternalError(format!("Serialize world entry decorators: {e}"))
    })?;

    tx.execute(
        "INSERT INTO world_entries (
            book_name, entry_key, uid, display_order, comment, content, content_sha256,
            token_count, l0_line, l1_card, l1_source, l1_content_sha256,
            disabled, constant, vectorized, selective, selective_logic,
            keys_json, keys_text, secondary_keys_json, position, depth, role, outlet_name,
            probability, use_probability, ignore_budget, scan_depth, case_sensitive, match_whole_words,
            exclude_recursion, prevent_recursion, delay_until_recursion, sticky, cooldown, delay,
            inclusion_group, group_override, group_weight, use_group_scoring,
            triggers_json, character_filter_json, decorators_json, match_sources_mask,
            extra_raw_json, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7,
            ?8, ?9, ?10, ?11, ?12,
            ?13, ?14, ?15, ?16, ?17,
            ?18, ?19, ?20, ?21, ?22, ?23, ?24,
            ?25, ?26, ?27, ?28, ?29, ?30,
            ?31, ?32, ?33, ?34, ?35, ?36,
            ?37, ?38, ?39, ?40,
            ?41, ?42, ?43, ?44,
            ?45, ?46
         )
         ON CONFLICT(book_name, entry_key) DO UPDATE SET
            uid = excluded.uid,
            display_order = excluded.display_order,
            comment = excluded.comment,
            content = excluded.content,
            content_sha256 = excluded.content_sha256,
            token_count = excluded.token_count,
            l0_line = excluded.l0_line,
            l1_card = excluded.l1_card,
            l1_source = excluded.l1_source,
            l1_content_sha256 = excluded.l1_content_sha256,
            disabled = excluded.disabled,
            constant = excluded.constant,
            vectorized = excluded.vectorized,
            selective = excluded.selective,
            selective_logic = excluded.selective_logic,
            keys_json = excluded.keys_json,
            keys_text = excluded.keys_text,
            secondary_keys_json = excluded.secondary_keys_json,
            position = excluded.position,
            depth = excluded.depth,
            role = excluded.role,
            outlet_name = excluded.outlet_name,
            probability = excluded.probability,
            use_probability = excluded.use_probability,
            ignore_budget = excluded.ignore_budget,
            scan_depth = excluded.scan_depth,
            case_sensitive = excluded.case_sensitive,
            match_whole_words = excluded.match_whole_words,
            exclude_recursion = excluded.exclude_recursion,
            prevent_recursion = excluded.prevent_recursion,
            delay_until_recursion = excluded.delay_until_recursion,
            sticky = excluded.sticky,
            cooldown = excluded.cooldown,
            delay = excluded.delay,
            inclusion_group = excluded.inclusion_group,
            group_override = excluded.group_override,
            group_weight = excluded.group_weight,
            use_group_scoring = excluded.use_group_scoring,
            triggers_json = excluded.triggers_json,
            character_filter_json = excluded.character_filter_json,
            decorators_json = excluded.decorators_json,
            match_sources_mask = excluded.match_sources_mask,
            extra_raw_json = excluded.extra_raw_json,
            updated_at_ms = excluded.updated_at_ms",
        params![
            entry.book_name,
            entry.entry_key,
            entry.uid,
            entry.display_order,
            entry.comment,
            entry.content,
            entry.content_sha256,
            entry.token_count as i64,
            entry.l0_line,
            entry.l1_card,
            entry.l1_source.as_str(),
            entry.l1_content_sha256,
            i64::from(entry.disabled),
            i64::from(entry.constant),
            i64::from(entry.vectorized),
            i64::from(entry.selective),
            entry.selective_logic.as_i32(),
            keys_json,
            entry.keys_text,
            secondary_keys_json,
            entry.position,
            entry.depth,
            entry.role,
            entry.outlet_name,
            entry.probability,
            i64::from(entry.use_probability),
            i64::from(entry.ignore_budget),
            entry.scan_depth,
            entry.case_sensitive.map(i64::from),
            entry.match_whole_words.map(i64::from),
            i64::from(entry.exclude_recursion),
            i64::from(entry.prevent_recursion),
            entry.delay_until_recursion,
            entry.sticky,
            entry.cooldown,
            entry.delay,
            entry.inclusion_group,
            i64::from(entry.group_override),
            entry.group_weight,
            entry.use_group_scoring.map(i64::from),
            triggers_json,
            char_filter_json,
            decorators_json,
            i64::from(entry.match_sources_mask),
            entry.extra_raw_json,
            entry.updated_at_ms,
        ],
    )
    .map_err(|e| map_sqlite_error("Upsert world_entries row", e))?;
    Ok(())
}

/// Upserts one or more single entries into an existing (or newly created) world book,
/// refreshing derived L0/L1 fields, syncing `extra_raw_json` losslessly, and updating
/// `world_books.entry_key_order_json`, `entry_count`, and `revision`.
pub fn upsert_single_entries_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    entries: Vec<WorldEntry>,
    updated_at_ms: i64,
) -> Result<Vec<WorldEntry>, DomainError> {
    upsert_single_entries_with_revision_in_tx(tx, book_name, entries, updated_at_ms, None)
        .map(|(saved, _)| saved)
}

/// Same as [`upsert_single_entries_in_tx`] with optional optimistic locking (`expected_revision`)
/// enforced atomically inside the active SQLite write transaction. Returns `(saved_entries, new_revision)`.
pub fn upsert_single_entries_with_revision_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    entries: Vec<WorldEntry>,
    updated_at_ms: i64,
    expected_revision: Option<i64>,
) -> Result<(Vec<WorldEntry>, i64), DomainError> {
    let existing_meta = read_world_book_meta(tx, book_name)?;
    let current_revision = existing_meta.as_ref().map(|m| m.revision).unwrap_or(0);
    if let Some(expected) = expected_revision
        && expected != current_revision
    {
        return Err(DomainError::Conflict(format!(
            "World book `{book_name}` revision conflict: expected revision {expected}, current revision {current_revision}"
        )));
    }
    let next_revision =
        next_monotonic_revision_in_tx(tx, WORLD_BOOKS_REVISION_WATERMARK_KEY, current_revision)?;
    let had_existing_book = existing_meta.is_some();
    let meta = match existing_meta {
        Some(meta) => meta,
        None => {
            tx.execute(
                "INSERT INTO world_books
                    (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES (?1, ?2, '{}', '[]', 0, 0, ?3)",
                params![book_name, book_name, updated_at_ms],
            )
            .map_err(|e| map_sqlite_error("Create world_books shell for entry upsert", e))?;
            WorldBookMeta {
                name: book_name.to_owned(),
                display_name: book_name.to_owned(),
                book_meta_raw: "{}".to_owned(),
                entry_key_order: Vec::new(),
                entry_count: 0,
                constant_tokens: 0,
                revision: 0,
                updated_at_ms,
            }
        }
    };

    let mut key_order = meta.entry_key_order;
    let mut key_set: HashSet<String> = key_order.iter().cloned().collect();
    let mut saved = Vec::with_capacity(entries.len());
    let mut edge_plan = if had_existing_book {
        BookEdgeUpdatePlan::None
    } else {
        BookEdgeUpdatePlan::FullRebuild
    };

    for mut entry in entries {
        entry.book_name = book_name.to_owned();
        if entry.entry_key.trim().is_empty() {
            entry.entry_key = entry.uid.to_string();
        }
        entry.updated_at_ms = updated_at_ms;
        // Preserve existing user/LLM-authored L1 card when content is unchanged, backfill
        // `extra_raw_json` when an IPC roundtrip omitted it, and detect graph-relevant changes.
        let caller_explicit_l1 =
            entry.l1_source != WorldEntryL1Source::Auto && !entry.l1_card.trim().is_empty();
        let needs_extra_raw_backfill = entry.extra_raw_json.trim().is_empty();
        let prev = if had_existing_book {
            read_existing_entry_preserved(tx, book_name, &entry.entry_key)?
        } else {
            None
        };
        if let Some(prev_row) = prev.as_ref() {
            if needs_extra_raw_backfill && !prev_row.extra_raw_json.trim().is_empty() {
                entry.extra_raw_json = prev_row.extra_raw_json.clone();
            }
            if !caller_explicit_l1
                && prev_row.content_sha256 == sha256_hex(&entry.content)
                && prev_row.l1_source != "auto"
                && !prev_row.l1_card.trim().is_empty()
            {
                entry.l1_card = prev_row.l1_card.clone();
                entry.l1_source = WorldEntryL1Source::parse_str(&prev_row.l1_source);
                entry.l1_content_sha256 = prev_row.l1_content_sha256.clone();
            }
        }
        refresh_entry_derived_fields(&mut entry, true);
        edge_plan.record_preserved_change(prev.as_ref(), &entry);
        sync_entry_fields_into_extra_raw(&mut entry)?;
        upsert_world_entry_row_in_tx(tx, &entry)?;
        if key_set.insert(entry.entry_key.clone()) {
            key_order.push(entry.entry_key.clone());
        }
        let reloaded = read_world_entry_by_key(tx, book_name, &entry.entry_key)?.unwrap_or(entry);
        saved.push(reloaded);
    }

    let count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM world_entries WHERE book_name = ?1",
            [book_name],
            |r| r.get(0),
        )
        .map_err(|e| map_sqlite_error("Count world_entries after upsert", e))?;
    let order_json = serde_json::to_string(&key_order)
        .map_err(|e| DomainError::InternalError(format!("Serialize entry_key_order_json: {e}")))?;
    tx.execute(
        "UPDATE world_books
         SET entry_key_order_json = ?1, entry_count = ?2, revision = ?3, updated_at_ms = ?4
         WHERE name = ?5",
        params![order_json, count, next_revision, updated_at_ms, book_name],
    )
    .map_err(|e| map_sqlite_error("Update world_books after entry upsert", e))?;

    apply_book_edge_update_plan_in_tx(tx, book_name, edge_plan, updated_at_ms)?;

    Ok((saved, next_revision))
}

/// Atomically parses and upserts raw SillyTavern WorldInfo entries inside an active SQLite write
/// transaction with optional optimistic locking (`expected_revision`) and atomic patching of
/// `book_meta_raw["originalData"]["entries"]`. Preserves user/LLM-authored L1 cards whenever
/// `content_sha256` is unchanged and invalidates them when content changes.
pub fn upsert_raw_entries_with_revision_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    entries: Vec<RawWorldEntryInput>,
    original_data_entries: Option<BTreeMap<String, Value>>,
    updated_at_ms: i64,
    expected_revision: Option<i64>,
) -> Result<(Vec<WorldEntry>, i64), DomainError> {
    let existing_meta = read_world_book_meta(tx, book_name)?;
    let current_revision = existing_meta.as_ref().map(|m| m.revision).unwrap_or(0);
    if let Some(expected) = expected_revision
        && expected != current_revision
    {
        return Err(DomainError::Conflict(format!(
            "World book `{book_name}` revision conflict: expected revision {expected}, current revision {current_revision}"
        )));
    }

    let has_original_patch = original_data_entries
        .as_ref()
        .is_some_and(|map| !map.is_empty());
    if entries.is_empty() && !has_original_patch {
        return Ok((Vec::new(), current_revision));
    }

    let mut parsed_entries = Vec::with_capacity(entries.len());
    for (idx, item) in entries.into_iter().enumerate() {
        let entry_key = if item.entry_key.trim().is_empty() {
            item.raw_entry
                .get("uid")
                .and_then(Value::as_i64)
                .map(|uid| uid.to_string())
                .ok_or_else(|| {
                    DomainError::InvalidData("Raw world entry requires a non-empty entryKey".into())
                })?
        } else {
            item.entry_key
        };
        let raw_json = serde_json::to_string(&item.raw_entry).map_err(|error| {
            DomainError::InvalidData(format!("Invalid raw world entry '{entry_key}': {error}"))
        })?;
        let parsed =
            parse_single_world_entry(book_name, &entry_key, idx as i64, &raw_json, updated_at_ms)?;
        parsed_entries.push(parsed);
    }

    let had_existing_book = existing_meta.is_some();
    let mut meta = match existing_meta {
        Some(meta) => meta,
        None => {
            tx.execute(
                "INSERT INTO world_books
                    (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES (?1, ?2, '{}', '[]', 0, 0, ?3)",
                params![book_name, book_name, updated_at_ms],
            )
            .map_err(|e| map_sqlite_error("Create world_books shell for raw entry upsert", e))?;
            WorldBookMeta {
                name: book_name.to_owned(),
                display_name: book_name.to_owned(),
                book_meta_raw: "{}".to_owned(),
                entry_key_order: Vec::new(),
                entry_count: 0,
                constant_tokens: 0,
                revision: 0,
                updated_at_ms,
            }
        }
    };

    if let Some(patch) = original_data_entries.as_ref().filter(|m| !m.is_empty()) {
        meta.book_meta_raw = patch_book_meta_original_data_entries(&meta.book_meta_raw, patch)?;
    }

    let mut key_order = meta.entry_key_order;
    let mut key_set: HashSet<String> = key_order.iter().cloned().collect();
    let mut saved = Vec::with_capacity(parsed_entries.len());
    let mut edge_plan = if had_existing_book {
        BookEdgeUpdatePlan::None
    } else {
        BookEdgeUpdatePlan::FullRebuild
    };

    for mut entry in parsed_entries {
        let prev = if had_existing_book {
            read_existing_entry_preserved(tx, book_name, &entry.entry_key)?
        } else {
            None
        };
        if let Some(prev_row) = prev.as_ref()
            && prev_row.content_sha256 == entry.content_sha256
            && prev_row.l1_source != "auto"
            && !prev_row.l1_card.trim().is_empty()
            && !entry.is_short()
        {
            entry.l1_card = prev_row.l1_card.clone();
            entry.l1_source = WorldEntryL1Source::parse_str(&prev_row.l1_source);
            entry.l1_content_sha256 = prev_row.l1_content_sha256.clone();
        }
        edge_plan.record_preserved_change(prev.as_ref(), &entry);
        upsert_world_entry_row_in_tx(tx, &entry)?;
        if key_set.insert(entry.entry_key.clone()) {
            key_order.push(entry.entry_key.clone());
        }
        let reloaded = read_world_entry_by_key(tx, book_name, &entry.entry_key)?.unwrap_or(entry);
        saved.push(reloaded);
    }

    let next_revision =
        next_monotonic_revision_in_tx(tx, WORLD_BOOKS_REVISION_WATERMARK_KEY, current_revision)?;
    let count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM world_entries WHERE book_name = ?1",
            [book_name],
            |r| r.get(0),
        )
        .map_err(|e| map_sqlite_error("Count world_entries after raw upsert", e))?;
    let order_json = serde_json::to_string(&key_order)
        .map_err(|e| DomainError::InternalError(format!("Serialize entry_key_order_json: {e}")))?;
    tx.execute(
        "UPDATE world_books
         SET book_meta_raw = ?1, entry_key_order_json = ?2, entry_count = ?3, revision = ?4, updated_at_ms = ?5
         WHERE name = ?6",
        params![
            meta.book_meta_raw,
            order_json,
            count,
            next_revision,
            updated_at_ms,
            book_name
        ],
    )
    .map_err(|e| map_sqlite_error("Update world_books after raw entry upsert", e))?;

    apply_book_edge_update_plan_in_tx(tx, book_name, edge_plan, updated_at_ms)?;

    Ok((saved, next_revision))
}

/// Atomically deletes target entry UIDs inside an active SQLite write transaction, validating
/// `expected_revision`, optionally pruning matching entries from `book_meta_raw["originalData"]["entries"]`,
/// updating `entry_key_order_json`/`entry_count`/monotonic `revision`, and rebuilding derived edges.
pub fn delete_entries_with_revision_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    uids: &[i64],
    updated_at_ms: i64,
    expected_revision: Option<i64>,
    sync_original_data: bool,
) -> Result<(usize, i64), DomainError> {
    let existing_meta = read_world_book_meta(tx, book_name)?;
    let current_revision = existing_meta.as_ref().map(|m| m.revision).unwrap_or(0);
    if let Some(expected) = expected_revision
        && expected != current_revision
    {
        return Err(DomainError::Conflict(format!(
            "World book `{book_name}` revision conflict: expected revision {expected}, current revision {current_revision}"
        )));
    }
    let Some(meta) = existing_meta else {
        return Ok((0, 0));
    };
    if uids.is_empty() {
        return Ok((0, current_revision));
    }

    let mut removed = 0usize;
    let mut removed_keys = HashSet::<String>::new();
    for uid in uids {
        let keys: Vec<String> = query_vec(
            tx,
            "SELECT entry_key FROM world_entries WHERE book_name = ?1 AND uid = ?2",
            params![book_name, uid],
            |r| r.get(0),
            [
                "Prepare lookup deleted world_entry key",
                "Query deleted world_entry key",
                "Read deleted world_entry key",
            ],
        )?;
        for key in keys {
            removed_keys.insert(key);
        }
        removed += tx
            .execute(
                "DELETE FROM world_entries WHERE book_name = ?1 AND uid = ?2",
                params![book_name, uid],
            )
            .map_err(|e| map_sqlite_error("Delete world_entry by uid", e))?;
    }

    let updated_book_meta_raw = if sync_original_data {
        delete_book_meta_original_data_entries(&meta.book_meta_raw, &removed_keys, uids)?
    } else {
        None
    };

    let mut next_revision = current_revision;
    if removed > 0 || updated_book_meta_raw.is_some() {
        next_revision = next_monotonic_revision_in_tx(
            tx,
            WORLD_BOOKS_REVISION_WATERMARK_KEY,
            current_revision,
        )?;
        let next_order: Vec<String> = meta
            .entry_key_order
            .into_iter()
            .filter(|k| !removed_keys.contains(k))
            .collect();
        let order_json = serde_json::to_string(&next_order)
            .map_err(|e| DomainError::InternalError(format!("Serialize entry_key_order: {e}")))?;
        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM world_entries WHERE book_name = ?1",
                [book_name],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Count remaining world_entries", e))?;
        let next_meta_raw = updated_book_meta_raw.unwrap_or(meta.book_meta_raw);
        tx.execute(
            "UPDATE world_books
             SET book_meta_raw = ?1, entry_key_order_json = ?2, entry_count = ?3, revision = ?4, updated_at_ms = ?5
             WHERE name = ?6",
            params![
                next_meta_raw,
                order_json,
                count,
                next_revision,
                updated_at_ms,
                book_name
            ],
        )
        .map_err(|e| map_sqlite_error("Update world_books after delete_entries", e))?;
        rebuild_book_world_edges_in_tx(tx, book_name, updated_at_ms)?;
    }

    Ok((removed, next_revision))
}

/// Atomically replaces all entries in `book_name` inside a single SQLite write transaction.
/// Enforces `CreateOnly` / `ReplaceOnly` / `Upsert` INSIDE the same write transaction so
/// concurrent creates or replacements can never race.
pub fn replace_book_entries_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    entries: Vec<WorldEntry>,
    mode: WorldBookReplaceMode,
    updated_at_ms: i64,
) -> Result<Vec<WorldEntry>, DomainError> {
    replace_book_entries_with_revision_in_tx(tx, book_name, entries, mode, updated_at_ms, None)
        .map(|(saved, _)| saved)
}

/// Same as [`replace_book_entries_in_tx`] with optional optimistic locking (`expected_revision`)
/// enforced atomically inside the active SQLite write transaction. Returns `(saved_entries, new_revision)`.
pub fn replace_book_entries_with_revision_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    entries: Vec<WorldEntry>,
    mode: WorldBookReplaceMode,
    updated_at_ms: i64,
    expected_revision: Option<i64>,
) -> Result<(Vec<WorldEntry>, i64), DomainError> {
    let mut prepared = Vec::with_capacity(entries.len());
    let mut key_order = Vec::with_capacity(entries.len());
    let mut seen_uids = HashSet::with_capacity(entries.len());
    let mut seen_keys = HashSet::with_capacity(entries.len());

    for mut entry in entries {
        entry.book_name = book_name.to_owned();
        if entry.entry_key.trim().is_empty() {
            entry.entry_key = entry.uid.to_string();
        }
        if !seen_uids.insert(entry.uid) {
            return Err(DomainError::InvalidData(format!(
                "Duplicate worldbook entry uid {} in book `{book_name}`",
                entry.uid
            )));
        }
        if !seen_keys.insert(entry.entry_key.clone()) {
            return Err(DomainError::InvalidData(format!(
                "Duplicate worldbook entry_key `{}` in book `{book_name}`",
                entry.entry_key
            )));
        }
        entry.updated_at_ms = updated_at_ms;
        refresh_entry_derived_fields(&mut entry, true);
        sync_entry_fields_into_extra_raw(&mut entry)?;
        key_order.push(entry.entry_key.clone());
        prepared.push(entry);
    }

    let existing_meta = read_world_book_meta(tx, book_name)?;
    let current_revision = existing_meta.as_ref().map(|m| m.revision).unwrap_or(0);
    match (mode, existing_meta.is_some()) {
        (WorldBookReplaceMode::CreateOnly, true) => {
            return Err(DomainError::Conflict(format!(
                "Worldbook `{book_name}` already exists"
            )));
        }
        (WorldBookReplaceMode::ReplaceOnly, false) => {
            return Err(DomainError::NotFound(format!(
                "Worldbook `{book_name}` not found"
            )));
        }
        _ => {}
    }
    if let Some(expected) = expected_revision
        && expected != current_revision
    {
        return Err(DomainError::Conflict(format!(
            "World book `{book_name}` revision conflict: expected revision {expected}, current revision {current_revision}"
        )));
    }
    if existing_meta.is_none() {
        tx.execute(
            "INSERT INTO world_books
                (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
             VALUES (?1, ?2, '{}', '[]', 0, 0, ?3)",
            params![book_name, book_name, updated_at_ms],
        )
        .map_err(|e| map_sqlite_error("Create world_books row for atomic replace", e))?;
    }

    tx.execute(
        "DELETE FROM world_entries WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Clear world_entries for atomic replace", e))?;

    let mut saved = Vec::with_capacity(prepared.len());
    for entry in prepared {
        upsert_world_entry_row_in_tx(tx, &entry)?;
        let reloaded = read_world_entry_by_uid(tx, book_name, entry.uid)?.unwrap_or(entry);
        saved.push(reloaded);
    }

    rebuild_book_world_edges_in_tx(tx, book_name, updated_at_ms)?;

    let next_revision =
        next_monotonic_revision_in_tx(tx, WORLD_BOOKS_REVISION_WATERMARK_KEY, current_revision)?;
    let order_json = serde_json::to_string(&key_order)
        .map_err(|e| DomainError::InternalError(format!("Serialize entry_key_order_json: {e}")))?;
    tx.execute(
        "UPDATE world_books
         SET entry_key_order_json = ?1, entry_count = ?2, revision = ?3, updated_at_ms = ?4
         WHERE name = ?5",
        params![
            order_json,
            saved.len() as i64,
            next_revision,
            updated_at_ms,
            book_name
        ],
    )
    .map_err(|e| map_sqlite_error("Update world_books after atomic replace", e))?;

    Ok((saved, next_revision))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::SqliteLibrary;

    #[test]
    fn prune_orphan_world_edges_removes_disabled_source_and_target_endpoints() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        library
            .with_tx(|tx| {
                let mut a = WorldEntry::new_default("BookA", 1, 100);
                a.keys = vec!["alpha".to_string()];
                a.content = "Mentions beta_key.".to_string();
                let mut b = WorldEntry::new_default("BookA", 2, 100);
                b.keys = vec!["beta_key".to_string()];
                b.content = "Mentions gamma_key.".to_string();
                let mut c = WorldEntry::new_default("BookA", 3, 100);
                c.keys = vec!["gamma_key".to_string()];
                c.content = "End.".to_string();
                upsert_single_entries_in_tx(tx, "BookA", vec![a, b, c], 100)?;

                // Disable entry 2 directly via SQL without rebuilding, then verify prune removes
                // BOTH incoming (1 -> 2) and outgoing (2 -> 3) edges touching disabled entry 2.
                tx.execute(
                    "UPDATE world_entries SET disabled = 1 WHERE book_name = 'BookA' AND uid = 2",
                    [],
                )
                .map_err(|e| map_sqlite_error("disable entry 2", e))?;

                let pruned = prune_orphan_world_edges_for_book_in_tx(tx, "BookA")?;
                assert_eq!(pruned, 2);

                let remaining: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_edges WHERE source_book = 'BookA'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count world_edges", e))?;
                assert_eq!(remaining, 0);
                Ok(())
            })
            .expect("prune disabled endpoints");
    }

    #[test]
    fn rebuild_book_world_edges_noops_when_world_edges_table_absent() {
        let mut conn = Connection::open_in_memory().expect("in-memory sqlite");
        let tx = conn.transaction().expect("begin tx");
        assert_eq!(
            rebuild_book_world_edges_in_tx(&tx, "LegacyBook", 100).expect("noop pre-v8"),
            0
        );
        assert_eq!(
            prune_orphan_world_edges_for_book_in_tx(&tx, "LegacyBook").expect("noop pre-v8"),
            0
        );
    }

    #[test]
    fn c2_r1_07_original_data_formats_stay_consistent_across_edit_delete_reread_full_save_and_export()
     {
        use serde_json::json;
        use tt_domain::models::world_info::codec::world_info_to_character_book;

        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        let cases: Vec<(&str, Value, Value, bool)> = vec![
            (
                "ObjMapBook",
                json!({
                    "17": { "uid": 17, "content": "v1-17", "enabled": true },
                    "18": { "uid": 18, "content": "v1-18", "enabled": true }
                }),
                json!({ "uid": 17, "content": "v2-17", "enabled": false }),
                false,
            ),
            (
                "ArrNumUidBook",
                json!([
                    { "uid": 17, "content": "v1-17", "enabled": true },
                    { "uid": 18, "content": "v1-18", "enabled": true }
                ]),
                json!({ "uid": 17, "content": "v2-17", "enabled": false }),
                true,
            ),
            (
                "ArrStrUidBook",
                json!([
                    { "uid": "17", "content": "v1-17", "enabled": true },
                    { "uid": "18", "content": "v1-18", "enabled": true }
                ]),
                json!({ "uid": "17", "content": "v2-17", "enabled": false }),
                true,
            ),
            (
                "ArrNumIdBook",
                json!([
                    { "id": 17, "content": "v1-17", "enabled": true },
                    { "id": 18, "content": "v1-18", "enabled": true }
                ]),
                json!({ "id": 17, "content": "v2-17", "enabled": false }),
                true,
            ),
            (
                "ArrStrIdBook",
                json!([
                    { "id": "17", "content": "v1-17", "enabled": true },
                    { "id": "18", "content": "v1-18", "enabled": true }
                ]),
                json!({ "id": "17", "content": "v2-17", "enabled": false }),
                true,
            ),
            (
                "ObjAliasKeyBook",
                json!({
                    "alias_17": { "uid": 17, "content": "v1-17", "enabled": true },
                    "alias_18": { "uid": 18, "content": "v1-18", "enabled": true }
                }),
                json!({ "uid": 17, "content": "v2-17", "enabled": false }),
                false,
            ),
        ];

        for (book_name, initial_orig_entries, patched_orig_17, is_array) in cases {
            let initial_doc = json!({
                "entries": {
                    "17": { "uid": 17, "key": ["alpha"], "content": "v1-17", "disable": false },
                    "18": { "uid": 18, "key": ["beta"], "content": "v1-18", "disable": false }
                },
                "originalData": {
                    "name": book_name,
                    "extensions": { "origin": "test" },
                    "entries": initial_orig_entries
                }
            });
            let initial_bytes = serde_json::to_vec(&initial_doc).expect("serialize initial");

            // 1. Seed initial book in SQLite.
            let rev1 = library
                .with_tx(|tx| {
                    let (_, rev) = upsert_world_book_from_json_with_revision_in_tx(
                        tx,
                        book_name,
                        &initial_bytes,
                        100,
                        Some(0),
                    )?;
                    Ok(rev)
                })
                .expect("seed book");

            // 2. Incremental upsert of entry 17 + originalData patch.
            let rev2 = library
                .with_tx(|tx| {
                    let mut patch = BTreeMap::new();
                    patch.insert("17".to_owned(), patched_orig_17.clone());
                    let (_, rev) = upsert_raw_entries_with_revision_in_tx(
                        tx,
                        book_name,
                        vec![RawWorldEntryInput {
                            entry_key: "17".to_owned(),
                            raw_entry: json!({
                                "uid": 17,
                                "key": ["alpha"],
                                "content": "v2-17",
                                "disable": true
                            }),
                        }],
                        Some(patch),
                        200,
                        Some(rev1),
                    )?;
                    Ok(rev)
                })
                .expect("incremental upsert");

            // 3. Re-read reconstructed JSON from SQLite and verify BOTH `entries` and `originalData.entries`.
            let after_edit_bytes = library
                .with_tx(|conn| reconstruct_world_book_json_from_conn(conn, book_name))
                .expect("reconstruct after edit")
                .expect("book exists");
            let after_edit: Value =
                serde_json::from_slice(&after_edit_bytes).expect("parse reconstructed");
            assert_eq!(after_edit["entries"]["17"]["content"], "v2-17");
            assert_eq!(after_edit["entries"]["17"]["disable"], true);
            assert_eq!(after_edit["entries"]["18"]["content"], "v1-18");

            let orig_entries = &after_edit["originalData"]["entries"];
            if is_array {
                let arr = orig_entries
                    .as_array()
                    .expect("originalData array preserved");
                assert_eq!(
                    arr.len(),
                    2,
                    "{book_name}: array count unchanged after edit"
                );
                assert_eq!(arr[0]["content"], "v2-17", "{book_name}: entry 17 updated");
                assert_eq!(arr[0]["enabled"], false, "{book_name}: enabled updated");
                assert_eq!(
                    arr[1]["content"], "v1-18",
                    "{book_name}: entry 18 untouched"
                );
            } else {
                let obj = orig_entries
                    .as_object()
                    .expect("originalData object preserved");
                assert_eq!(
                    obj.len(),
                    2,
                    "{book_name}: object key count unchanged after edit"
                );
                let key_17 = if book_name == "ObjAliasKeyBook" {
                    "alias_17"
                } else {
                    "17"
                };
                assert_eq!(
                    obj[key_17]["content"], "v2-17",
                    "{book_name}: entry 17 updated"
                );
                assert_eq!(
                    obj[key_17]["enabled"], false,
                    "{book_name}: enabled updated"
                );
            }

            // 4. Full-save roundtrip and export consistency check.
            let rev3 = library
                .with_tx(|tx| {
                    let (_, rev) = upsert_world_book_from_json_with_revision_in_tx(
                        tx,
                        book_name,
                        &after_edit_bytes,
                        250,
                        Some(rev2),
                    )?;
                    Ok(rev)
                })
                .expect("full save roundtrip");
            let exported_after_edit =
                world_info_to_character_book(book_name, &after_edit).expect("export after edit");
            let exported_entries = exported_after_edit["entries"]
                .as_array()
                .expect("exported entries array");
            assert_eq!(exported_entries.len(), 2);
            assert!(
                exported_entries
                    .iter()
                    .any(|e| e["id"] == 17 && e["content"] == "v2-17" && e["enabled"] == false),
                "{book_name}: export reflects edited entry 17"
            );

            // 5. Incremental delete of entry 17 with `sync_original_data = true`.
            library
                .with_tx(|tx| {
                    let (deleted, _) = delete_entries_with_revision_in_tx(
                        tx,
                        book_name,
                        &[17],
                        300,
                        Some(rev3),
                        true,
                    )?;
                    assert_eq!(deleted, 1, "{book_name}: deleted 1 row");
                    Ok(())
                })
                .expect("delete entry 17");

            // 6. Re-read and export after delete: entry 17 must be absent in both `entries` and `originalData.entries`.
            let after_delete_bytes = library
                .with_tx(|conn| reconstruct_world_book_json_from_conn(conn, book_name))
                .expect("reconstruct after delete")
                .expect("book exists");
            let after_delete: Value =
                serde_json::from_slice(&after_delete_bytes).expect("parse reconstructed delete");
            assert!(after_delete["entries"].get("17").is_none());
            assert_eq!(after_delete["entries"]["18"]["content"], "v1-18");

            let orig_after_del = &after_delete["originalData"]["entries"];
            if is_array {
                let arr = orig_after_del
                    .as_array()
                    .expect("originalData array preserved after delete");
                assert_eq!(arr.len(), 1, "{book_name}: only entry 18 remains");
                assert_eq!(arr[0]["content"], "v1-18");
            } else {
                let obj = orig_after_del
                    .as_object()
                    .expect("originalData object preserved after delete");
                assert_eq!(obj.len(), 1, "{book_name}: only entry 18 remains");
                let key_18 = if book_name == "ObjAliasKeyBook" {
                    "alias_18"
                } else {
                    "18"
                };
                assert_eq!(obj[key_18]["content"], "v1-18");
            }

            let exported_after_del =
                world_info_to_character_book(book_name, &after_delete).expect("export after del");
            let exported_del_entries = exported_after_del["entries"]
                .as_array()
                .expect("exported entries after delete");
            assert_eq!(exported_del_entries.len(), 1);
            assert_eq!(exported_del_entries[0]["id"], 18);
            assert_eq!(exported_del_entries[0]["content"], "v1-18");
        }

        // 7. Book without `originalData` stays cleanly without `originalData` across edit & delete.
        let no_orig_doc = json!({
            "entries": {
                "17": { "uid": 17, "key": ["k"], "content": "plain-17", "disable": false },
                "18": { "uid": 18, "key": ["m"], "content": "plain-18", "disable": false }
            }
        });
        let rev1 = library
            .with_tx(|tx| {
                let (_, rev) = upsert_world_book_from_json_with_revision_in_tx(
                    tx,
                    "NoOrigBook",
                    &serde_json::to_vec(&no_orig_doc).expect("serialize"),
                    100,
                    Some(0),
                )?;
                Ok(rev)
            })
            .expect("seed no-orig");
        let rev2 = library
            .with_tx(|tx| {
                let (_, rev) = upsert_raw_entries_with_revision_in_tx(
                    tx,
                    "NoOrigBook",
                    vec![RawWorldEntryInput {
                        entry_key: "17".to_owned(),
                        raw_entry: json!({ "uid": 17, "key": ["k"], "content": "plain-17-v2", "disable": false }),
                    }],
                    None,
                    200,
                    Some(rev1),
                )?;
                Ok(rev)
            })
            .expect("upsert no-orig");
        library
            .with_tx(|tx| {
                delete_entries_with_revision_in_tx(tx, "NoOrigBook", &[17], 300, Some(rev2), true)?;
                Ok(())
            })
            .expect("delete no-orig");
        let no_orig_after: Value = serde_json::from_slice(
            &library
                .with_tx(|conn| reconstruct_world_book_json_from_conn(conn, "NoOrigBook"))
                .expect("reconstruct no-orig")
                .expect("exists"),
        )
        .expect("parse");
        assert!(no_orig_after.get("originalData").is_none());
        assert!(no_orig_after["entries"].get("17").is_none());
        assert_eq!(no_orig_after["entries"]["18"]["content"], "plain-18");
    }

    #[test]
    fn incremental_world_edge_updates_stay_exact_across_metadata_content_and_topology_edits() {
        use serde_json::json;

        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        let read_stored_edges =
            |tx: &Transaction<'_>| -> Result<Vec<(i64, i64, String)>, DomainError> {
                query_vec(
                    tx,
                    "SELECT source_uid, target_uid, edge_kind
                 FROM world_edges
                 WHERE source_book = 'EdgeBook'
                 ORDER BY source_uid ASC, target_uid ASC, edge_kind ASC",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    ["prep", "query", "read"],
                )
            };
        let expected_edges =
            |tx: &Transaction<'_>| -> Result<Vec<(i64, i64, String)>, DomainError> {
                let entries = read_world_entries_for_book(tx, "EdgeBook")?;
                let mut edges: Vec<(i64, i64, String)> = build_book_graph_edges(&entries)
                    .into_iter()
                    .map(|e| (e.source_uid, e.target_uid, e.edge_kind))
                    .collect();
                edges.sort();
                Ok(edges)
            };

        // 1. Seed initial book with shared_key, same_group, and mentions edges.
        let rev1 = library
            .with_tx(|tx| {
                let mut e1 = WorldEntry::new_default("EdgeBook", 1, 100);
                e1.keys = vec!["shared".to_owned(), "alpha".to_owned()];
                e1.inclusion_group = "grp".to_owned();
                e1.content = "Talks about beta_key.".to_owned();

                let mut e2 = WorldEntry::new_default("EdgeBook", 2, 100);
                e2.keys = vec!["shared".to_owned(), "beta_key".to_owned()];
                e2.inclusion_group = "grp".to_owned();
                e2.content = "Plain body.".to_owned();

                let mut e3 = WorldEntry::new_default("EdgeBook", 3, 100);
                e3.keys = vec!["gamma_key".to_owned()];
                e3.content = "Plain body.".to_owned();

                let (_, rev) = upsert_single_entries_with_revision_in_tx(
                    tx,
                    "EdgeBook",
                    vec![e1, e2, e3],
                    100,
                    Some(0),
                )?;
                assert_eq!(read_stored_edges(tx)?, expected_edges(tx)?);
                Ok(rev)
            })
            .expect("seed EdgeBook");

        // 2. Non-graph metadata edit (comment only): skips rebuild and keeps exact edges.
        let rev2 = library
            .with_tx(|tx| {
                let (_, rev) = upsert_raw_entries_with_revision_in_tx(
                    tx,
                    "EdgeBook",
                    vec![RawWorldEntryInput {
                        entry_key: "1".to_owned(),
                        raw_entry: json!({
                            "uid": 1,
                            "comment": "Renamed Title Only",
                            "key": ["shared", "alpha"],
                            "group": "grp",
                            "content": "Talks about beta_key.",
                            "disable": false
                        }),
                    }],
                    None,
                    200,
                    Some(rev1),
                )?;
                assert_eq!(read_stored_edges(tx)?, expected_edges(tx)?);
                Ok(rev)
            })
            .expect("title-only upsert");

        // 3. Content-only edit: removes stale mention (1 -> 2), adds new mention (1 -> 3),
        //    preserves shared_key and same_group edges identically to full rebuild.
        let rev3 = library
            .with_tx(|tx| {
                let (_, rev) = upsert_raw_entries_with_revision_in_tx(
                    tx,
                    "EdgeBook",
                    vec![RawWorldEntryInput {
                        entry_key: "1".to_owned(),
                        raw_entry: json!({
                            "uid": 1,
                            "comment": "Renamed Title Only",
                            "key": ["shared", "alpha"],
                            "group": "grp",
                            "content": "Now references gamma_key instead.",
                            "disable": false
                        }),
                    }],
                    None,
                    300,
                    Some(rev2),
                )?;
                let stored = read_stored_edges(tx)?;
                assert_eq!(stored, expected_edges(tx)?);
                assert!(stored.iter().any(|e| *e == (1, 3, "mentions".to_owned())));
                assert!(!stored.iter().any(|e| *e == (1, 2, "mentions".to_owned())));
                assert!(stored.iter().any(|e| *e == (1, 2, "shared_key".to_owned())));
                assert!(stored.iter().any(|e| *e == (1, 2, "same_group".to_owned())));
                Ok(rev)
            })
            .expect("content-only upsert");

        // 4. Topology edit (disabling entry 3): escalates to full rebuild and prunes 1 -> 3.
        library
            .with_tx(|tx| {
                let (_, _rev) = upsert_raw_entries_with_revision_in_tx(
                    tx,
                    "EdgeBook",
                    vec![RawWorldEntryInput {
                        entry_key: "3".to_owned(),
                        raw_entry: json!({
                            "uid": 3,
                            "key": ["gamma_key"],
                            "content": "Plain body.",
                            "disable": true
                        }),
                    }],
                    None,
                    400,
                    Some(rev3),
                )?;
                let stored = read_stored_edges(tx)?;
                assert_eq!(stored, expected_edges(tx)?);
                assert!(!stored.iter().any(|e| e.1 == 3));
                Ok(())
            })
            .expect("topology edit upsert");
    }

    #[test]
    fn duplicate_uid_content_edits_preserve_sibling_mentions_and_match_full_graph() {
        use serde_json::json;

        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        let read_stored_edges =
            |tx: &Transaction<'_>| -> Result<Vec<(i64, i64, String)>, DomainError> {
                query_vec(
                    tx,
                    "SELECT source_uid, target_uid, edge_kind
                     FROM world_edges
                     WHERE source_book = 'DupUidBook'
                     ORDER BY source_uid ASC, target_uid ASC, edge_kind ASC",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    ["prep", "query", "read"],
                )
            };
        let expected_edges =
            |tx: &Transaction<'_>| -> Result<Vec<(i64, i64, String)>, DomainError> {
                let entries = read_world_entries_for_book(tx, "DupUidBook")?;
                let mut edges: Vec<(i64, i64, String)> = build_book_graph_edges(&entries)
                    .into_iter()
                    .map(|e| (e.source_uid, e.target_uid, e.edge_kind))
                    .collect();
                edges.sort();
                Ok(edges)
            };

        let rev1 = library
            .with_tx(|tx| {
                let mut a = WorldEntry::new_default("DupUidBook", 1, 100);
                a.entry_key = "dup_a".to_owned();
                a.keys = vec!["alpha".to_owned()];
                a.content = "Mentions target_two.".to_owned();

                let mut b = WorldEntry::new_default("DupUidBook", 1, 100);
                b.entry_key = "dup_b".to_owned();
                b.keys = vec!["beta".to_owned()];
                b.content = "Mentions target_three.".to_owned();

                let mut t2 = WorldEntry::new_default("DupUidBook", 2, 100);
                t2.keys = vec!["target_two".to_owned()];
                let mut t3 = WorldEntry::new_default("DupUidBook", 3, 100);
                t3.keys = vec!["target_three".to_owned()];
                let mut t4 = WorldEntry::new_default("DupUidBook", 4, 100);
                t4.keys = vec!["target_four".to_owned()];

                let (_, rev) = upsert_single_entries_with_revision_in_tx(
                    tx,
                    "DupUidBook",
                    vec![a, b, t2, t3, t4],
                    100,
                    Some(0),
                )?;
                assert_eq!(read_stored_edges(tx)?, expected_edges(tx)?);
                Ok(rev)
            })
            .expect("seed duplicate uid book");

        // 1. Edit only `dup_a`'s content: sibling `dup_b`'s mention (1 -> 3) must survive.
        let rev2 = library
            .with_tx(|tx| {
                let (_, rev) = upsert_raw_entries_with_revision_in_tx(
                    tx,
                    "DupUidBook",
                    vec![RawWorldEntryInput {
                        entry_key: "dup_a".to_owned(),
                        raw_entry: json!({
                            "uid": 1,
                            "key": ["alpha"],
                            "content": "Now mentions target_four.",
                            "disable": false
                        }),
                    }],
                    None,
                    200,
                    Some(rev1),
                )?;
                let stored = read_stored_edges(tx)?;
                assert_eq!(stored, expected_edges(tx)?);
                assert!(stored.iter().any(|e| *e == (1, 3, "mentions".to_owned())));
                assert!(stored.iter().any(|e| *e == (1, 4, "mentions".to_owned())));
                assert!(!stored.iter().any(|e| *e == (1, 2, "mentions".to_owned())));
                Ok(rev)
            })
            .expect("single sibling content edit");

        // 2. Edit both `dup_a` and `dup_b` in the same batch: neither entry's mentions may be lost.
        library
            .with_tx(|tx| {
                let (_, _rev) = upsert_raw_entries_with_revision_in_tx(
                    tx,
                    "DupUidBook",
                    vec![
                        RawWorldEntryInput {
                            entry_key: "dup_a".to_owned(),
                            raw_entry: json!({
                                "uid": 1,
                                "key": ["alpha"],
                                "content": "Back to target_two.",
                                "disable": false
                            }),
                        },
                        RawWorldEntryInput {
                            entry_key: "dup_b".to_owned(),
                            raw_entry: json!({
                                "uid": 1,
                                "key": ["beta"],
                                "content": "Also mentions target_four.",
                                "disable": false
                            }),
                        },
                    ],
                    None,
                    300,
                    Some(rev2),
                )?;
                let stored = read_stored_edges(tx)?;
                assert_eq!(stored, expected_edges(tx)?);
                assert!(stored.iter().any(|e| *e == (1, 2, "mentions".to_owned())));
                assert!(stored.iter().any(|e| *e == (1, 4, "mentions".to_owned())));
                assert!(!stored.iter().any(|e| *e == (1, 3, "mentions".to_owned())));
                Ok(())
            })
            .expect("batch duplicate uid content edit");
    }

    #[test]
    fn entry_header_projection_skips_heavy_columns_and_get_entries_by_keys_batches_via_index() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        // Header SQL projection must NEVER select heavy text/JSON body columns.
        for forbidden in ["content,", "l0_line", "l1_card", "extra_raw_json"] {
            assert!(
                !WORLD_ENTRY_HEADER_SELECT_COLUMNS.contains(forbidden),
                "WORLD_ENTRY_HEADER_SELECT_COLUMNS must not reference `{forbidden}`"
            );
        }

        // Seed > SQLITE_IN_BATCH_SIZE entries to exercise multi-chunk IN batching.
        let total = (SQLITE_IN_BATCH_SIZE + 12) as i64;
        library
            .with_tx(|tx| {
                let mut entries = Vec::with_capacity(total as usize);
                for uid in 0..total {
                    let mut entry = WorldEntry::new_default("BigBook", uid, 1000);
                    entry.comment = format!("Entry #{uid}");
                    entry.content = format!("Body payload for #{uid}");
                    entries.push(entry);
                }
                upsert_single_entries_in_tx(tx, "BigBook", entries, 1000)?;
                Ok(())
            })
            .expect("seed BigBook");

        library
            .with_read(|conn| {
                let headers = list_entry_headers_for_books_conn(conn, &["BigBook".to_string()])?;
                assert_eq!(headers.len(), total as usize);
                assert_eq!(headers[0].uid, 0);
                assert_eq!(headers[headers.len() - 1].uid, total - 1);

                // Query across batch boundary (> 500 keys).
                let all_keys: Vec<(String, i64)> =
                    (0..total).map(|uid| ("BigBook".to_string(), uid)).collect();
                let fetched = get_entries_by_keys_conn(conn, &all_keys)?;
                assert_eq!(fetched.len(), total as usize);
                assert_eq!(fetched[0].content, "Body payload for #0");
                assert_eq!(
                    fetched[fetched.len() - 1].content,
                    format!("Body payload for #{}", total - 1)
                );

                // EXPLAIN QUERY PLAN must use `idx_world_entries_book_uid`.
                let explain_sql = format!(
                    "EXPLAIN QUERY PLAN
                     SELECT {WORLD_ENTRY_SELECT_COLUMNS}
                     FROM world_entries
                     WHERE book_name = ?1 AND uid IN (?2, ?3)
                     ORDER BY id ASC"
                );
                let mut stmt = conn
                    .prepare(&explain_sql)
                    .map_err(|e| map_sqlite_error("prepare explain", e))?;
                let plan_lines: Vec<String> = stmt
                    .query_map(params!["BigBook", 0_i64, 1_i64], |r| r.get::<_, String>(3))
                    .map_err(|e| map_sqlite_error("query explain", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("read explain", e))?;
                assert!(
                    plan_lines
                        .iter()
                        .any(|d| d.contains("idx_world_entries_book_uid")),
                    "get_entries_by_keys must use idx_world_entries_book_uid, got: {plan_lines:?}"
                );
                Ok(())
            })
            .expect("verify header projection and batched key lookup");
    }
}
