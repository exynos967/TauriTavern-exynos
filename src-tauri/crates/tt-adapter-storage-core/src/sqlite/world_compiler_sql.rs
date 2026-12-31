//! Single-truth SQL helpers for derived World Compiler IR tables:
//! `world_ir_entries`, `world_ir_units`, `world_ir_units_fts`, `world_ir_triples`,
//! and `world_ir_book_manifests`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use rusqlite::types::ValueRef;
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params, params_from_iter,
};
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::compiler::{
    CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
    CompilerSourceMode, EntryAudience, EntrySemanticRole, TripleViewKind, UnitKind,
};
use tt_domain::text_search::normalize_search_query;
use tt_ports::repositories::world_compiler_repository::{
    BookIrFreshnessSummary, BookManifestUpdate, CompiledUnitFtsHit,
};

use super::{map_sqlite_error, query_optional, query_vec};

const MAX_FTS_QUERY_FRAGMENTS: usize = 32;
const SQLITE_IN_BATCH_SIZE: usize = 500;

pub const WORLD_IR_ENTRY_SELECT_COLUMNS: &str = "
    book_name, uid, content_sha256, input_fingerprint, ir_version, role_kind, audience,
    compiler_mode, core_card, disambiguation_hints_json,
    guarded_external_predicate, requires_runtime_eval, compiled_at_ms
";

pub const WORLD_IR_UNIT_SELECT_COLUMNS: &str = "
    unit_id, book_name, uid, content_sha256, unit_kind, facet, domain_slot,
    exclusive_group, title, compact_text, activation_condition,
    termination_condition, trigger_intents_json, byte_start, byte_end,
    token_count, requires_runtime_eval
";

pub const WORLD_IR_TRIPLE_SELECT_COLUMNS: &str = "
    book_name, uid, subject, predicate, object, view_kind, unit_id, weight
";

pub const WORLD_IR_MANIFEST_SELECT_COLUMNS: &str = "
    book_name, book_revision, book_role, domain_summary, skill_slots_json,
    entity_count, compiled_entry_count, updated_at_ms
";

pub fn decode_compiled_entry_row(row: &Row<'_>) -> rusqlite::Result<CompiledEntryRecord> {
    let ir_version_raw: i64 = row.get(4)?;
    let role_raw: String = row.get(5)?;
    let audience_raw: String = row.get(6)?;
    let mode_raw: String = row.get(7)?;
    let hints_json: String = row.get(9)?;

    Ok(CompiledEntryRecord {
        book_name: row.get(0)?,
        uid: row.get(1)?,
        content_sha256: row.get(2)?,
        input_fingerprint: row.get(3)?,
        ir_version: u32::try_from(ir_version_raw.max(0)).unwrap_or(u32::MAX),
        role_kind: EntrySemanticRole::parse_str(&role_raw),
        audience: EntryAudience::parse_str(&audience_raw),
        compiler_mode: CompilerSourceMode::parse_str(&mode_raw),
        core_card: row.get(8)?,
        disambiguation_hints: serde_json::from_str(&hints_json).unwrap_or_default(),
        guarded_external_predicate: row.get(10)?,
        requires_runtime_eval: row.get::<_, i64>(11)? != 0,
        compiled_at_ms: row.get(12)?,
    })
}

pub fn decode_compiled_unit_row(row: &Row<'_>) -> rusqlite::Result<CompiledUnit> {
    let unit_kind_raw: String = row.get(4)?;
    let intents_json: String = row.get(12)?;
    let byte_start_raw: i64 = row.get(13)?;
    let byte_end_raw: i64 = row.get(14)?;
    let token_count_raw: i64 = row.get(15)?;

    Ok(CompiledUnit {
        unit_id: row.get(0)?,
        book_name: row.get(1)?,
        uid: row.get(2)?,
        content_sha256: row.get(3)?,
        unit_kind: UnitKind::parse_str(&unit_kind_raw),
        facet: row.get(5)?,
        domain_slot: row.get(6)?,
        exclusive_group: row.get(7)?,
        title: row.get(8)?,
        compact_text: row.get(9)?,
        activation_condition: row.get(10)?,
        termination_condition: row.get(11)?,
        trigger_intents: serde_json::from_str(&intents_json).unwrap_or_default(),
        byte_start: usize::try_from(byte_start_raw.max(0)).unwrap_or(0),
        byte_end: usize::try_from(byte_end_raw.max(0)).unwrap_or(0),
        token_count: usize::try_from(token_count_raw.max(0)).unwrap_or(0),
        requires_runtime_eval: row.get::<_, i64>(16)? != 0,
    })
}

pub fn decode_compiled_triple_row(row: &Row<'_>) -> rusqlite::Result<CompiledTriple> {
    let view_kind_raw: String = row.get(5)?;
    let weight_raw: f64 = row.get(7)?;

    Ok(CompiledTriple {
        book_name: row.get(0)?,
        uid: row.get(1)?,
        subject: row.get(2)?,
        predicate: row.get(3)?,
        object: row.get(4)?,
        view_kind: TripleViewKind::parse_str(&view_kind_raw),
        unit_id: row.get(6)?,
        weight: weight_raw as f32,
    })
}

pub fn decode_compiled_book_manifest_row(row: &Row<'_>) -> rusqlite::Result<CompiledBookManifest> {
    let skill_slots_json: String = row.get(4)?;
    let entity_count_raw: i64 = row.get(5)?;
    let compiled_entry_count_raw: i64 = row.get(6)?;

    Ok(CompiledBookManifest {
        book_name: row.get(0)?,
        book_revision: row.get(1)?,
        book_role: row.get(2)?,
        domain_summary: row.get(3)?,
        skill_slots: serde_json::from_str(&skill_slots_json).unwrap_or_default(),
        entity_count: usize::try_from(entity_count_raw.max(0)).unwrap_or(0),
        compiled_entry_count: usize::try_from(compiled_entry_count_raw.max(0)).unwrap_or(0),
        updated_at_ms: row.get(7)?,
    })
}

fn unique_sorted_book_names(book_names: &[String]) -> BTreeSet<&str> {
    book_names
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect()
}

fn build_trigger_intents_text(trigger_intents: &[String]) -> String {
    trigger_intents
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn usize_to_sqlite_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn group_keys_by_book(keys: &[(String, i64)]) -> BTreeMap<&str, Vec<i64>> {
    let mut grouped = BTreeMap::<&str, BTreeSet<i64>>::new();
    for (book_name, uid) in keys {
        if !book_name.is_empty() {
            grouped.entry(book_name.as_str()).or_default().insert(*uid);
        }
    }
    grouped
        .into_iter()
        .map(|(book_name, uid_set)| (book_name, uid_set.into_iter().collect()))
        .collect()
}

fn build_book_uids_params<'a>(
    book_name: &'a str,
    uids: &[i64],
    trailing_limit: Option<i64>,
) -> Vec<ValueRef<'a>> {
    let mut bound =
        Vec::<ValueRef<'a>>::with_capacity(1 + uids.len() + usize::from(trailing_limit.is_some()));
    bound.push(ValueRef::Text(book_name.as_bytes()));
    for &uid in uids {
        bound.push(ValueRef::Integer(uid));
    }
    if let Some(limit) = trailing_limit {
        bound.push(ValueRef::Integer(limit));
    }
    bound
}

/// Computes per-book compiled entry counts and `(min, max)` `ir_version` bounds directly from
/// covering index `idx_world_ir_entries_book_ver`.
pub fn check_books_ir_summary_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<BookIrFreshnessSummary>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT book_name, COUNT(*), COALESCE(MIN(ir_version), 0), COALESCE(MAX(ir_version), 0)
             FROM world_ir_entries
             WHERE book_name = ?1
             GROUP BY book_name",
        )
        .map_err(|error| map_sqlite_error("Prepare check world_ir_entries summary", error))?;
    let mut results = Vec::with_capacity(unique_books.len());
    for book_name in unique_books {
        if let Some(summary) = stmt
            .query_row([book_name], |row| {
                let count_raw: i64 = row.get(1)?;
                let min_raw: i64 = row.get(2)?;
                let max_raw: i64 = row.get(3)?;
                Ok(BookIrFreshnessSummary {
                    book_name: row.get(0)?,
                    entry_count: usize::try_from(count_raw.max(0)).unwrap_or(0),
                    min_ir_version: u32::try_from(min_raw.max(0)).unwrap_or(u32::MAX),
                    max_ir_version: u32::try_from(max_raw.max(0)).unwrap_or(u32::MAX),
                })
            })
            .optional()
            .map_err(|error| map_sqlite_error("Query check world_ir_entries summary", error))?
        {
            results.push(summary);
        }
    }
    Ok(results)
}

/// Sums compiled unit counts across unique requested books via `idx_world_ir_units_book_uid`.
pub fn count_compiled_units_for_books_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<usize, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(0);
    }
    let mut stmt = conn
        .prepare_cached("SELECT COUNT(*) FROM world_ir_units WHERE book_name = ?1")
        .map_err(|error| map_sqlite_error("Prepare count world_ir_units for books", error))?;
    let mut total = 0usize;
    for book_name in unique_books {
        let count_raw: i64 = stmt
            .query_row([book_name], |row| row.get(0))
            .map_err(|error| map_sqlite_error("Query count world_ir_units for book", error))?;
        total = total.saturating_add(usize::try_from(count_raw.max(0)).unwrap_or(0));
    }
    Ok(total)
}

/// Batch-fetches `CompiledEntryRecord` rows for `(book_name, uid)` keys via `PRIMARY KEY (book_name, uid)`.
pub fn list_compiled_entries_for_keys_conn(
    conn: &Connection,
    keys: &[(String, i64)],
) -> Result<Vec<CompiledEntryRecord>, DomainError> {
    let grouped = group_keys_by_book(keys);
    if grouped.is_empty() {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    for (book_name, uids) in grouped {
        for chunk in uids.chunks(SQLITE_IN_BATCH_SIZE) {
            let placeholders = sql_numbered_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT {WORLD_IR_ENTRY_SELECT_COLUMNS}
                 FROM world_ir_entries
                 WHERE book_name = ?1 AND uid IN ({placeholders})
                 ORDER BY uid ASC"
            );
            let bound = build_book_uids_params(book_name, chunk, None);
            results.extend(query_vec(
                conn,
                &sql,
                params_from_iter(bound),
                decode_compiled_entry_row,
                [
                    "Prepare list world_ir_entries for keys",
                    "Query list world_ir_entries for keys",
                    "Read world_ir_entries for keys row",
                ],
            )?);
        }
    }
    Ok(results)
}

/// Batch-fetches `CompiledUnit` rows for `(book_name, uid)` keys via `idx_world_ir_units_book_uid`.
pub fn list_compiled_units_for_entries_conn(
    conn: &Connection,
    keys: &[(String, i64)],
) -> Result<Vec<CompiledUnit>, DomainError> {
    let grouped = group_keys_by_book(keys);
    if grouped.is_empty() {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    for (book_name, uids) in grouped {
        for chunk in uids.chunks(SQLITE_IN_BATCH_SIZE) {
            let placeholders = sql_numbered_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT {WORLD_IR_UNIT_SELECT_COLUMNS}
                 FROM world_ir_units
                 WHERE book_name = ?1 AND uid IN ({placeholders})
                 ORDER BY uid ASC, id ASC"
            );
            let bound = build_book_uids_params(book_name, chunk, None);
            results.extend(query_vec(
                conn,
                &sql,
                params_from_iter(bound),
                decode_compiled_unit_row,
                [
                    "Prepare list world_ir_units for entries",
                    "Query list world_ir_units for entries",
                    "Read world_ir_units for entries row",
                ],
            )?);
        }
    }
    Ok(results)
}

fn build_units_by_slot_sql(book_placeholders: &str, limit_placeholder: usize) -> String {
    // Unary `+uid` in ORDER BY is SQLite's documented barrier against choosing
    // `idx_world_ir_units_book_uid` merely to avoid a small sort when `LIMIT` is present;
    // it preserves exact numeric `uid ASC` ordering while guaranteeing SQLite probes
    // `idx_world_ir_units_book_domain_slot (book_name=? AND domain_slot=?)`.
    format!(
        "SELECT {WORLD_IR_UNIT_SELECT_COLUMNS}
         FROM world_ir_units
         WHERE book_name IN ({book_placeholders}) AND domain_slot = ?1
         ORDER BY book_name ASC, +uid ASC, id ASC
         LIMIT ?{limit_placeholder}"
    )
}

/// Fetches up to `limit_per_slot` compiled units per unique `domain_slot` across `book_names`
/// via `idx_world_ir_units_book_domain_slot`.
pub fn list_compiled_units_by_slots_conn(
    conn: &Connection,
    book_names: &[String],
    domain_slots: &[&str],
    limit_per_slot: usize,
) -> Result<Vec<CompiledUnit>, DomainError> {
    if book_names.is_empty() || domain_slots.is_empty() || limit_per_slot == 0 {
        return Ok(Vec::new());
    }
    let scoped_books: Vec<&str> = unique_sorted_book_names(book_names).into_iter().collect();
    if scoped_books.is_empty() {
        return Ok(Vec::new());
    }

    let mut unique_slots = Vec::<&str>::new();
    let mut seen_slots = HashSet::<&str>::new();
    for &slot in domain_slots {
        if !slot.is_empty() && seen_slots.insert(slot) {
            unique_slots.push(slot);
        }
    }
    if unique_slots.is_empty() {
        return Ok(Vec::new());
    }

    let mut results = Vec::new();
    for slot in unique_slots {
        let mut remaining = limit_per_slot;
        for chunk in scoped_books.chunks(SQLITE_IN_BATCH_SIZE) {
            if remaining == 0 {
                break;
            }
            let book_placeholders = sql_numbered_placeholders(2, chunk.len());
            let limit_placeholder = 2 + chunk.len();
            let sql = build_units_by_slot_sql(&book_placeholders, limit_placeholder);
            let mut bound = Vec::<ValueRef<'_>>::with_capacity(2 + chunk.len());
            bound.push(ValueRef::Text(slot.as_bytes()));
            for &book in chunk {
                bound.push(ValueRef::Text(book.as_bytes()));
            }
            bound.push(ValueRef::Integer(usize_to_sqlite_i64(remaining)));

            let rows = query_vec(
                conn,
                &sql,
                params_from_iter(bound),
                decode_compiled_unit_row,
                [
                    "Prepare list world_ir_units by slots",
                    "Query list world_ir_units by slots",
                    "Read world_ir_units by slots row",
                ],
            )?;
            remaining = remaining.saturating_sub(rows.len());
            results.extend(rows);
        }
    }
    Ok(results)
}

/// Batch-fetches up to `limit` compiled triples for `(book_name, uid)` keys via
/// `idx_world_ir_triples_book_uid`.
pub fn list_compiled_triples_for_entries_conn(
    conn: &Connection,
    keys: &[(String, i64)],
    limit: usize,
) -> Result<Vec<CompiledTriple>, DomainError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let grouped = group_keys_by_book(keys);
    if grouped.is_empty() {
        return Ok(Vec::new());
    }

    let mut results = Vec::new();
    for (book_name, uids) in grouped {
        if results.len() >= limit {
            break;
        }
        for chunk in uids.chunks(SQLITE_IN_BATCH_SIZE) {
            let remaining = limit.saturating_sub(results.len());
            if remaining == 0 {
                break;
            }
            let placeholders = sql_numbered_placeholders(2, chunk.len());
            let limit_placeholder = 2 + chunk.len();
            let sql = format!(
                "SELECT {WORLD_IR_TRIPLE_SELECT_COLUMNS}
                 FROM world_ir_triples
                 WHERE book_name = ?1 AND uid IN ({placeholders})
                 ORDER BY uid ASC, id ASC
                 LIMIT ?{limit_placeholder}"
            );
            let bound =
                build_book_uids_params(book_name, chunk, Some(usize_to_sqlite_i64(remaining)));
            results.extend(query_vec(
                conn,
                &sql,
                params_from_iter(bound),
                decode_compiled_triple_row,
                [
                    "Prepare list world_ir_triples for entries",
                    "Query list world_ir_triples for entries",
                    "Read world_ir_triples for entries row",
                ],
            )?);
        }
    }
    Ok(results)
}

fn build_entity_triples_union_sql(entity_placeholders: &str, limit_placeholder: usize) -> String {
    format!(
        "SELECT {WORLD_IR_TRIPLE_SELECT_COLUMNS}, id
         FROM world_ir_triples
         WHERE book_name = ?1 AND LOWER(subject) IN ({entity_placeholders})
         UNION
         SELECT {WORLD_IR_TRIPLE_SELECT_COLUMNS}, id
         FROM world_ir_triples
         WHERE book_name = ?1 AND LOWER(object) IN ({entity_placeholders})
         ORDER BY weight DESC, id ASC
         LIMIT ?{limit_placeholder}"
    )
}

/// Fetches up to `limit` deduplicated compiled triples matching any entity in `entities`
/// (case-insensitively on `subject` or `object`) via `idx_world_ir_triples_book_subject_lower`
/// and `idx_world_ir_triples_book_object_lower`, ordered by `weight DESC, id ASC`.
pub fn list_compiled_triples_for_entities_conn(
    conn: &Connection,
    book_names: &[String],
    entities: &[String],
    limit: usize,
) -> Result<Vec<CompiledTriple>, DomainError> {
    if book_names.is_empty() || entities.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }

    let normalized_entities: Vec<String> = entities
        .iter()
        .map(|entity| entity.trim().to_lowercase())
        .filter(|entity| !entity.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if normalized_entities.is_empty() {
        return Ok(Vec::new());
    }

    let limit_i64 = usize_to_sqlite_i64(limit);
    let mut raw_hits = Vec::<(i64, CompiledTriple)>::new();
    for book_name in unique_books {
        for chunk in normalized_entities.chunks(SQLITE_IN_BATCH_SIZE) {
            let entity_placeholders = sql_numbered_placeholders(2, chunk.len());
            let limit_placeholder = 2 + chunk.len();
            let sql = build_entity_triples_union_sql(&entity_placeholders, limit_placeholder);
            let mut bound = Vec::<ValueRef<'_>>::with_capacity(2 + chunk.len());
            bound.push(ValueRef::Text(book_name.as_bytes()));
            for entity in chunk {
                bound.push(ValueRef::Text(entity.as_bytes()));
            }
            bound.push(ValueRef::Integer(limit_i64));

            let rows = query_vec(
                conn,
                &sql,
                params_from_iter(bound),
                |row| Ok((row.get::<_, i64>(8)?, decode_compiled_triple_row(row)?)),
                [
                    "Prepare list world_ir_triples for entities",
                    "Query list world_ir_triples for entities",
                    "Read world_ir_triples for entities row",
                ],
            )?;
            raw_hits.extend(rows);
        }
    }

    raw_hits.sort_by(|a, b| {
        b.1.weight
            .total_cmp(&a.1.weight)
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut seen = HashSet::with_capacity(limit.min(raw_hits.len()));
    let mut results = Vec::with_capacity(limit.min(raw_hits.len()));
    for (_, triple) in raw_hits {
        let dedup_key = (
            triple.book_name.clone(),
            triple.uid,
            triple.unit_id.clone(),
            triple.subject.clone(),
            triple.predicate.clone(),
            triple.object.clone(),
            triple.view_kind.as_str(),
        );
        if seen.insert(dedup_key) {
            results.push(triple);
            if results.len() >= limit {
                break;
            }
        }
    }
    Ok(results)
}

pub fn list_compiled_entries_for_books_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<CompiledEntryRecord>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {WORLD_IR_ENTRY_SELECT_COLUMNS}
         FROM world_ir_entries
         WHERE book_name = ?1
         ORDER BY uid ASC"
    );
    let mut results = Vec::new();
    for book_name in unique_books {
        results.extend(query_vec(
            conn,
            &sql,
            [book_name],
            decode_compiled_entry_row,
            [
                "Prepare list world_ir_entries",
                "Query list world_ir_entries",
                "Read world_ir_entries row",
            ],
        )?);
    }
    Ok(results)
}

pub fn list_compiled_units_for_books_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<CompiledUnit>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {WORLD_IR_UNIT_SELECT_COLUMNS}
         FROM world_ir_units
         WHERE book_name = ?1
         ORDER BY uid ASC, id ASC"
    );
    let mut results = Vec::new();
    for book_name in unique_books {
        results.extend(query_vec(
            conn,
            &sql,
            [book_name],
            decode_compiled_unit_row,
            [
                "Prepare list world_ir_units",
                "Query list world_ir_units",
                "Read world_ir_units row",
            ],
        )?);
    }
    Ok(results)
}

pub fn get_compiled_unit_conn(
    conn: &Connection,
    unit_id: &str,
) -> Result<Option<CompiledUnit>, DomainError> {
    if unit_id.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "SELECT {WORLD_IR_UNIT_SELECT_COLUMNS}
         FROM world_ir_units
         WHERE unit_id = ?1
         LIMIT 1"
    );
    query_optional(
        conn,
        &sql,
        [unit_id],
        decode_compiled_unit_row,
        "Read world_ir_units by unit_id",
    )
}

pub fn list_compiled_triples_for_books_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<CompiledTriple>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {WORLD_IR_TRIPLE_SELECT_COLUMNS}
         FROM world_ir_triples
         WHERE book_name = ?1
         ORDER BY uid ASC, id ASC"
    );
    let mut results = Vec::new();
    for book_name in unique_books {
        results.extend(query_vec(
            conn,
            &sql,
            [book_name],
            decode_compiled_triple_row,
            [
                "Prepare list world_ir_triples",
                "Query list world_ir_triples",
                "Read world_ir_triples row",
            ],
        )?);
    }
    Ok(results)
}

pub fn list_book_manifests_for_books_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<CompiledBookManifest>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {WORLD_IR_MANIFEST_SELECT_COLUMNS}
         FROM world_ir_book_manifests
         WHERE book_name = ?1
         LIMIT 1"
    );
    let mut results = Vec::new();
    for book_name in unique_books {
        if let Some(manifest) = query_optional(
            conn,
            &sql,
            [book_name],
            decode_compiled_book_manifest_row,
            "Read world_ir_book_manifests row",
        )? {
            results.push(manifest);
        }
    }
    Ok(results)
}

/// Atomically upserts one `CompiledEntryBundle` inside an active SQLite write transaction.
///
/// Prior `world_ir_units` and `world_ir_triples` rows for `(bundle.entry.book_name, bundle.entry.uid)`
/// are deleted before inserting replacements so FTS5 triggers stay consistent and no orphaned rows remain.
pub fn upsert_compiled_entry_bundle_in_tx(
    tx: &Transaction<'_>,
    bundle: &CompiledEntryBundle,
) -> Result<(), DomainError> {
    let entry = &bundle.entry;
    if entry.book_name.trim().is_empty() {
        return Err(DomainError::InvalidData(
            "CompiledEntryRecord.book_name must not be empty".to_string(),
        ));
    }

    for unit in &bundle.units {
        if unit.unit_id.trim().is_empty() {
            return Err(DomainError::InvalidData(format!(
                "CompiledUnit.unit_id must not be empty for {}#{}",
                entry.book_name, entry.uid
            )));
        }
        if unit.book_name != entry.book_name || unit.uid != entry.uid {
            return Err(DomainError::InvalidData(format!(
                "CompiledUnit `{}` owner ({}#{}) does not match bundle entry ({}#{})",
                unit.unit_id, unit.book_name, unit.uid, entry.book_name, entry.uid
            )));
        }
    }

    for triple in &bundle.triples {
        if triple.book_name != entry.book_name || triple.uid != entry.uid {
            return Err(DomainError::InvalidData(format!(
                "CompiledTriple owner ({}#{}) does not match bundle entry ({}#{})",
                triple.book_name, triple.uid, entry.book_name, entry.uid
            )));
        }
        if !triple.weight.is_finite() {
            return Err(DomainError::InvalidData(format!(
                "CompiledTriple weight must be finite for {}#{}, got {}",
                entry.book_name, entry.uid, triple.weight
            )));
        }
    }

    let hints_json = serde_json::to_string(&entry.disambiguation_hints).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to serialize disambiguation_hints for {}#{}: {error}",
            entry.book_name, entry.uid
        ))
    })?;

    tx.execute(
        "INSERT INTO world_ir_entries (
            book_name, uid, content_sha256, input_fingerprint, ir_version, role_kind, audience,
            compiler_mode, core_card, disambiguation_hints_json,
            guarded_external_predicate, requires_runtime_eval, compiled_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(book_name, uid) DO UPDATE SET
            content_sha256 = excluded.content_sha256,
            input_fingerprint = excluded.input_fingerprint,
            ir_version = excluded.ir_version,
            role_kind = excluded.role_kind,
            audience = excluded.audience,
            compiler_mode = excluded.compiler_mode,
            core_card = excluded.core_card,
            disambiguation_hints_json = excluded.disambiguation_hints_json,
            guarded_external_predicate = excluded.guarded_external_predicate,
            requires_runtime_eval = excluded.requires_runtime_eval,
            compiled_at_ms = excluded.compiled_at_ms",
        params![
            entry.book_name,
            entry.uid,
            entry.content_sha256,
            entry.input_fingerprint,
            i64::from(entry.ir_version),
            entry.role_kind.as_str(),
            entry.audience.as_str(),
            entry.compiler_mode.as_str(),
            entry.core_card,
            hints_json,
            entry.guarded_external_predicate,
            i64::from(entry.requires_runtime_eval),
            entry.compiled_at_ms,
        ],
    )
    .map_err(|error| map_sqlite_error("Upsert world_ir_entries row", error))?;

    // Clear prior units & triples inside the same transaction so FTS5 AD triggers fire
    // before replacement rows are inserted and zero orphaned rows survive.
    tx.execute(
        "DELETE FROM world_ir_units WHERE book_name = ?1 AND uid = ?2",
        params![entry.book_name, entry.uid],
    )
    .map_err(|error| map_sqlite_error("Delete prior world_ir_units for entry", error))?;

    tx.execute(
        "DELETE FROM world_ir_triples WHERE book_name = ?1 AND uid = ?2",
        params![entry.book_name, entry.uid],
    )
    .map_err(|error| map_sqlite_error("Delete prior world_ir_triples for entry", error))?;

    if !bundle.units.is_empty() {
        let mut insert_unit = tx
            .prepare_cached(
                "INSERT INTO world_ir_units (
                    unit_id, book_name, uid, content_sha256, unit_kind, facet, domain_slot,
                    exclusive_group, title, compact_text, activation_condition,
                    termination_condition, trigger_intents_json, trigger_intents_text,
                    byte_start, byte_end, token_count, requires_runtime_eval
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18
                 )",
            )
            .map_err(|error| map_sqlite_error("Prepare insert world_ir_units", error))?;

        for unit in &bundle.units {
            let intents_json = serde_json::to_string(&unit.trigger_intents).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to serialize trigger_intents for unit `{}`: {error}",
                    unit.unit_id
                ))
            })?;
            let intents_text = build_trigger_intents_text(&unit.trigger_intents);
            insert_unit
                .execute(params![
                    unit.unit_id,
                    unit.book_name,
                    unit.uid,
                    unit.content_sha256,
                    unit.unit_kind.as_str(),
                    unit.facet,
                    unit.domain_slot,
                    unit.exclusive_group,
                    unit.title,
                    unit.compact_text,
                    unit.activation_condition,
                    unit.termination_condition,
                    intents_json,
                    intents_text,
                    usize_to_sqlite_i64(unit.byte_start),
                    usize_to_sqlite_i64(unit.byte_end),
                    usize_to_sqlite_i64(unit.token_count),
                    i64::from(unit.requires_runtime_eval),
                ])
                .map_err(|error| map_sqlite_error("Insert world_ir_units row", error))?;
        }
    }

    if !bundle.triples.is_empty() {
        let mut insert_triple = tx
            .prepare_cached(
                "INSERT INTO world_ir_triples (
                    book_name, uid, subject, predicate, object, view_kind, unit_id, weight
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(|error| map_sqlite_error("Prepare insert world_ir_triples", error))?;

        for triple in &bundle.triples {
            insert_triple
                .execute(params![
                    triple.book_name,
                    triple.uid,
                    triple.subject,
                    triple.predicate,
                    triple.object,
                    triple.view_kind.as_str(),
                    triple.unit_id,
                    f64::from(triple.weight),
                ])
                .map_err(|error| map_sqlite_error("Insert world_ir_triples row", error))?;
        }
    }

    Ok(())
}

pub fn upsert_book_manifest_in_tx(
    tx: &Transaction<'_>,
    manifest: &CompiledBookManifest,
) -> Result<(), DomainError> {
    if manifest.book_name.trim().is_empty() {
        return Err(DomainError::InvalidData(
            "CompiledBookManifest.book_name must not be empty".to_string(),
        ));
    }

    let skill_slots_json = serde_json::to_string(&manifest.skill_slots).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to serialize skill_slots for book `{}`: {error}",
            manifest.book_name
        ))
    })?;

    tx.execute(
        "INSERT INTO world_ir_book_manifests (
            book_name, book_revision, book_role, domain_summary, skill_slots_json,
            entity_count, compiled_entry_count, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(book_name) DO UPDATE SET
            book_revision = excluded.book_revision,
            book_role = excluded.book_role,
            domain_summary = excluded.domain_summary,
            skill_slots_json = excluded.skill_slots_json,
            entity_count = excluded.entity_count,
            compiled_entry_count = excluded.compiled_entry_count,
            updated_at_ms = excluded.updated_at_ms",
        params![
            manifest.book_name,
            manifest.book_revision,
            manifest.book_role,
            manifest.domain_summary,
            skill_slots_json,
            usize_to_sqlite_i64(manifest.entity_count),
            usize_to_sqlite_i64(manifest.compiled_entry_count),
            manifest.updated_at_ms,
        ],
    )
    .map_err(|error| map_sqlite_error("Upsert world_ir_book_manifests row", error))?;

    Ok(())
}

pub fn upsert_compiled_book_bundles_in_tx(
    tx: &Transaction<'_>,
    bundles: &[CompiledEntryBundle],
    manifest: Option<&CompiledBookManifest>,
) -> Result<(), DomainError> {
    for bundle in bundles {
        upsert_compiled_entry_bundle_in_tx(tx, bundle)?;
    }
    if let Some(manifest) = manifest {
        upsert_book_manifest_in_tx(tx, manifest)?;
    }
    Ok(())
}

/// Removes compiled IR rows for `book_name` whose `(uid, content_sha256)` pair is no longer
/// present in `live_entries`, cleaning up `world_ir_entries`, `world_ir_units` (and FTS5),
/// and `world_ir_triples` atomically. Returns the number of pruned `world_ir_entries` rows.
pub fn prune_stale_book_ir_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    live_entries: &[(i64, String)],
) -> Result<usize, DomainError> {
    if book_name.is_empty() {
        return Ok(0);
    }

    let live_set: HashSet<(i64, &str)> = live_entries
        .iter()
        .map(|(uid, sha)| (*uid, sha.as_str()))
        .collect();

    let existing: Vec<(i64, String)> = query_vec(
        tx,
        "SELECT uid, content_sha256 FROM world_ir_entries WHERE book_name = ?1",
        [book_name],
        |row| Ok((row.get(0)?, row.get(1)?)),
        [
            "Prepare read world_ir_entries for prune",
            "Query read world_ir_entries for prune",
            "Read world_ir_entries row for prune",
        ],
    )?;

    let stale_uids: Vec<i64> = existing
        .into_iter()
        .filter_map(|(uid, sha)| (!live_set.contains(&(uid, sha.as_str()))).then_some(uid))
        .collect();

    if !stale_uids.is_empty() {
        let mut del_triples = tx
            .prepare_cached("DELETE FROM world_ir_triples WHERE book_name = ?1 AND uid = ?2")
            .map_err(|error| map_sqlite_error("Prepare prune world_ir_triples", error))?;
        let mut del_units = tx
            .prepare_cached("DELETE FROM world_ir_units WHERE book_name = ?1 AND uid = ?2")
            .map_err(|error| map_sqlite_error("Prepare prune world_ir_units", error))?;
        let mut del_entries = tx
            .prepare_cached("DELETE FROM world_ir_entries WHERE book_name = ?1 AND uid = ?2")
            .map_err(|error| map_sqlite_error("Prepare prune world_ir_entries", error))?;

        for uid in &stale_uids {
            del_triples
                .execute(params![book_name, uid])
                .map_err(|error| map_sqlite_error("Prune world_ir_triples row", error))?;
            del_units
                .execute(params![book_name, uid])
                .map_err(|error| map_sqlite_error("Prune world_ir_units row", error))?;
            del_entries
                .execute(params![book_name, uid])
                .map_err(|error| map_sqlite_error("Prune world_ir_entries row", error))?;
        }
    }

    // Sweep any orphaned units or triples for this book lacking a parent compiled entry row.
    tx.execute(
        "DELETE FROM world_ir_units
         WHERE book_name = ?1
           AND NOT EXISTS (
               SELECT 1 FROM world_ir_entries e
               WHERE e.book_name = world_ir_units.book_name
                 AND e.uid = world_ir_units.uid
           )",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Prune orphan world_ir_units", error))?;

    tx.execute(
        "DELETE FROM world_ir_triples
         WHERE book_name = ?1
           AND NOT EXISTS (
               SELECT 1 FROM world_ir_entries e
               WHERE e.book_name = world_ir_triples.book_name
                 AND e.uid = world_ir_triples.uid
           )",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Prune orphan world_ir_triples", error))?;

    Ok(stale_uids.len())
}

/// Atomically verifies the live `world_books.revision` against `expected_book_revision` across
/// all `Option<i64>` transitions (including `None` asserting book absence), prunes stale IR rows
/// for `book_name` not in `live_entries`, upserts newly compiled `bundles`, and applies `manifest`
/// inside the caller's active SQLite write transaction.
///
/// Returns the number of pruned stale `world_ir_entries` rows. Any validation failure,
/// revision conflict, or SQLite error aborts the operation so the caller's transaction rolls back
/// cleanly with zero partial IR mutation.
pub fn publish_compiled_book_snapshot_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    expected_book_revision: Option<i64>,
    live_entries: &[(i64, String)],
    bundles: &[CompiledEntryBundle],
    manifest: &BookManifestUpdate,
) -> Result<usize, DomainError> {
    if book_name.trim().is_empty() {
        return Err(DomainError::InvalidData(
            "publish_compiled_book_snapshot book_name must not be empty".to_string(),
        ));
    }

    for bundle in bundles {
        if bundle.entry.book_name != book_name {
            return Err(DomainError::InvalidData(format!(
                "CompiledEntryBundle owner (`{}`#{}) does not match target book `{book_name}`",
                bundle.entry.book_name, bundle.entry.uid
            )));
        }
    }

    if let BookManifestUpdate::Upsert(book_manifest) = manifest
        && book_manifest.book_name != book_name
    {
        return Err(DomainError::InvalidData(format!(
            "CompiledBookManifest book_name (`{}`) does not match target book `{book_name}`",
            book_manifest.book_name
        )));
    }

    let actual_rev: Option<i64> = tx
        .query_row(
            "SELECT revision FROM world_books WHERE name = ?1",
            [book_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| map_sqlite_error("Read world_books revision for IR publish", error))?;

    match (expected_book_revision, actual_rev) {
        (None, None) => {}
        (None, Some(actual)) => {
            return Err(DomainError::Conflict(format!(
                "world book '{book_name}' was created concurrently (expected absent, found revision {actual})"
            )));
        }
        (Some(expected), None) => {
            return Err(DomainError::Conflict(format!(
                "world book '{book_name}' was deleted concurrently (expected revision {expected})"
            )));
        }
        (Some(expected), Some(actual)) if expected != actual => {
            return Err(DomainError::Conflict(format!(
                "world book '{book_name}' revision changed ({expected} -> {actual}) before IR publish"
            )));
        }
        (Some(_), Some(_)) => {}
    }

    let pruned = prune_stale_book_ir_in_tx(tx, book_name, live_entries)?;
    upsert_compiled_book_bundles_in_tx(tx, bundles, None)?;

    match manifest {
        BookManifestUpdate::Upsert(book_manifest) => {
            upsert_book_manifest_in_tx(tx, book_manifest)?;
        }
        BookManifestUpdate::Delete => {
            delete_book_manifest_in_tx(tx, book_name)?;
        }
        BookManifestUpdate::Keep => {
            if actual_rev.is_none() {
                // Never leave an orphan manifest behind when the source book does not exist.
                delete_book_manifest_in_tx(tx, book_name)?;
            }
        }
    }

    Ok(pruned)
}

/// Opens a single `IMMEDIATE` write transaction and runs [`publish_compiled_book_snapshot_in_tx`],
/// committing only if revision verification, stale-IR pruning, bundle upserts, and manifest update
/// all succeed.
pub fn publish_compiled_book_snapshot(
    conn: &mut Connection,
    book_name: &str,
    expected_book_revision: Option<i64>,
    live_entries: &[(i64, String)],
    bundles: &[CompiledEntryBundle],
    manifest: &BookManifestUpdate,
) -> Result<usize, DomainError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| map_sqlite_error("Begin publish_compiled_book_snapshot tx", error))?;
    let pruned = publish_compiled_book_snapshot_in_tx(
        &tx,
        book_name,
        expected_book_revision,
        live_entries,
        bundles,
        manifest,
    )?;
    tx.commit()
        .map_err(|error| map_sqlite_error("Commit publish_compiled_book_snapshot tx", error))?;
    Ok(pruned)
}

/// Deletes the derived book manifest row for `book_name`, if present.
pub fn delete_book_manifest_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
) -> Result<(), DomainError> {
    if book_name.is_empty() {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM world_ir_book_manifests WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete world_ir_book_manifests for book", error))?;
    Ok(())
}

/// Deletes all derived IR rows (triples, units + FTS, entries, and manifest) for `book_name`.
pub fn delete_book_ir_in_tx(tx: &Transaction<'_>, book_name: &str) -> Result<(), DomainError> {
    if book_name.is_empty() {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM world_ir_triples WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete world_ir_triples for book", error))?;
    tx.execute(
        "DELETE FROM world_ir_units WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete world_ir_units for book", error))?;
    tx.execute(
        "DELETE FROM world_ir_entries WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete world_ir_entries for book", error))?;
    delete_book_manifest_in_tx(tx, book_name)?;
    Ok(())
}

/// Maps SQLite FTS5 `bm25(...)` values (where more negative = stronger relevance)
/// strictly monotonically into `(0.0, 1.0]` so higher scores always indicate stronger matches.
///
/// - Negative values (`bm25 < 0.0`) map onto `(0.5, 1.0]` via `0.5 + 0.5 * (strength / (1.0 + strength))`.
/// - Non-negative values (`bm25 >= 0.0`) map onto `(0.0, 0.5]` via `0.5 / (1.0 + bm25)`, always
///   strictly below any negative BM25 score.
fn bm25_to_relevance_score(bm25_rank: f64) -> f32 {
    if bm25_rank.is_nan() {
        return 0.5;
    }
    if bm25_rank == f64::NEG_INFINITY {
        return 1.0;
    }
    if bm25_rank == f64::INFINITY {
        return f32::MIN_POSITIVE;
    }
    let score = if bm25_rank < 0.0 {
        let strength = -bm25_rank;
        0.5 + 0.5 * (strength / (1.0 + strength))
    } else {
        0.5 / (1.0 + bm25_rank)
    };
    (score as f32).clamp(f32::MIN_POSITIVE, 1.0)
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

fn build_scoped_unit_count_sql(book_placeholders: &str) -> String {
    format!("SELECT COUNT(*) FROM world_ir_units WHERE book_name IN ({book_placeholders})")
}

/// Computes smooth, strictly positive, corpus-scoped BM25+/Lucene IDF:
/// `ln((N + 1) / (df + 0.5))`, floored at `0.15` for numerical stability when `df ≈ N`.
fn compute_scoped_idf(total_scoped_units: usize, doc_freq: usize) -> f64 {
    let n = total_scoped_units as f64;
    let df = doc_freq.max(1) as f64;
    ((n + 1.0) / (df + 0.5)).ln().max(0.15)
}

fn build_scoped_fts_trigram_sql(book_placeholders: &str) -> String {
    // Compute scoped rowid bounds via covering index `idx_world_ir_units_book_uid` inside the
    // same SQL statement so FTS5 restricts its posting-list scan (`rowid BETWEEN`) atomically and
    // filters `u.book_name IN (...)` in SQL before computing BM25 or marshalling rows to Rust.
    format!(
        "WITH bounds AS (
             SELECT MIN(id) AS min_id, MAX(id) AS max_id
             FROM world_ir_units
             WHERE book_name IN ({book_placeholders})
         )
         SELECT u.id, bm25(world_ir_units_fts, 2.5, 1.5, 1.5, 2.0)
         FROM bounds
         CROSS JOIN world_ir_units_fts
         CROSS JOIN world_ir_units u ON u.id = world_ir_units_fts.rowid
         WHERE bounds.min_id IS NOT NULL
           AND world_ir_units_fts MATCH ?1
           AND world_ir_units_fts.rowid BETWEEN bounds.min_id AND bounds.max_id
           AND u.book_name IN ({book_placeholders})"
    )
}

fn build_scoped_short_instr_sql(book_placeholders: &str) -> String {
    format!(
        "SELECT id,
                (CASE WHEN INSTR(LOWER(title), ?1) > 0 THEN 2.5 ELSE 0.0 END
               + CASE WHEN INSTR(LOWER(trigger_intents_text), ?1) > 0 THEN 2.0 ELSE 0.0 END
               + CASE WHEN INSTR(LOWER(activation_condition), ?1) > 0 THEN 1.5 ELSE 0.0 END
               + CASE WHEN INSTR(LOWER(compact_text), ?1) > 0 THEN 1.5 ELSE 0.0 END) AS field_score
         FROM world_ir_units
         WHERE book_name IN ({book_placeholders})
           AND (INSTR(LOWER(title), ?1) > 0
             OR INSTR(LOWER(compact_text), ?1) > 0
             OR INSTR(LOWER(activation_condition), ?1) > 0
             OR INSTR(LOWER(trigger_intents_text), ?1) > 0)"
    )
}

/// Lexical search across `world_ir_units_fts` (trigram for terms >= 3 chars) and
/// case-insensitive `INSTR(LOWER(...), ...)` fallback (for short 1-2 char terms),
/// scoped strictly to `book_names` inside SQL.
///
/// Multi-term queries prefer full conjunction (AND) hits within `book_names`, and gracefully
/// fall back to scoped corpus IDF-weighted partial matches when no single unit contains every
/// term so rare discriminating clues outrank ubiquitous boilerplate hits.
pub fn search_compiled_units_fts_conn(
    conn: &Connection,
    query: &str,
    book_names: &[String],
    limit: usize,
) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
    if limit == 0 || book_names.is_empty() {
        return Ok(Vec::new());
    }

    let scoped_books: Vec<&str> = unique_sorted_book_names(book_names).into_iter().collect();
    if scoped_books.is_empty() {
        return Ok(Vec::new());
    }

    let normalized = normalize_search_query(query);
    let mut fragments = Vec::<String>::new();
    let mut seen_fragments = HashSet::<String>::new();
    for raw_frag in normalized.split_whitespace() {
        let cleaned = raw_frag.replace('\0', "");
        if cleaned.is_empty() {
            continue;
        }
        if seen_fragments.insert(cleaned.clone()) {
            fragments.push(cleaned);
            if fragments.len() >= MAX_FTS_QUERY_FRAGMENTS {
                break;
            }
        }
    }
    if fragments.is_empty() {
        return Ok(Vec::new());
    }

    let mut total_scoped_units = 0usize;
    for chunk in scoped_books.chunks(SQLITE_IN_BATCH_SIZE) {
        let count_placeholders = sql_numbered_placeholders(1, chunk.len());
        let count_sql = build_scoped_unit_count_sql(&count_placeholders);
        let mut stmt = conn
            .prepare_cached(&count_sql)
            .map_err(|error| map_sqlite_error("Prepare scoped world_ir_units count", error))?;
        let chunk_count: i64 = stmt
            .query_row(params_from_iter(chunk.iter().copied()), |row| row.get(0))
            .map_err(|error| map_sqlite_error("Query scoped world_ir_units count", error))?;
        total_scoped_units =
            total_scoped_units.saturating_add(usize::try_from(chunk_count.max(0)).unwrap_or(0));
    }
    if total_scoped_units == 0 {
        return Ok(Vec::new());
    }

    let has_trigram_frag = fragments.iter().any(|frag| frag.chars().count() >= 3);
    let has_short_frag = fragments.iter().any(|frag| frag.chars().count() < 3);
    let book_chunks: Vec<(&[&str], Option<String>, Option<String>)> = scoped_books
        .chunks(SQLITE_IN_BATCH_SIZE)
        .map(|chunk| {
            let placeholders = sql_numbered_placeholders(2, chunk.len());
            let fts_sql = has_trigram_frag.then(|| build_scoped_fts_trigram_sql(&placeholders));
            let short_sql = has_short_frag.then(|| build_scoped_short_instr_sql(&placeholders));
            (chunk, fts_sql, short_sql)
        })
        .collect();

    let mut idf_score_by_rowid = HashMap::<i64, f64>::new();
    let mut hit_count_by_rowid = HashMap::<i64, usize>::new();
    let mut and_ids: Option<HashSet<i64>> = None;
    let mut total_active_idf = 0.0_f64;
    let mut active_frag_count = 0usize;

    for frag in &fragments {
        let mut frag_hits = HashMap::<i64, f32>::new();

        if frag.chars().count() >= 3 {
            let fts_expr = format!("\"{}\"", frag.replace('"', "\"\""));
            for (chunk, fts_sql, _) in &book_chunks {
                let Some(sql) = fts_sql.as_deref() else {
                    continue;
                };
                let mut stmt = conn.prepare_cached(sql).map_err(|error| {
                    map_sqlite_error("Prepare world_ir_units_fts search", error)
                })?;
                let args = std::iter::once(fts_expr.as_str()).chain(chunk.iter().copied());
                let rows = stmt
                    .query_map(params_from_iter(args), |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
                    })
                    .map_err(|error| map_sqlite_error("Query world_ir_units_fts search", error))?;
                for row in rows {
                    let (id, bm25_rank) = row
                        .map_err(|error| map_sqlite_error("Read world_ir_units_fts row", error))?;
                    // SQLite FTS5 bm25() yields more negative values for stronger matches.
                    let score = bm25_to_relevance_score(bm25_rank);
                    frag_hits.insert(id, score);
                }
            }
        } else {
            // 1-2 character short query (below FTS5 trigram minimum): SQL-scoped INSTR fallback.
            let lower = frag.to_lowercase();
            for (chunk, _, short_sql) in &book_chunks {
                let Some(sql) = short_sql.as_deref() else {
                    continue;
                };
                let mut stmt = conn.prepare_cached(sql).map_err(|error| {
                    map_sqlite_error("Prepare short-query world_ir_units INSTR", error)
                })?;
                let args = std::iter::once(lower.as_str()).chain(chunk.iter().copied());
                let rows = stmt
                    .query_map(params_from_iter(args), |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
                    })
                    .map_err(|error| {
                        map_sqlite_error("Query short-query world_ir_units INSTR", error)
                    })?;
                for row in rows {
                    let (id, field_score) = row.map_err(|error| {
                        map_sqlite_error("Read short-query world_ir_units row", error)
                    })?;
                    let score = ((field_score / 7.5) as f32).clamp(0.1, 1.0);
                    frag_hits.insert(id, score);
                }
            }
        }

        let df = frag_hits.len();
        if df == 0 {
            and_ids = Some(HashSet::new());
            continue;
        }

        let idf = compute_scoped_idf(total_scoped_units, df);
        total_active_idf += idf;
        active_frag_count += 1;

        match &mut and_ids {
            None => {
                and_ids = Some(frag_hits.keys().copied().collect());
            }
            Some(existing) if existing.is_empty() => {}
            Some(existing) => {
                existing.retain(|id| frag_hits.contains_key(id));
            }
        }

        for (id, score) in frag_hits {
            *idf_score_by_rowid.entry(id).or_insert(0.0) += idf * f64::from(score);
            *hit_count_by_rowid.entry(id).or_insert(0) += 1;
        }
    }

    let candidate_ids: Vec<i64> = match and_ids {
        Some(ids) if !ids.is_empty() => ids.into_iter().collect(),
        _ => hit_count_by_rowid.keys().copied().collect(),
    };
    if candidate_ids.is_empty() {
        return Ok(Vec::new());
    }

    // Normalize by the mean active-fragment IDF so single-term queries keep `(0, 1]` scores
    // and k-active-term queries stay bounded in `(0, k]` while preserving exact IDF ratios.
    let avg_idf = (total_active_idf / (active_frag_count.max(1) as f64)).max(f64::MIN_POSITIVE);
    let mut ranked: Vec<(i64, usize, f64, f32)> = candidate_ids
        .into_iter()
        .map(|id| {
            let matched_count = hit_count_by_rowid.get(&id).copied().unwrap_or(1).max(1);
            let raw_idf_score = idf_score_by_rowid.get(&id).copied().unwrap_or(0.0);
            let rank = ((raw_idf_score / avg_idf) as f32).max(f32::MIN_POSITIVE);
            (id, matched_count, raw_idf_score, rank)
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    let select_sql =
        format!("SELECT {WORLD_IR_UNIT_SELECT_COLUMNS} FROM world_ir_units WHERE id = ?1");
    let mut stmt = conn
        .prepare_cached(&select_sql)
        .map_err(|error| map_sqlite_error("Prepare hydrate world_ir_units FTS hit", error))?;

    let mut results = Vec::with_capacity(limit.min(ranked.len()));
    for (rowid, _, _, rank) in ranked.into_iter().take(limit) {
        let unit = stmt
            .query_row([rowid], decode_compiled_unit_row)
            .map_err(|error| map_sqlite_error("Hydrate world_ir_units FTS hit", error))?;
        results.push(CompiledUnitFtsHit { unit, rank });
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};
    use tt_domain::errors::DomainError;
    use tt_domain::models::world_info::compiler::{
        CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple,
        CompiledUnit, CompilerSourceMode, EntryAudience, EntrySemanticRole, TripleViewKind,
        UnitKind, WORLD_IR_VERSION,
    };
    use tt_ports::repositories::world_compiler_repository::BookManifestUpdate;

    use super::{
        SQLITE_IN_BATCH_SIZE, bm25_to_relevance_score, build_entity_triples_union_sql,
        build_scoped_fts_trigram_sql, build_scoped_short_instr_sql, build_scoped_unit_count_sql,
        build_units_by_slot_sql, check_books_ir_summary_conn, compute_scoped_idf,
        count_compiled_units_for_books_conn, list_book_manifests_for_books_conn,
        list_compiled_entries_for_books_conn, list_compiled_entries_for_keys_conn,
        list_compiled_triples_for_books_conn, list_compiled_triples_for_entities_conn,
        list_compiled_triples_for_entries_conn, list_compiled_units_by_slots_conn,
        list_compiled_units_for_books_conn, list_compiled_units_for_entries_conn,
        publish_compiled_book_snapshot, search_compiled_units_fts_conn, sql_numbered_placeholders,
    };
    use crate::sqlite::{SqliteLibrary, library_db_path};
    use tt_ports::repositories::world_compiler_repository::BookIrFreshnessSummary;

    fn make_entry(book: &str, uid: i64, sha: &str) -> CompiledEntryRecord {
        CompiledEntryRecord {
            book_name: book.to_string(),
            uid,
            content_sha256: sha.to_string(),
            input_fingerprint: format!("fp-{book}-{uid}-{sha}"),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: format!("Core card {book}#{uid}"),
            disambiguation_hints: vec!["hint".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
            compiled_at_ms: 1_700_000_000_000 + uid,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_unit(
        book: &str,
        uid: i64,
        sha: &str,
        suffix: &str,
        title: &str,
        compact_text: &str,
        activation_condition: &str,
        trigger_intents: &[&str],
    ) -> CompiledUnit {
        CompiledUnit {
            unit_id: format!("{book}#{uid}#{suffix}"),
            book_name: book.to_string(),
            uid,
            content_sha256: sha.to_string(),
            unit_kind: UnitKind::EntityFacet,
            facet: suffix.to_string(),
            domain_slot: "lore".to_string(),
            exclusive_group: String::new(),
            title: title.to_string(),
            compact_text: compact_text.to_string(),
            activation_condition: activation_condition.to_string(),
            termination_condition: String::new(),
            trigger_intents: trigger_intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: 0,
            byte_end: compact_text.len(),
            token_count: 24,
            requires_runtime_eval: false,
        }
    }

    fn make_triple(book: &str, uid: i64, unit_id: &str) -> CompiledTriple {
        CompiledTriple {
            book_name: book.to_string(),
            uid,
            subject: format!("Subject{uid}"),
            predicate: "rel".to_string(),
            object: format!("Object{uid}"),
            view_kind: TripleViewKind::World,
            unit_id: unit_id.to_string(),
            weight: 0.9,
        }
    }

    fn seed_world_book(conn: &Connection, name: &str, revision: i64) {
        conn.execute(
            "INSERT INTO world_books (
                name, display_name, book_meta_raw, entry_key_order_json,
                entry_count, revision, updated_at_ms
             ) VALUES (?1, ?1, '{}', '[]', 0, ?2, 1000)",
            params![name, revision],
        )
        .expect("seed world_books row");
    }

    #[test]
    fn bm25_to_relevance_score_is_strictly_monotonic_across_sign_boundary() {
        let samples = [-50.0, -10.0, -1.0, -0.5, -0.01, 0.0, 0.01, 0.5, 10.0];
        let scores: Vec<f32> = samples
            .iter()
            .map(|&v| bm25_to_relevance_score(v))
            .collect();

        for score in &scores {
            assert!(
                *score > 0.0 && *score <= 1.0,
                "score out of (0, 1]: {score}"
            );
        }
        for pair in scores.windows(2) {
            assert!(
                pair[0] > pair[1],
                "expected strictly decreasing scores as bm25 increases: {} vs {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn publish_compiled_book_snapshot_commits_atomically_and_rolls_back_on_conflict_or_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        // Initialize full v12 schema via SqliteLibrary, then exercise raw `&mut Connection` helper.
        drop(SqliteLibrary::open(temp.path()).expect("init v12 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 3);

        let initial_b1 = CompiledEntryBundle {
            entry: make_entry("BookA", 1, "sha-1"),
            units: vec![make_unit(
                "BookA",
                1,
                "sha-1",
                "u00:keep",
                "常驻档案",
                "星港轨道防御塔基本参数",
                "",
                &["轨道防御"],
            )],
            triples: vec![make_triple("BookA", 1, "BookA#1#u00:keep")],
        };
        let initial_b2 = CompiledEntryBundle {
            entry: make_entry("BookA", 2, "sha-2-old"),
            units: vec![make_unit(
                "BookA",
                2,
                "sha-2-old",
                "u00:stale",
                "过期档案",
                "旧时代废弃能源管线说明",
                "",
                &["废弃管线"],
            )],
            triples: vec![make_triple("BookA", 2, "BookA#2#u00:stale")],
        };
        let manifest_v3 = CompiledBookManifest {
            book_name: "BookA".to_string(),
            book_revision: 3,
            book_role: "lore".to_string(),
            domain_summary: "v3 summary".to_string(),
            skill_slots: vec!["slot_a".to_string()],
            entity_count: 2,
            compiled_entry_count: 2,
            updated_at_ms: 3000,
        };

        // Initial publish at matching revision 3 succeeds.
        let pruned0 = publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(3),
            &[(1, "sha-1".to_string()), (2, "sha-2-old".to_string())],
            &[initial_b1.clone(), initial_b2],
            &BookManifestUpdate::Upsert(manifest_v3),
        )
        .expect("initial snapshot publish");
        assert_eq!(pruned0, 0);

        // Advance world_books revision to 4 and verify stale revision 3 conflicts and rolls back.
        conn.execute(
            "UPDATE world_books SET revision = 4 WHERE name = 'BookA'",
            [],
        )
        .expect("bump world_books revision");

        let replacement_b3 = CompiledEntryBundle {
            entry: make_entry("BookA", 3, "sha-3"),
            units: vec![make_unit(
                "BookA",
                3,
                "sha-3",
                "u00:new",
                "新条目",
                "新版本量子护盾手册",
                "",
                &["量子护盾"],
            )],
            triples: vec![make_triple("BookA", 3, "BookA#3#u00:new")],
        };
        let manifest_v4 = CompiledBookManifest {
            book_name: "BookA".to_string(),
            book_revision: 4,
            book_role: "lore".to_string(),
            domain_summary: "v4 summary".to_string(),
            skill_slots: vec!["slot_b".to_string()],
            entity_count: 2,
            compiled_entry_count: 2,
            updated_at_ms: 4000,
        };

        let conflict = publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(3),
            &[(1, "sha-1".to_string()), (3, "sha-3".to_string())],
            std::slice::from_ref(&replacement_b3),
            &BookManifestUpdate::Upsert(manifest_v4.clone()),
        )
        .expect_err("stale revision must conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));

        // Prior v3 IR, FTS, and manifest must remain completely untouched after conflict.
        let books = vec!["BookA".to_string()];
        let uids_after_conflict: Vec<i64> = list_compiled_entries_for_books_conn(&conn, &books)
            .unwrap()
            .into_iter()
            .map(|e| e.uid)
            .collect();
        assert_eq!(uids_after_conflict, vec![1, 2]);
        assert_eq!(
            list_book_manifests_for_books_conn(&conn, &books).unwrap()[0].book_revision,
            3
        );
        assert_eq!(
            search_compiled_units_fts_conn(&conn, "废弃能源管线", &books, 5)
                .unwrap()
                .len(),
            1
        );

        // Mid-transaction bundle error must roll back both the prune AND partial upserts!
        let bad_bundle = CompiledEntryBundle {
            entry: make_entry("BookA", 4, "sha-4"),
            units: vec![make_unit(
                "BookA",
                999, // owner uid mismatch
                "sha-4",
                "u00:bad",
                "坏数据",
                "坏数据",
                "",
                &[],
            )],
            triples: Vec::new(),
        };
        let err = publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(4),
            &[(1, "sha-1".to_string()), (3, "sha-3".to_string())],
            &[replacement_b3.clone(), bad_bundle],
            &BookManifestUpdate::Upsert(manifest_v4.clone()),
        )
        .expect_err("invalid bundle must abort single transaction");
        assert!(matches!(err, DomainError::InvalidData(_)));

        // UID 2 was NOT pruned and UID 3 was NOT persisted because everything ran in one tx!
        let uids_after_rollback: Vec<i64> = list_compiled_entries_for_books_conn(&conn, &books)
            .unwrap()
            .into_iter()
            .map(|e| e.uid)
            .collect();
        assert_eq!(uids_after_rollback, vec![1, 2]);
        assert_eq!(
            list_compiled_units_for_books_conn(&conn, &books)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            list_compiled_triples_for_books_conn(&conn, &books)
                .unwrap()
                .len(),
            2
        );

        // Publishing with matching revision 4 and valid bundles atomically prunes uid 2,
        // keeps uid 1, inserts uid 3, and updates the manifest in one transaction.
        let pruned = publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(4),
            &[(1, "sha-1".to_string()), (3, "sha-3".to_string())],
            std::slice::from_ref(&replacement_b3),
            &BookManifestUpdate::Upsert(manifest_v4.clone()),
        )
        .expect("matching revision publish");
        assert_eq!(pruned, 1);

        let uids_final: Vec<i64> = list_compiled_entries_for_books_conn(&conn, &books)
            .unwrap()
            .into_iter()
            .map(|e| e.uid)
            .collect();
        assert_eq!(uids_final, vec![1, 3]);
        assert_eq!(
            list_book_manifests_for_books_conn(&conn, &books).unwrap(),
            vec![manifest_v4.clone()]
        );
        assert!(
            search_compiled_units_fts_conn(&conn, "废弃能源管线", &books, 5)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            search_compiled_units_fts_conn(&conn, "量子护盾", &books, 5)
                .unwrap()
                .len(),
            1
        );

        // BookManifestUpdate::Keep preserves existing manifest while source book is live.
        let pruned_keep = publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(4),
            &[(1, "sha-1".to_string()), (3, "sha-3".to_string())],
            &[],
            &BookManifestUpdate::Keep,
        )
        .expect("publish with Keep on live book");
        assert_eq!(pruned_keep, 0);
        assert_eq!(
            list_book_manifests_for_books_conn(&conn, &books).unwrap(),
            vec![manifest_v4]
        );
    }

    #[test]
    fn publish_compiled_book_snapshot_guards_all_option_revision_transitions_and_deletes_manifest()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v12 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "LiveBook", 2);
        seed_world_book(&conn, "OtherBook", 1);

        let live_bundle = CompiledEntryBundle {
            entry: make_entry("LiveBook", 10, "sha-live"),
            units: vec![make_unit(
                "LiveBook",
                10,
                "sha-live",
                "u00:core",
                "存活档案",
                "星际港口实时航道通告",
                "",
                &["航道通告"],
            )],
            triples: vec![make_triple("LiveBook", 10, "LiveBook#10#u00:core")],
        };
        let live_manifest = CompiledBookManifest {
            book_name: "LiveBook".to_string(),
            book_revision: 2,
            book_role: "lore".to_string(),
            domain_summary: "live summary".to_string(),
            skill_slots: vec!["nav".to_string()],
            entity_count: 1,
            compiled_entry_count: 1,
            updated_at_ms: 2000,
        };
        let other_bundle = CompiledEntryBundle {
            entry: make_entry("OtherBook", 1, "sha-other"),
            units: vec![make_unit(
                "OtherBook",
                1,
                "sha-other",
                "u00:keep",
                "旁路档案",
                "其他书籍数据不受清理影响",
                "",
                &["其他书籍"],
            )],
            triples: vec![make_triple("OtherBook", 1, "OtherBook#1#u00:keep")],
        };
        let other_manifest = CompiledBookManifest {
            book_name: "OtherBook".to_string(),
            book_revision: 1,
            book_role: "lore".to_string(),
            domain_summary: "other summary".to_string(),
            skill_slots: Vec::new(),
            entity_count: 1,
            compiled_entry_count: 1,
            updated_at_ms: 1000,
        };

        publish_compiled_book_snapshot(
            &mut conn,
            "LiveBook",
            Some(2),
            &[(10, "sha-live".to_string())],
            std::slice::from_ref(&live_bundle),
            &BookManifestUpdate::Upsert(live_manifest.clone()),
        )
        .expect("seed LiveBook IR");
        publish_compiled_book_snapshot(
            &mut conn,
            "OtherBook",
            Some(1),
            &[(1, "sha-other".to_string())],
            std::slice::from_ref(&other_bundle),
            &BookManifestUpdate::Upsert(other_manifest.clone()),
        )
        .expect("seed OtherBook IR");

        let live_books = vec!["LiveBook".to_string()];
        let other_books = vec!["OtherBook".to_string()];

        // 1. (None, Some(2)) -> Conflict! Must NOT wipe LiveBook's IR or manifest.
        let created_conflict = publish_compiled_book_snapshot(
            &mut conn,
            "LiveBook",
            None,
            &[],
            &[],
            &BookManifestUpdate::Delete,
        )
        .expect_err("expected_book_revision=None against live book must conflict");
        assert!(matches!(
            &created_conflict,
            DomainError::Conflict(msg) if msg.contains("created concurrently") && msg.contains("revision 2")
        ));
        assert_eq!(
            list_compiled_entries_for_books_conn(&conn, &live_books).unwrap(),
            vec![live_bundle.entry.clone()]
        );
        assert_eq!(
            list_compiled_units_for_books_conn(&conn, &live_books).unwrap(),
            live_bundle.units
        );
        assert_eq!(
            list_compiled_triples_for_books_conn(&conn, &live_books).unwrap(),
            live_bundle.triples
        );
        assert_eq!(
            list_book_manifests_for_books_conn(&conn, &live_books).unwrap(),
            vec![live_manifest.clone()]
        );
        assert_eq!(
            search_compiled_units_fts_conn(&conn, "实时航道通告", &live_books, 5)
                .unwrap()
                .len(),
            1
        );

        // 2. Delete source row from world_books -> (Some(2), None) must return Conflict and roll back.
        conn.execute("DELETE FROM world_books WHERE name = 'LiveBook'", [])
            .expect("delete LiveBook from world_books");
        let deleted_conflict = publish_compiled_book_snapshot(
            &mut conn,
            "LiveBook",
            Some(2),
            &[],
            &[],
            &BookManifestUpdate::Delete,
        )
        .expect_err("expected_book_revision=Some against absent book must conflict");
        assert!(matches!(
            &deleted_conflict,
            DomainError::Conflict(msg) if msg.contains("deleted concurrently") && msg.contains("expected revision 2")
        ));
        assert_eq!(
            list_compiled_entries_for_books_conn(&conn, &live_books)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            list_book_manifests_for_books_conn(&conn, &live_books).unwrap(),
            vec![live_manifest.clone()]
        );

        // 3. (None, None) with BookManifestUpdate::Delete atomically deletes stale entries, units,
        //    FTS rows, triples, AND the stale manifest without affecting OtherBook.
        let pruned = publish_compiled_book_snapshot(
            &mut conn,
            "LiveBook",
            None,
            &[],
            &[],
            &BookManifestUpdate::Delete,
        )
        .expect("cleanup of absent book with BookManifestUpdate::Delete must succeed");
        assert_eq!(pruned, 1);
        assert!(
            list_compiled_entries_for_books_conn(&conn, &live_books)
                .unwrap()
                .is_empty()
        );
        assert!(
            list_compiled_units_for_books_conn(&conn, &live_books)
                .unwrap()
                .is_empty()
        );
        assert!(
            list_compiled_triples_for_books_conn(&conn, &live_books)
                .unwrap()
                .is_empty()
        );
        assert!(
            list_book_manifests_for_books_conn(&conn, &live_books)
                .unwrap()
                .is_empty()
        );
        assert!(
            search_compiled_units_fts_conn(&conn, "实时航道通告", &live_books, 5)
                .unwrap()
                .is_empty()
        );

        // OtherBook remains completely intact.
        assert_eq!(
            list_compiled_entries_for_books_conn(&conn, &other_books).unwrap(),
            vec![other_bundle.entry]
        );
        assert_eq!(
            list_book_manifests_for_books_conn(&conn, &other_books).unwrap(),
            vec![other_manifest]
        );

        // 4. Even with BookManifestUpdate::Keep, an absent source book never leaves an orphan manifest.
        seed_world_book(&conn, "OrphanBook", 1);
        let orphan_manifest = CompiledBookManifest {
            book_name: "OrphanBook".to_string(),
            book_revision: 1,
            book_role: "lore".to_string(),
            domain_summary: "orphan".to_string(),
            skill_slots: Vec::new(),
            entity_count: 0,
            compiled_entry_count: 0,
            updated_at_ms: 1500,
        };
        publish_compiled_book_snapshot(
            &mut conn,
            "OrphanBook",
            Some(1),
            &[],
            &[],
            &BookManifestUpdate::Upsert(orphan_manifest),
        )
        .expect("seed OrphanBook manifest");
        conn.execute("DELETE FROM world_books WHERE name = 'OrphanBook'", [])
            .expect("delete OrphanBook from world_books");

        publish_compiled_book_snapshot(
            &mut conn,
            "OrphanBook",
            None,
            &[],
            &[],
            &BookManifestUpdate::Keep,
        )
        .expect("absent book publish with Keep must still purge orphan manifest");
        assert!(
            list_book_manifests_for_books_conn(&conn, &["OrphanBook".to_string()])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn search_compiled_units_fts_ranks_more_negative_bm25_strictly_ahead_of_weaker_match() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v12 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        // Seed 2 matching units + 5 unrelated filler units so IDF is positive and SQLite FTS5
        // emits distinct negative BM25 values where stronger match is strictly more negative.
        let strong_unit = make_unit(
            "LoreBook",
            1,
            "sha-strong",
            "u00:strong",
            "Hyperdrive Protocol",
            "Hyperdrive core stabilization and hyperdrive ignition checklist.",
            "When activating hyperdrive",
            &["hyperdrive", "hyperdrive jump"],
        );
        let weak_unit = make_unit(
            "LoreBook",
            2,
            "sha-weak",
            "u00:weak",
            "Station Logistics Overview",
            "Cargo manifests, dock worker schedules, cafeteria rations, maintenance bay shifts, \
             atmospheric scrubbers, hull painting guidelines, customs paperwork, passenger luggage \
             routing, and one footnote mentioning hyperdrive licensing.",
            "When reviewing station bureaucracy",
            &["logistics", "customs"],
        );

        let mut bundles = vec![
            CompiledEntryBundle {
                entry: make_entry("LoreBook", 1, "sha-strong"),
                units: vec![strong_unit.clone()],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("LoreBook", 2, "sha-weak"),
                units: vec![weak_unit.clone()],
                triples: Vec::new(),
            },
        ];
        for idx in 3..=7 {
            let sha = format!("sha-filler-{idx}");
            bundles.push(CompiledEntryBundle {
                entry: make_entry("LoreBook", idx, &sha),
                units: vec![make_unit(
                    "LoreBook",
                    idx,
                    &sha,
                    "u00:filler",
                    &format!("Archive Chapter {idx}"),
                    &format!("Unrelated historical record number {idx} about botany and trade."),
                    "Background reading",
                    &["botany", "trade"],
                )],
                triples: Vec::new(),
            });
        }
        let live: Vec<(i64, String)> = bundles
            .iter()
            .map(|b| (b.entry.uid, b.entry.content_sha256.clone()))
            .collect();

        seed_world_book(&conn, "LoreBook", 1);
        publish_compiled_book_snapshot(
            &mut conn,
            "LoreBook",
            Some(1),
            &live,
            &bundles,
            &BookManifestUpdate::Keep,
        )
        .expect("seed BM25 corpus");

        // Confirm raw SQLite BM25 values have `strong_bm25 < weak_bm25 < 0.0`.
        let mut raw_stmt = conn
            .prepare(
                "SELECT u.unit_id, bm25(world_ir_units_fts, 2.5, 1.5, 1.5, 2.0)
                 FROM world_ir_units_fts
                 JOIN world_ir_units u ON u.id = world_ir_units_fts.rowid
                 WHERE world_ir_units_fts MATCH '\"hyperdrive\"'",
            )
            .expect("prepare raw bm25");
        let raw_scores: std::collections::HashMap<String, f64> = raw_stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })
            .expect("query raw bm25")
            .map(|r| r.expect("read raw bm25"))
            .collect();
        let strong_bm25 = raw_scores[&strong_unit.unit_id];
        let weak_bm25 = raw_scores[&weak_unit.unit_id];
        assert!(
            strong_bm25 < weak_bm25 && weak_bm25 < 0.0,
            "expected strong_bm25 ({strong_bm25}) < weak_bm25 ({weak_bm25}) < 0.0"
        );

        let hits =
            search_compiled_units_fts_conn(&conn, "hyperdrive", &["LoreBook".to_string()], 10)
                .expect("fts search");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].unit.unit_id, strong_unit.unit_id);
        assert_eq!(hits[1].unit.unit_id, weak_unit.unit_id);
        assert!(
            hits[0].rank > hits[1].rank,
            "stronger BM25 hit must have strictly higher rank: {} vs {}",
            hits[0].rank,
            hits[1].rank
        );
    }

    #[test]
    fn search_compiled_units_fts_uses_book_index_and_bounded_fts_query_plans() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v12 db"));
        let conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        let placeholders = sql_numbered_placeholders(2, 2);

        let count_placeholders = sql_numbered_placeholders(1, 2);
        let count_plan_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_scoped_unit_count_sql(&count_placeholders)
        );
        let mut count_stmt = conn.prepare(&count_plan_sql).expect("prepare count plan");
        let count_details: Vec<String> = count_stmt
            .query_map(params!["BookA", "BookB"], |row| row.get::<_, String>(3))
            .expect("query count plan")
            .map(|r| r.expect("read count plan"))
            .collect();
        assert!(
            count_details
                .iter()
                .any(|d| d.contains("COVERING INDEX idx_world_ir_units_book_")),
            "scoped unit count query must use covering book index, got: {count_details:?}"
        );
        assert!(
            !count_details
                .iter()
                .any(|d| d.starts_with("SCAN world_ir_units")),
            "scoped unit count query must not full-scan world_ir_units, got: {count_details:?}"
        );

        let short_plan_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_scoped_short_instr_sql(&placeholders)
        );
        let mut short_stmt = conn.prepare(&short_plan_sql).expect("prepare short plan");
        let short_details: Vec<String> = short_stmt
            .query_map(params!["星", "BookA", "BookB"], |row| {
                row.get::<_, String>(3)
            })
            .expect("query short plan")
            .map(|r| r.expect("read short plan"))
            .collect();
        assert!(
            short_details
                .iter()
                .any(|d| d.contains("idx_world_ir_units_book_uid")),
            "short INSTR query must use idx_world_ir_units_book_uid, got: {short_details:?}"
        );
        assert!(
            !short_details
                .iter()
                .any(|d| d.starts_with("SCAN world_ir_units")),
            "short INSTR query must not full-scan world_ir_units, got: {short_details:?}"
        );

        let fts_plan_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_scoped_fts_trigram_sql(&placeholders)
        );
        let mut fts_stmt = conn.prepare(&fts_plan_sql).expect("prepare fts plan");
        let fts_details: Vec<String> = fts_stmt
            .query_map(params!["\"星际跃迁\"", "BookA", "BookB"], |row| {
                row.get::<_, String>(3)
            })
            .expect("query fts plan")
            .map(|r| r.expect("read fts plan"))
            .collect();
        assert!(
            fts_details
                .iter()
                .any(|d| d.contains("idx_world_ir_units_book_uid")),
            "scoped FTS query must compute bounds via idx_world_ir_units_book_uid, got: {fts_details:?}"
        );
        assert!(
            fts_details
                .iter()
                .any(|d| d.contains("world_ir_units_fts VIRTUAL TABLE INDEX") && d.contains("><")),
            "scoped FTS query must push rowid BETWEEN bounds into FTS5, got: {fts_details:?}"
        );
        assert!(
            fts_details
                .iter()
                .any(|d| d.contains("SEARCH u USING INTEGER PRIMARY KEY")),
            "scoped FTS query must keep FTS5 driving with PK lookup on u, got: {fts_details:?}"
        );
    }

    #[test]
    fn search_compiled_units_fts_handles_sql_scoping_mixed_ranking_and_over_batch_books() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v12 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        let special_book = "O'Brien \"Lore\" ?1";
        let other_book = "UnscopedNoise";
        seed_world_book(&conn, special_book, 1);
        seed_world_book(&conn, other_book, 1);

        let u_both = make_unit(
            special_book,
            1,
            "sha-1",
            "u00:both",
            "星港·跃迁",
            "星港量子跃迁枢纽核心协议",
            "进入星港时",
            &["星港", "量子跃迁"],
        );
        let u_one = make_unit(
            special_book,
            2,
            "sha-2",
            "u00:one",
            "星港·补给",
            "星港民用补给港常规说明",
            "采购补给",
            &["星港"],
        );
        let u_noise = make_unit(
            other_book,
            1,
            "sha-n",
            "u00:noise",
            "星港·跃迁",
            "星港量子跃迁枢纽核心协议",
            "进入星港时",
            &["星港", "量子跃迁"],
        );

        publish_compiled_book_snapshot(
            &mut conn,
            special_book,
            Some(1),
            &[(1, "sha-1".to_string()), (2, "sha-2".to_string())],
            &[
                CompiledEntryBundle {
                    entry: make_entry(special_book, 1, "sha-1"),
                    units: vec![u_both.clone()],
                    triples: Vec::new(),
                },
                CompiledEntryBundle {
                    entry: make_entry(special_book, 2, "sha-2"),
                    units: vec![u_one.clone()],
                    triples: Vec::new(),
                },
            ],
            &BookManifestUpdate::Keep,
        )
        .expect("seed special book");
        publish_compiled_book_snapshot(
            &mut conn,
            other_book,
            Some(1),
            &[(1, "sha-n".to_string())],
            &[CompiledEntryBundle {
                entry: make_entry(other_book, 1, "sha-n"),
                units: vec![u_noise],
                triples: Vec::new(),
            }],
            &BookManifestUpdate::Keep,
        )
        .expect("seed noise book");

        // Special-char book name + duplicates + empty string must remain strictly scoped.
        let scoped_books = vec![
            String::new(),
            special_book.to_string(),
            special_book.to_string(),
            "MissingBook".to_string(),
        ];

        // 1. Mixed short (2-char) + trigram (>=3-char) conjunction prefers full AND hit.
        let and_hits = search_compiled_units_fts_conn(&conn, "星港 量子跃迁", &scoped_books, 10)
            .expect("mixed AND search");
        assert_eq!(and_hits.len(), 1);
        assert_eq!(and_hits[0].unit.unit_id, u_both.unit_id);
        assert!(and_hits[0].rank > 1.0 && and_hits[0].rank <= 2.0);

        // 2. Partial fallback keeps (k-1, k] monotonic ranking: 2-term hit strictly ahead of 1-term hit.
        let partial_hits =
            search_compiled_units_fts_conn(&conn, "星港 量子跃迁 不存在词", &scoped_books, 10)
                .expect("partial fallback search");
        assert_eq!(partial_hits.len(), 2);
        assert_eq!(partial_hits[0].unit.unit_id, u_both.unit_id);
        assert_eq!(partial_hits[1].unit.unit_id, u_one.unit_id);
        assert!(partial_hits[0].rank > 1.0 && partial_hits[0].rank <= 2.0);
        assert!(partial_hits[1].rank > 0.0 && partial_hits[1].rank <= 1.0);

        // 3. Book list exceeding SQLITE_IN_BATCH_SIZE chunks cleanly for both short and FTS5 queries.
        let total_books = SQLITE_IN_BATCH_SIZE + 25;
        let last_book = format!("BatchBook_{total_books:04}");
        seed_world_book(&conn, &last_book, 1);
        let u_last = make_unit(
            &last_book,
            1,
            "sha-last",
            "u00:last",
            "末尾分片·星港",
            "跨分片量子跃迁验证记录",
            "",
            &["星港", "量子跃迁"],
        );
        publish_compiled_book_snapshot(
            &mut conn,
            &last_book,
            Some(1),
            &[(1, "sha-last".to_string())],
            &[CompiledEntryBundle {
                entry: make_entry(&last_book, 1, "sha-last"),
                units: vec![u_last.clone()],
                triples: Vec::new(),
            }],
            &BookManifestUpdate::Keep,
        )
        .expect("seed last batch book");

        let mut many_books: Vec<String> = (0..total_books)
            .map(|idx| format!("BatchBook_{idx:04}"))
            .collect();
        many_books.push(special_book.to_string());
        many_books.push(last_book.clone());

        let short_chunked =
            search_compiled_units_fts_conn(&conn, "星港", &many_books, 10).expect("chunked short");
        let short_ids: std::collections::HashSet<&str> = short_chunked
            .iter()
            .map(|hit| hit.unit.unit_id.as_str())
            .collect();
        assert!(short_ids.contains(u_both.unit_id.as_str()));
        assert!(short_ids.contains(u_one.unit_id.as_str()));
        assert!(short_ids.contains(u_last.unit_id.as_str()));
        assert!(!short_ids.contains("UnscopedNoise#1#u00:noise"));

        let fts_chunked = search_compiled_units_fts_conn(&conn, "量子跃迁", &many_books, 10)
            .expect("chunked fts");
        let fts_ids: std::collections::HashSet<&str> = fts_chunked
            .iter()
            .map(|hit| hit.unit.unit_id.as_str())
            .collect();
        assert_eq!(fts_ids.len(), 2);
        assert!(fts_ids.contains(u_both.unit_id.as_str()));
        assert!(fts_ids.contains(u_last.unit_id.as_str()));
    }

    #[test]
    fn fts_partial_ranking_prioritizes_rare_idf_clue_over_ubiquitous_boilerplate() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v12 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        // Verify IDF helper is strictly positive and strictly decreasing as df grows.
        let idf_1 = compute_scoped_idf(12_000, 1);
        let idf_3 = compute_scoped_idf(12_000, 3);
        let idf_400 = compute_scoped_idf(12_000, 400);
        let idf_1500 = compute_scoped_idf(12_000, 1500);
        assert!(idf_1 > idf_3 && idf_3 > idf_400 && idf_400 > idf_1500 && idf_1500 > 0.15);
        assert!(compute_scoped_idf(2, 1) > compute_scoped_idf(2, 2));
        assert!(compute_scoped_idf(2, 2) >= 0.15);

        let book = "明日方舟v0.3";
        seed_world_book(&conn, book, 1);

        let mut bundles = Vec::new();
        for idx in 1..=45_i64 {
            let sha = format!("sha-op-{idx}");
            bundles.push(CompiledEntryBundle {
                entry: make_entry(book, idx, &sha),
                units: vec![make_unit(
                    book,
                    idx,
                    &sha,
                    "u00:profile",
                    &format!("罗德岛干员代号档案{idx}·生日"),
                    &format!(
                        "代号：干员{idx}。所属阵营：罗德岛。生日：5月{}日。日常档案记录。",
                        (idx % 28) + 1
                    ),
                    "提及罗德岛干员代号或生日",
                    &["罗德岛", "生日", "代号"],
                )],
                triples: Vec::new(),
            });
        }

        let rare_unit = make_unit(
            book,
            999,
            "sha-rare-999",
            "u00:clue",
            "特产笔记",
            "她记得家乡最爱的锤子菜，也一直牵挂着远方的弟弟。",
            "聊到家乡菜肴或家人",
            &["锤子菜", "弟弟"],
        );
        bundles.push(CompiledEntryBundle {
            entry: make_entry(book, 999, "sha-rare-999"),
            units: vec![rare_unit.clone()],
            triples: Vec::new(),
        });

        let live: Vec<(i64, String)> = bundles
            .iter()
            .map(|b| (b.entry.uid, b.entry.content_sha256.clone()))
            .collect();
        publish_compiled_book_snapshot(
            &mut conn,
            book,
            Some(1),
            &live,
            &bundles,
            &BookManifestUpdate::Keep,
        )
        .expect("seed Arknights-like IDF corpus");

        let books = vec![book.to_string()];

        // Partial fallback query: 45 boilerplate units match 3 ubiquitous terms
        // (`罗德岛`, `生日`, `代号`), while the target matches 2 rare clues (`锤子菜`, `弟弟`).
        let hits =
            search_compiled_units_fts_conn(&conn, "罗德岛 生日 代号 锤子菜 弟弟", &books, 10)
                .expect("IDF-weighted partial search");
        assert_eq!(hits.len(), 10);
        assert_eq!(
            hits[0].unit.unit_id,
            rare_unit.unit_id,
            "rare IDF target must rank #1 ahead of 45 3-term boilerplate rows, got: {:?}",
            hits.iter()
                .map(|h| (&h.unit.unit_id, h.rank))
                .collect::<Vec<_>>()
        );
        assert!(
            hits[0].rank > hits[1].rank,
            "rare IDF target rank ({}) must strictly exceed boilerplate rank ({})",
            hits[0].rank,
            hits[1].rank
        );

        // Even a single ultra-rare clue (`锤子菜`, df=1) must beat 3 ubiquitous boilerplate terms.
        let single_rare_hits =
            search_compiled_units_fts_conn(&conn, "罗德岛 生日 代号 锤子菜", &books, 10)
                .expect("single rare clue IDF search");
        assert_eq!(single_rare_hits.len(), 10);
        assert_eq!(single_rare_hits[0].unit.unit_id, rare_unit.unit_id);
        assert!(single_rare_hits[0].rank > single_rare_hits[1].rank);

        // Full conjunction remains strictly preferred whenever a unit matches all query terms.
        let full_and_hits = search_compiled_units_fts_conn(&conn, "锤子菜 弟弟", &books, 10)
            .expect("full conjunction search");
        assert_eq!(full_and_hits.len(), 1);
        assert_eq!(full_and_hits[0].unit.unit_id, rare_unit.unit_id);
    }

    #[test]
    fn v13_on_demand_queries_use_indexes_and_roundtrip_v13_fields() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v13 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 1);
        seed_world_book(&conn, "BookB", 1);

        let mut e1 = make_entry("BookA", 1, "sha-a1");
        e1.ir_version = 4;
        e1.input_fingerprint = "fp-custom-a1".to_string();
        e1.requires_runtime_eval = true;
        let mut u1 = make_unit(
            "BookA",
            1,
            "sha-a1",
            "u00:style",
            "文风规则",
            "保持冷峻节奏与感官描写",
            "叙事展开时",
            &["文风", "感官"],
        );
        u1.domain_slot = "prose_style".to_string();
        u1.requires_runtime_eval = true;

        let mut e2 = make_entry("BookA", 2, "sha-a2");
        e2.ir_version = WORLD_IR_VERSION;
        e2.input_fingerprint = "fp-custom-a2".to_string();
        e2.requires_runtime_eval = false;
        let mut u2a = make_unit(
            "BookA",
            2,
            "sha-a2",
            "u00:style",
            "文风补充",
            "限制修辞堆砌",
            "",
            &["修辞"],
        );
        u2a.domain_slot = "prose_style".to_string();
        let mut u2b = make_unit(
            "BookA",
            2,
            "sha-a2",
            "u01:mech",
            "战斗机制",
            "回合制体力消耗规则",
            "",
            &["体力"],
        );
        u2b.domain_slot = "gameplay_mechanics".to_string();

        let t1 = CompiledTriple {
            book_name: "BookA".to_string(),
            uid: 1,
            subject: "Laffey".to_string(),
            predicate: "belongs_to".to_string(),
            object: "EagleUnion".to_string(),
            view_kind: TripleViewKind::World,
            unit_id: u1.unit_id.clone(),
            weight: 0.95,
        };
        let t2 = CompiledTriple {
            book_name: "BookA".to_string(),
            uid: 2,
            subject: "Enterprise".to_string(),
            predicate: "allies_with".to_string(),
            object: "Laffey".to_string(),
            view_kind: TripleViewKind::World,
            unit_id: u2a.unit_id.clone(),
            weight: 0.80,
        };
        let t3 = CompiledTriple {
            book_name: "BookA".to_string(),
            uid: 2,
            subject: "Unrelated".to_string(),
            predicate: "rel".to_string(),
            object: "Other".to_string(),
            view_kind: TripleViewKind::World,
            unit_id: u2b.unit_id.clone(),
            weight: 0.99,
        };

        let e3 = make_entry("BookB", 10, "sha-b10");
        let mut u3 = make_unit(
            "BookB",
            10,
            "sha-b10",
            "u00:style",
            "乙书文风",
            "对话简洁自然",
            "",
            &["对话"],
        );
        u3.domain_slot = "prose_style".to_string();
        let t4 = CompiledTriple {
            book_name: "BookB".to_string(),
            uid: 10,
            subject: "Commander".to_string(),
            predicate: "commands".to_string(),
            object: "LAFFEY".to_string(),
            view_kind: TripleViewKind::World,
            unit_id: u3.unit_id.clone(),
            weight: 0.90,
        };

        publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(1),
            &[(1, "sha-a1".to_string()), (2, "sha-a2".to_string())],
            &[
                CompiledEntryBundle {
                    entry: e1.clone(),
                    units: vec![u1.clone()],
                    triples: vec![t1.clone()],
                },
                CompiledEntryBundle {
                    entry: e2.clone(),
                    units: vec![u2a.clone(), u2b.clone()],
                    triples: vec![t2.clone(), t3.clone()],
                },
            ],
            &BookManifestUpdate::Keep,
        )
        .expect("publish BookA");

        publish_compiled_book_snapshot(
            &mut conn,
            "BookB",
            Some(1),
            &[(10, "sha-b10".to_string())],
            &[CompiledEntryBundle {
                entry: e3.clone(),
                units: vec![u3.clone()],
                triples: vec![t4.clone()],
            }],
            &BookManifestUpdate::Keep,
        )
        .expect("publish BookB");

        let books = vec![
            "BookA".to_string(),
            "BookB".to_string(),
            "MissingBook".to_string(),
        ];

        // 1. check_books_ir_summary_conn
        let summaries = check_books_ir_summary_conn(&conn, &books).expect("summary");
        assert_eq!(
            summaries,
            vec![
                BookIrFreshnessSummary {
                    book_name: "BookA".to_string(),
                    entry_count: 2,
                    min_ir_version: 4,
                    max_ir_version: WORLD_IR_VERSION,
                },
                BookIrFreshnessSummary {
                    book_name: "BookB".to_string(),
                    entry_count: 1,
                    min_ir_version: WORLD_IR_VERSION,
                    max_ir_version: WORLD_IR_VERSION,
                },
            ]
        );

        // 2. count_compiled_units_for_books_conn
        assert_eq!(
            count_compiled_units_for_books_conn(&conn, &books).expect("count"),
            4
        );

        // 3. list_compiled_entries_for_keys_conn (verifies input_fingerprint & requires_runtime_eval)
        let keyed_entries = list_compiled_entries_for_keys_conn(
            &conn,
            &[
                ("BookA".to_string(), 1),
                ("BookB".to_string(), 10),
                ("BookA".to_string(), 1),
                ("BookA".to_string(), 999),
            ],
        )
        .expect("entries for keys");
        assert_eq!(keyed_entries, vec![e1.clone(), e3.clone()]);
        assert_eq!(keyed_entries[0].input_fingerprint, "fp-custom-a1");
        assert!(keyed_entries[0].requires_runtime_eval);

        // 4. list_compiled_units_for_entries_conn & FTS round-trip of requires_runtime_eval
        let keyed_units = list_compiled_units_for_entries_conn(
            &conn,
            &[("BookA".to_string(), 1), ("BookB".to_string(), 10)],
        )
        .expect("units for entries");
        assert_eq!(keyed_units, vec![u1.clone(), u3.clone()]);
        assert!(keyed_units[0].requires_runtime_eval);
        assert!(!keyed_units[1].requires_runtime_eval);

        let fts_hits = search_compiled_units_fts_conn(&conn, "冷峻节奏", &["BookA".to_string()], 5)
            .expect("fts hit");
        assert_eq!(fts_hits.len(), 1);
        assert!(fts_hits[0].unit.requires_runtime_eval);

        // 5. list_compiled_units_by_slots_conn (limit_per_slot = 2 on prose_style, plus gameplay_mechanics)
        let slot_units = list_compiled_units_by_slots_conn(
            &conn,
            &books,
            &["prose_style", "gameplay_mechanics", "prose_style"],
            2,
        )
        .expect("units by slots");
        assert_eq!(slot_units, vec![u1, u2a, u2b]);

        // 6. list_compiled_triples_for_entries_conn
        let entry_triples =
            list_compiled_triples_for_entries_conn(&conn, &[("BookA".to_string(), 2)], 1)
                .expect("triples for entries");
        assert_eq!(entry_triples, vec![t2.clone()]);

        // 7. list_compiled_triples_for_entities_conn (case-insensitive across subject & object, weight DESC)
        let entity_triples = list_compiled_triples_for_entities_conn(
            &conn,
            &books,
            &["laffey".to_string(), "LAFFEY".to_string()],
            2,
        )
        .expect("triples for entities");
        assert_eq!(entity_triples, vec![t1.clone(), t4.clone()]);

        // Matching BOTH subject and object on the same triple must still deduplicate to 1 row.
        let both_ends = list_compiled_triples_for_entities_conn(
            &conn,
            &["BookA".to_string()],
            &["laffey".to_string(), "eagleunion".to_string()],
            10,
        )
        .expect("triples matching both subject and object");
        assert_eq!(both_ends, vec![t1, t2]);

        // 8. Verify EXPLAIN QUERY PLAN uses the exact indexed paths (zero full table scans).
        for (label, sql, expected_index) in [
            (
                "check_books_ir_summary",
                "EXPLAIN QUERY PLAN
                 SELECT book_name, COUNT(*), COALESCE(MIN(ir_version), 0), COALESCE(MAX(ir_version), 0)
                 FROM world_ir_entries WHERE book_name = 'BookA' GROUP BY book_name",
                "idx_world_ir_entries_book_ver",
            ),
            (
                "count_compiled_units_for_books",
                "EXPLAIN QUERY PLAN
                 SELECT COUNT(*) FROM world_ir_units WHERE book_name = 'BookA'",
                "idx_world_ir_units_book_uid",
            ),
            (
                "list_compiled_entries_for_keys",
                "EXPLAIN QUERY PLAN
                 SELECT book_name, uid FROM world_ir_entries
                 WHERE book_name = 'BookA' AND uid IN (1, 2) ORDER BY uid ASC",
                "sqlite_autoindex_world_ir_entries_1",
            ),
            (
                "list_compiled_units_for_entries",
                "EXPLAIN QUERY PLAN
                 SELECT unit_id FROM world_ir_units
                 WHERE book_name = 'BookA' AND uid IN (1, 2) ORDER BY uid ASC, id ASC",
                "idx_world_ir_units_book_uid",
            ),
            (
                "list_compiled_units_by_slots",
                "EXPLAIN QUERY PLAN
                 SELECT unit_id FROM world_ir_units
                 WHERE book_name IN ('BookA', 'BookB') AND domain_slot = 'prose_style'
                 ORDER BY book_name ASC, +uid ASC, id ASC LIMIT 5",
                "idx_world_ir_units_book_domain_slot",
            ),
            (
                "list_compiled_triples_for_entries",
                "EXPLAIN QUERY PLAN
                 SELECT subject FROM world_ir_triples
                 WHERE book_name = 'BookA' AND uid IN (1, 2) ORDER BY uid ASC, id ASC LIMIT 5",
                "idx_world_ir_triples_book_uid",
            ),
        ] {
            let mut plan_stmt = conn.prepare(sql).expect("prepare plan");
            let lines: Vec<String> = plan_stmt
                .query_map([], |r| r.get::<_, String>(3))
                .expect("query plan")
                .map(|r| r.expect("read plan"))
                .collect();
            assert!(
                lines.iter().any(|d| d.contains(expected_index)),
                "{label} must use `{expected_index}`, got: {lines:?}"
            );
            assert!(
                !lines.iter().any(|d| d.starts_with("SCAN world_ir_")),
                "{label} must not full-scan world_ir tables, got: {lines:?}"
            );
        }

        let slot_placeholders = sql_numbered_placeholders(2, 2);
        let slot_explain_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_units_by_slot_sql(&slot_placeholders, 4)
        );
        let mut slot_stmt = conn.prepare(&slot_explain_sql).expect("prepare slot plan");
        let slot_plan_lines: Vec<String> = slot_stmt
            .query_map(params!["prose_style", "BookA", "BookB", 5_i64], |r| {
                r.get::<_, String>(3)
            })
            .expect("query slot plan")
            .map(|r| r.expect("read slot plan"))
            .collect();
        assert!(
            slot_plan_lines
                .iter()
                .any(|d| d.contains("idx_world_ir_units_book_domain_slot")),
            "build_units_by_slot_sql must use idx_world_ir_units_book_domain_slot, got: {slot_plan_lines:?}"
        );

        let entity_placeholders = sql_numbered_placeholders(2, 2);
        let explain_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_entity_triples_union_sql(&entity_placeholders, 4)
        );
        let mut stmt = conn.prepare(&explain_sql).expect("prepare entity plan");
        let plan_lines: Vec<String> = stmt
            .query_map(params!["BookA", "laffey", "eagleunion", 10_i64], |r| {
                r.get::<_, String>(3)
            })
            .expect("query entity plan")
            .map(|r| r.expect("read entity plan"))
            .collect();
        assert!(
            plan_lines
                .iter()
                .any(|d| d.contains("idx_world_ir_triples_book_subject_lower")),
            "entity triples query must use idx_world_ir_triples_book_subject_lower, got: {plan_lines:?}"
        );
        assert!(
            plan_lines
                .iter()
                .any(|d| d.contains("idx_world_ir_triples_book_object_lower")),
            "entity triples query must use idx_world_ir_triples_book_object_lower, got: {plan_lines:?}"
        );
        assert!(
            !plan_lines
                .iter()
                .any(|d| d.starts_with("SCAN world_ir_triples")),
            "entity triples query must not full-scan world_ir_triples, got: {plan_lines:?}"
        );
    }
}
