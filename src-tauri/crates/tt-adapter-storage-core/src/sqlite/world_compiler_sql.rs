//! Single-truth SQL helpers for derived World Compiler IR tables:
//! `world_ir_entries`, `world_ir_units`, `world_ir_units_fts`, `world_ir_triples`,
//! `world_ir_book_manifests`, `world_ir_entity_aliases`, `world_ir_dependencies`,
//! `world_ir_book_graph_state`, and `world_ir_book_scope_views`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use rusqlite::types::ValueRef;
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params, params_from_iter,
};
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::compiler::{
    CompiledBookGraphState, CompiledBookManifest, CompiledBookScopeView, CompiledDependencyEdge,
    CompiledEntityAlias, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
    CompilerSourceMode, DependencyPolarity, DependencyRelation, EdgeResolutionSource,
    EntryAudience, EntrySemanticRole, MAX_CACHED_SCOPE_VIEWS_PER_BOOK, TripleViewKind, UnitKind,
    compute_scope_hash, has_dynamic_ejs_logic,
};
use tt_domain::text_search::normalize_search_query;
use tt_ports::repositories::world_compiler_repository::{
    BookIrFreshnessSummary, BookManifestUpdate, CompiledUnitFtsHit, ScopedSemanticGraphCas,
};

use super::{map_sqlite_error, now_epoch_ms, query_optional, query_vec};

const MAX_FTS_QUERY_FRAGMENTS: usize = 32;
const MAX_SOURCE_FTS_TERMS: usize = 64;
const MIN_SOURCE_FTS_TERM_CHARS: usize = 3;
const MAX_SOURCE_FTS_TERM_CHARS: usize = 128;
const MAX_SOURCE_FTS_CANDIDATE_ENTRIES: usize = 160;
const MAX_SOURCE_FTS_ENTRY_BYTES: usize = 512 * 1024;
const MAX_SOURCE_FTS_TOTAL_CONTENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_TERM_OCCURRENCES_PER_UNIT: usize = 4;
const SOURCE_EVIDENCE_WINDOW_BEFORE_CHARS: usize = 40;
const SOURCE_EVIDENCE_WINDOW_AFTER_CHARS: usize = 100;
const MAX_SOURCE_EVIDENCE_WINDOWS: usize = 2;
const MAX_SOURCE_EVIDENCE_TOTAL_CHARS: usize = 320;
const DYNAMIC_EJS_RUNTIME_MARKER: &str = "[动态 EJS 模板：需运行时按当前状态求值]";
const SQLITE_IN_BATCH_SIZE: usize = 500;
const SQLITE_UNIT_IN_BATCH_SIZE: usize = 200;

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

pub const WORLD_IR_ENTITY_ALIAS_SELECT_COLUMNS: &str = "
    book_name, uid, unit_id, canonical_name, alias_raw, alias_norm, alias_source
";

pub const WORLD_IR_DEPENDENCY_SELECT_COLUMNS: &str = "
    source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
    relation, polarity, confidence, activation_confidence, activation_condition,
    resolution_source, matched_mention
";

pub const WORLD_IR_BOOK_GRAPH_STATE_SELECT_COLUMNS: &str = "
    book_name, book_revision, graph_generation, graph_fingerprint,
    scope_books_json, vector_linked_model_profile, completed_at_ms
";

pub const WORLD_IR_BOOK_SCOPE_VIEW_SELECT_COLUMNS: &str = "
    book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
    scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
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

pub fn decode_compiled_entity_alias_row(row: &Row<'_>) -> rusqlite::Result<CompiledEntityAlias> {
    Ok(CompiledEntityAlias {
        book_name: row.get(0)?,
        uid: row.get(1)?,
        unit_id: row.get(2)?,
        canonical_name: row.get(3)?,
        alias_raw: row.get(4)?,
        alias_norm: row.get(5)?,
        alias_source: row.get(6)?,
    })
}

pub fn decode_compiled_dependency_edge_row(
    row: &Row<'_>,
) -> rusqlite::Result<CompiledDependencyEdge> {
    let relation_raw: String = row.get(6)?;
    let polarity_raw: String = row.get(7)?;
    let confidence_raw: f64 = row.get(8)?;
    let activation_confidence_raw: f64 = row.get(9)?;
    let resolution_source_raw: String = row.get(11)?;

    Ok(CompiledDependencyEdge {
        source_book: row.get(0)?,
        source_uid: row.get(1)?,
        source_unit_id: row.get(2)?,
        target_book: row.get(3)?,
        target_uid: row.get(4)?,
        target_unit_id: row.get(5)?,
        relation: DependencyRelation::parse_str(&relation_raw),
        polarity: DependencyPolarity::parse_str(&polarity_raw),
        confidence: confidence_raw as f32,
        activation_confidence: activation_confidence_raw as f32,
        activation_condition: row.get(10)?,
        resolution_source: EdgeResolutionSource::parse_str(&resolution_source_raw),
        matched_mention: row.get(12)?,
    })
}

pub fn decode_compiled_book_graph_state_row(
    row: &Row<'_>,
) -> rusqlite::Result<CompiledBookGraphState> {
    let scope_books_json: String = row.get(4)?;
    Ok(CompiledBookGraphState {
        book_name: row.get(0)?,
        book_revision: row.get(1)?,
        graph_generation: row.get(2)?,
        graph_fingerprint: row.get(3)?,
        scope_books: serde_json::from_str(&scope_books_json).unwrap_or_default(),
        vector_linked_model_profile: row.get(5)?,
        completed_at_ms: row.get(6)?,
    })
}

pub fn decode_compiled_book_scope_view_row(
    row: &Row<'_>,
) -> rusqlite::Result<CompiledBookScopeView> {
    let scope_books_json: String = row.get(5)?;
    Ok(CompiledBookScopeView {
        book_name: row.get(0)?,
        scope_hash: row.get(1)?,
        book_revision: row.get(2)?,
        graph_generation: row.get(3)?,
        graph_fingerprint: row.get(4)?,
        scope_books: serde_json::from_str(&scope_books_json).unwrap_or_default(),
        vector_linked_model_profile: row.get(6)?,
        completed_at_ms: row.get(7)?,
        last_used_at_ms: row.get(8)?,
    })
}

fn unique_sorted_book_names(book_names: &[String]) -> BTreeSet<&str> {
    book_names
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect()
}

fn canonical_scope_books_with_owner(book_name: &str, scope_books: &[String]) -> Vec<String> {
    let mut canonical = BTreeSet::<String>::new();
    let trimmed_owner = book_name.trim();
    if !trimmed_owner.is_empty() {
        canonical.insert(trimmed_owner.to_owned());
    }
    for name in scope_books {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            canonical.insert(trimmed.to_owned());
        }
    }
    canonical.into_iter().collect()
}

fn active_scope_hash_for_book_conn(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<String>, DomainError> {
    let scope_books_json: Option<String> = conn
        .query_row(
            "SELECT scope_books_json FROM world_ir_book_graph_state WHERE book_name = ?1 LIMIT 1",
            [book_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error(
                "Read active scope_books_json from world_ir_book_graph_state",
                error,
            )
        })?;
    let Some(json) = scope_books_json else {
        return Ok(None);
    };
    let scope_books: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
    if !scope_books.iter().any(|name| !name.trim().is_empty()) {
        return Ok(None);
    }
    let canonical = canonical_scope_books_with_owner(book_name, &scope_books);
    Ok(Some(compute_scope_hash(&canonical)))
}

fn sort_dependency_edges_by_priority(edges: &mut [CompiledDependencyEdge]) {
    edges.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
            .then_with(|| a.target_book.cmp(&b.target_book))
            .then_with(|| a.target_uid.cmp(&b.target_uid))
            .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            .then_with(|| a.source_book.cmp(&b.source_book))
            .then_with(|| a.source_uid.cmp(&b.source_uid))
            .then_with(|| a.source_unit_id.cmp(&b.source_unit_id))
            .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
            .then_with(|| a.polarity.as_str().cmp(b.polarity.as_str()))
    });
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

/// Lists all persisted entity aliases belonging to the unique requested `book_names`.
pub fn list_compiled_entity_aliases_for_books_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<CompiledEntityAlias>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {WORLD_IR_ENTITY_ALIAS_SELECT_COLUMNS}
         FROM world_ir_entity_aliases
         WHERE book_name = ?1
         ORDER BY uid ASC, unit_id ASC, alias_norm ASC"
    );
    let mut results = Vec::new();
    for book_name in unique_books {
        results.extend(query_vec(
            conn,
            &sql,
            [book_name],
            decode_compiled_entity_alias_row,
            [
                "Prepare list world_ir_entity_aliases",
                "Query list world_ir_entity_aliases",
                "Read world_ir_entity_aliases row",
            ],
        )?);
    }
    Ok(results)
}

/// Lists persisted outbound dependency edges whose `source_book` is in `book_names` matching each
/// book's active scope (`scope_hash = ''` UNION `scope_hash = active_scope_hash_from_book_graph_state`,
/// or all rows if no `world_ir_book_graph_state` row exists for that book) so non-active cached
/// character scopes never pollute active-scope queries.
pub fn list_compiled_dependencies_for_books_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let scoped_sql = format!(
        "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
         FROM world_ir_dependencies
         WHERE source_book = ?1 AND scope_hash IN ('', ?2)
         ORDER BY source_uid ASC, confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC"
    );
    let all_sql = format!(
        "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
         FROM world_ir_dependencies
         WHERE source_book = ?1
         ORDER BY source_uid ASC, confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC"
    );
    let mut results = Vec::new();
    for book_name in unique_books {
        if let Some(active_scope_hash) = active_scope_hash_for_book_conn(conn, book_name)? {
            results.extend(query_vec(
                conn,
                &scoped_sql,
                params![book_name, active_scope_hash],
                decode_compiled_dependency_edge_row,
                [
                    "Prepare list active-scope world_ir_dependencies",
                    "Query list active-scope world_ir_dependencies",
                    "Read active-scope world_ir_dependencies row",
                ],
            )?);
        } else {
            results.extend(query_vec(
                conn,
                &all_sql,
                [book_name],
                decode_compiled_dependency_edge_row,
                [
                    "Prepare list world_ir_dependencies",
                    "Query list world_ir_dependencies",
                    "Read world_ir_dependencies row",
                ],
            )?);
        }
    }
    Ok(results)
}

/// Lists persisted outbound dependency edges for `book_names` visible in `scope_hash`:
/// intra-book edges (`scope_hash = ''`) UNION cross-book edges matching `scope_hash`.
pub fn list_compiled_dependencies_in_scope_conn(
    conn: &Connection,
    book_names: &[String],
    scope_hash: &str,
) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    if scope_hash.is_empty() {
        let sql = format!(
            "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
             FROM world_ir_dependencies
             WHERE source_book = ?1 AND scope_hash = ''
             ORDER BY source_uid ASC, confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC"
        );
        for book_name in unique_books {
            results.extend(query_vec(
                conn,
                &sql,
                [book_name],
                decode_compiled_dependency_edge_row,
                [
                    "Prepare list intra-book world_ir_dependencies",
                    "Query list intra-book world_ir_dependencies",
                    "Read intra-book world_ir_dependencies row",
                ],
            )?);
        }
    } else {
        let sql = format!(
            "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
             FROM world_ir_dependencies
             WHERE source_book = ?1 AND scope_hash IN ('', ?2)
             ORDER BY source_uid ASC, confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC"
        );
        for book_name in unique_books {
            results.extend(query_vec(
                conn,
                &sql,
                params![book_name, scope_hash],
                decode_compiled_dependency_edge_row,
                [
                    "Prepare list scoped world_ir_dependencies",
                    "Query list scoped world_ir_dependencies",
                    "Read scoped world_ir_dependencies row",
                ],
            )?);
        }
    }
    Ok(results)
}

fn build_dependencies_for_sources_sql(uid_placeholders: &str, limit_placeholder: usize) -> String {
    format!(
        "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
         FROM world_ir_dependencies
         WHERE source_book = ?1 AND source_uid IN ({uid_placeholders})
         ORDER BY confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC
         LIMIT ?{limit_placeholder}"
    )
}

fn build_dependencies_for_sources_in_scope_sql(
    uid_placeholders: &str,
    scope_placeholder: usize,
    limit_placeholder: usize,
) -> String {
    format!(
        "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
         FROM world_ir_dependencies
         WHERE source_book = ?1
           AND source_uid IN ({uid_placeholders})
           AND scope_hash IN ('', ?{scope_placeholder})
         ORDER BY confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC
         LIMIT ?{limit_placeholder}"
    )
}

fn build_dependencies_for_source_units_sql(
    unit_placeholders: &str,
    scope_placeholder: Option<usize>,
    limit_placeholder: usize,
) -> String {
    if let Some(scope_idx) = scope_placeholder {
        format!(
            "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
             FROM world_ir_dependencies
             WHERE source_book = ?1
               AND source_uid = ?2
               AND source_unit_id IN ({unit_placeholders})
               AND scope_hash IN ('', ?{scope_idx})
             ORDER BY confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC
             LIMIT ?{limit_placeholder}"
        )
    } else {
        format!(
            "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
             FROM world_ir_dependencies
             WHERE source_book = ?1
               AND source_uid = ?2
               AND source_unit_id IN ({unit_placeholders})
             ORDER BY confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC
             LIMIT ?{limit_placeholder}"
        )
    }
}

/// Filter both endpoints before LIMIT. A busy source may have hundreds of unrelated edges.
/// The two sets partition the bounded candidate slate; UNION adds entry-level endpoints once.
pub fn list_candidate_dependencies_in_scope_conn(
    conn: &Connection,
    sources: &[(String, i64, String)],
    targets: &[(String, i64, String)],
    scope_hash: &str,
    limit: usize,
) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
    if sources.is_empty() || targets.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let rows = |len| {
        std::iter::repeat_n("(?, ?, ?)", len)
            .collect::<Vec<_>>()
            .join(",")
    };
    let sql = format!(
        "WITH src(b,u,x) AS (VALUES {}), dst(b,u,x) AS (VALUES {}),
              seeds AS (SELECT * FROM src UNION SELECT b,u,'' FROM src)
         SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
         FROM seeds s CROSS JOIN world_ir_dependencies d
           ON d.source_book = s.b AND d.source_uid = s.u AND d.source_unit_id = s.x
         WHERE d.scope_hash IN ('', ?)
           AND (d.target_book,d.target_uid,d.target_unit_id) IN
               (SELECT * FROM dst UNION SELECT b,u,'' FROM dst)
         LIMIT ?",
        rows(sources.len()),
        rows(targets.len()),
    );
    let mut bound = Vec::with_capacity(3 * (sources.len() + targets.len()) + 2);
    for (book, uid, unit) in sources.iter().chain(targets) {
        bound.push(ValueRef::Text(book.as_bytes()));
        bound.push(ValueRef::Integer(*uid));
        bound.push(ValueRef::Text(unit.as_bytes()));
    }
    bound.push(ValueRef::Text(scope_hash.as_bytes()));
    bound.push(ValueRef::Integer(usize_to_sqlite_i64(limit)));
    query_vec(
        conn,
        &sql,
        params_from_iter(bound),
        decode_compiled_dependency_edge_row,
        [
            "Prepare candidate dependency guard",
            "Query candidate dependency guard",
            "Read candidate dependency guard",
        ],
    )
}

/// Loads up to `limit` compiled outbound dependency edges for `(source_book, source_uid)` keys
/// matching each book's active scope (or all scopes when no `world_ir_book_graph_state` exists),
/// ordered by `confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC`.
pub fn list_compiled_dependencies_for_sources_conn(
    conn: &Connection,
    source_keys: &[(String, i64)],
    limit: usize,
) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
    list_compiled_dependencies_for_sources_in_scope_conn(conn, source_keys, None, "", limit)
}

/// Loads up to `limit` compiled outbound dependency edges for `source_keys`, filtering
/// `(scope_hash = '' OR scope_hash = ?scope_hash)` (or each book's active scope when `scope_hash`
/// is empty) AND optionally restricting `source_unit_id` to `''` or a member of `source_unit_ids`
/// **BEFORE SQL `LIMIT`** using `idx_world_ir_dependencies_source_unit_scope`.
pub fn list_compiled_dependencies_for_sources_in_scope_conn(
    conn: &Connection,
    source_keys: &[(String, i64)],
    source_unit_ids: Option<&[(String, i64, String)]>,
    scope_hash: &str,
    limit: usize,
) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
    if source_keys.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    if matches!(source_unit_ids, Some([])) {
        return Ok(Vec::new());
    }
    let grouped = group_keys_by_book(source_keys);
    if grouped.is_empty() {
        return Ok(Vec::new());
    }

    let limit_i64 = usize_to_sqlite_i64(limit);
    let mut hits = Vec::new();
    let mut batch_count = 0usize;

    match source_unit_ids {
        None => {
            for (source_book, uids) in grouped {
                let effective_scope = if !scope_hash.is_empty() {
                    Some(scope_hash.to_owned())
                } else {
                    active_scope_hash_for_book_conn(conn, source_book)?
                };
                for chunk in uids.chunks(SQLITE_IN_BATCH_SIZE) {
                    batch_count += 1;
                    let uid_placeholders = sql_numbered_placeholders(2, chunk.len());
                    if let Some(ref sh) = effective_scope {
                        let scope_placeholder = 2 + chunk.len();
                        let limit_placeholder = scope_placeholder + 1;
                        let sql = build_dependencies_for_sources_in_scope_sql(
                            &uid_placeholders,
                            scope_placeholder,
                            limit_placeholder,
                        );
                        let mut bound = Vec::<ValueRef<'_>>::with_capacity(3 + chunk.len());
                        bound.push(ValueRef::Text(source_book.as_bytes()));
                        for &uid in chunk {
                            bound.push(ValueRef::Integer(uid));
                        }
                        bound.push(ValueRef::Text(sh.as_bytes()));
                        bound.push(ValueRef::Integer(limit_i64));
                        hits.extend(query_vec(
                            conn,
                            &sql,
                            params_from_iter(bound),
                            decode_compiled_dependency_edge_row,
                            [
                                "Prepare list world_ir_dependencies for sources in scope",
                                "Query list world_ir_dependencies for sources in scope",
                                "Read world_ir_dependencies for sources in scope row",
                            ],
                        )?);
                    } else {
                        let limit_placeholder = 2 + chunk.len();
                        let sql = build_dependencies_for_sources_sql(
                            &uid_placeholders,
                            limit_placeholder,
                        );
                        let bound = build_book_uids_params(source_book, chunk, Some(limit_i64));
                        hits.extend(query_vec(
                            conn,
                            &sql,
                            params_from_iter(bound),
                            decode_compiled_dependency_edge_row,
                            [
                                "Prepare list world_ir_dependencies for sources",
                                "Query list world_ir_dependencies for sources",
                                "Read world_ir_dependencies for sources row",
                            ],
                        )?);
                    }
                }
            }
        }
        Some(allowed) => {
            let mut allowed_by_source = HashMap::<(&str, i64), BTreeSet<&str>>::new();
            for (book, uid, unit_id) in allowed {
                if !book.is_empty() && !unit_id.is_empty() {
                    allowed_by_source
                        .entry((book.as_str(), *uid))
                        .or_default()
                        .insert(unit_id.as_str());
                }
            }

            for (source_book, uids) in grouped {
                let effective_scope = if !scope_hash.is_empty() {
                    Some(scope_hash.to_owned())
                } else {
                    active_scope_hash_for_book_conn(conn, source_book)?
                };
                for &source_uid in &uids {
                    let mut units_for_source = Vec::<&str>::new();
                    units_for_source.push("");
                    if let Some(extra_units) = allowed_by_source.get(&(source_book, source_uid)) {
                        units_for_source.extend(extra_units.iter().copied());
                    }

                    for unit_chunk in units_for_source.chunks(SQLITE_UNIT_IN_BATCH_SIZE) {
                        batch_count += 1;
                        let unit_placeholders = sql_numbered_placeholders(3, unit_chunk.len());
                        let (scope_placeholder, limit_placeholder) = if effective_scope.is_some() {
                            let s = 3 + unit_chunk.len();
                            (Some(s), s + 1)
                        } else {
                            (None, 3 + unit_chunk.len())
                        };
                        let sql = build_dependencies_for_source_units_sql(
                            &unit_placeholders,
                            scope_placeholder,
                            limit_placeholder,
                        );
                        let mut bound = Vec::<ValueRef<'_>>::with_capacity(
                            3 + unit_chunk.len() + usize::from(effective_scope.is_some()),
                        );
                        bound.push(ValueRef::Text(source_book.as_bytes()));
                        bound.push(ValueRef::Integer(source_uid));
                        for &unit_id in unit_chunk {
                            bound.push(ValueRef::Text(unit_id.as_bytes()));
                        }
                        if let Some(ref sh) = effective_scope {
                            bound.push(ValueRef::Text(sh.as_bytes()));
                        }
                        bound.push(ValueRef::Integer(limit_i64));
                        hits.extend(query_vec(
                            conn,
                            &sql,
                            params_from_iter(bound),
                            decode_compiled_dependency_edge_row,
                            [
                                "Prepare list unit-filtered world_ir_dependencies for sources",
                                "Query list unit-filtered world_ir_dependencies for sources",
                                "Read unit-filtered world_ir_dependencies for sources row",
                            ],
                        )?);
                    }
                }
            }
        }
    }

    if batch_count > 1 {
        sort_dependency_edges_by_priority(&mut hits);
        hits.truncate(limit);
    }

    Ok(hits)
}

/// Lists persisted semantic-graph completion states for the unique requested `book_names`.
pub fn list_book_graph_states_conn(
    conn: &Connection,
    book_names: &[String],
) -> Result<Vec<CompiledBookGraphState>, DomainError> {
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {WORLD_IR_BOOK_GRAPH_STATE_SELECT_COLUMNS}
         FROM world_ir_book_graph_state
         WHERE book_name = ?1
         LIMIT 1"
    );
    let mut results = Vec::new();
    for book_name in unique_books {
        if let Some(state) = query_optional(
            conn,
            &sql,
            [book_name],
            decode_compiled_book_graph_state_row,
            "Read world_ir_book_graph_state row",
        )? {
            results.push(state);
        }
    }
    Ok(results)
}

/// Lists cached scope views matching `scope_hash` for the unique requested `book_names`.
pub fn list_book_scope_views_conn(
    conn: &Connection,
    book_names: &[String],
    scope_hash: &str,
) -> Result<Vec<CompiledBookScopeView>, DomainError> {
    if scope_hash.is_empty() {
        return Ok(Vec::new());
    }
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {WORLD_IR_BOOK_SCOPE_VIEW_SELECT_COLUMNS}
         FROM world_ir_book_scope_views
         WHERE book_name = ?1 AND scope_hash = ?2
         LIMIT 1"
    );
    let mut results = Vec::new();
    for book_name in unique_books {
        if let Some(view) = query_optional(
            conn,
            &sql,
            params![book_name, scope_hash],
            decode_compiled_book_scope_view_row,
            "Read world_ir_book_scope_views row",
        )? {
            results.push(view);
        }
    }
    Ok(results)
}

/// Lists all cached `(book_name, scope_hash)` views whose `scope_books` includes any book in
/// `referenced_books`, excluding books in `referenced_books` themselves.
pub fn list_all_book_scope_views_referencing_conn(
    conn: &Connection,
    referenced_books: &[String],
) -> Result<Vec<CompiledBookScopeView>, DomainError> {
    let referenced_set: HashSet<&str> = referenced_books
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect();
    if referenced_set.is_empty() {
        return Ok(Vec::new());
    }

    let sql = format!(
        "SELECT {WORLD_IR_BOOK_SCOPE_VIEW_SELECT_COLUMNS}
         FROM world_ir_book_scope_views
         ORDER BY book_name ASC, scope_hash ASC"
    );
    let rows = query_vec(
        conn,
        &sql,
        [],
        decode_compiled_book_scope_view_row,
        [
            "Prepare list world_ir_book_scope_views referencing",
            "Query list world_ir_book_scope_views referencing",
            "Read world_ir_book_scope_views referencing row",
        ],
    )?;

    Ok(rows
        .into_iter()
        .filter(|view| {
            !view.book_name.is_empty()
                && !referenced_set.contains(view.book_name.as_str())
                && view
                    .scope_books
                    .iter()
                    .any(|scoped| referenced_set.contains(scoped.as_str()))
        })
        .collect())
}

/// Allocates the next strictly monotonic book-level scope view generation for `book_name`
/// inside `tx`, persisting the high-water mark into `world_ir_book_graph_state.scope_generation_seq`
/// without altering `graph_generation`, `graph_fingerprint`, `scope_books_json`,
/// `vector_linked_model_profile`, or `completed_at_ms`.
///
/// Even if a scope view is LRU-evicted and later recreated, its new generation is guaranteed
/// strictly greater than every previously issued generation for `book_name` (zero ABA).
fn allocate_next_scope_generation_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    current_scope_gen: i64,
) -> Result<i64, DomainError> {
    let existing_seq: Option<i64> = tx
        .query_row(
            "SELECT scope_generation_seq FROM world_ir_book_graph_state WHERE book_name = ?1",
            [book_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error("Read world_ir_book_graph_state.scope_generation_seq", error)
        })?;
    let current_seq = existing_seq.unwrap_or(0);
    let max_existing_view_gen: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(graph_generation), 0)
             FROM world_ir_book_scope_views
             WHERE book_name = ?1",
            [book_name],
            |row| row.get(0),
        )
        .map_err(|error| {
            map_sqlite_error(
                "Read max graph_generation from world_ir_book_scope_views",
                error,
            )
        })?;
    let next_gen = current_seq
        .max(max_existing_view_gen)
        .max(current_scope_gen)
        .saturating_add(1);

    if existing_seq.is_some() {
        tx.execute(
            "UPDATE world_ir_book_graph_state
             SET scope_generation_seq = MAX(scope_generation_seq, ?2)
             WHERE book_name = ?1",
            params![book_name, next_gen],
        )
        .map_err(|error| {
            map_sqlite_error(
                "Advance world_ir_book_graph_state.scope_generation_seq",
                error,
            )
        })?;
    } else {
        tx.execute(
            "INSERT INTO world_ir_book_graph_state (
                book_name, book_revision, graph_generation, graph_fingerprint,
                scope_books_json, vector_linked_model_profile, completed_at_ms,
                scope_generation_seq
             ) VALUES (?1, 0, 0, '', '[]', '', 0, ?2)",
            params![book_name, next_gen],
        )
        .map_err(|error| {
            map_sqlite_error(
                "Insert world_ir_book_graph_state scope_generation_seq row",
                error,
            )
        })?;
    }
    Ok(next_gen)
}

/// Monotonically invalidates all cached `(book_name, scope_hash)` rows in
/// `world_ir_book_scope_views` whose `scope_books` includes any book in `referenced_books`
/// (excluding books in `referenced_books` themselves) by allocating a strictly monotonic
/// book-level `graph_generation` and clearing completion fields while preserving
/// `scope_books_json` and `last_used_at_ms`.
pub fn invalidate_book_scope_views_referencing_in_tx(
    tx: &Transaction<'_>,
    referenced_books: &[String],
) -> Result<usize, DomainError> {
    let matching = list_all_book_scope_views_referencing_conn(tx, referenced_books)?;
    if matching.is_empty() {
        return Ok(0);
    }
    let mut stmt = tx
        .prepare_cached(
            "UPDATE world_ir_book_scope_views
             SET graph_generation = ?3,
                 graph_fingerprint = '',
                 vector_linked_model_profile = '',
                 completed_at_ms = 0
             WHERE book_name = ?1 AND scope_hash = ?2",
        )
        .map_err(|error| {
            map_sqlite_error(
                "Prepare invalidate referencing world_ir_book_scope_views",
                error,
            )
        })?;
    let mut updated = 0usize;
    for view in &matching {
        let next_scope_gen =
            allocate_next_scope_generation_in_tx(tx, &view.book_name, view.graph_generation)?;
        updated += stmt
            .execute(params![view.book_name, view.scope_hash, next_scope_gen])
            .map_err(|error| {
                map_sqlite_error(
                    "Invalidate referencing world_ir_book_scope_views row",
                    error,
                )
            })?;
    }
    Ok(updated)
}

/// Opens a single `IMMEDIATE` write transaction and runs
/// [`invalidate_book_scope_views_referencing_in_tx`].
pub fn invalidate_book_scope_views_referencing(
    conn: &mut Connection,
    referenced_books: &[String],
) -> Result<usize, DomainError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| {
            map_sqlite_error("Begin invalidate_book_scope_views_referencing tx", error)
        })?;
    let count = invalidate_book_scope_views_referencing_in_tx(&tx, referenced_books)?;
    tx.commit().map_err(|error| {
        map_sqlite_error("Commit invalidate_book_scope_views_referencing tx", error)
    })?;
    Ok(count)
}

/// Monotonically updates `last_used_at_ms` on cached scope views matching `(book_name, scope_hash)`.
pub fn touch_book_scope_views_in_tx(
    tx: &Transaction<'_>,
    book_names: &[String],
    scope_hash: &str,
    now_ms: i64,
) -> Result<(), DomainError> {
    if scope_hash.is_empty() {
        return Ok(());
    }
    let unique_books = unique_sorted_book_names(book_names);
    if unique_books.is_empty() {
        return Ok(());
    }
    let mut stmt = tx
        .prepare_cached(
            "UPDATE world_ir_book_scope_views
             SET last_used_at_ms = MAX(last_used_at_ms, ?3)
             WHERE book_name = ?1 AND scope_hash = ?2",
        )
        .map_err(|error| map_sqlite_error("Prepare touch world_ir_book_scope_views", error))?;
    for book_name in unique_books {
        stmt.execute(params![book_name, scope_hash, now_ms])
            .map_err(|error| map_sqlite_error("Touch world_ir_book_scope_views row", error))?;
    }
    Ok(())
}

/// Opens a single `IMMEDIATE` write transaction and runs [`touch_book_scope_views_in_tx`].
pub fn touch_book_scope_views(
    conn: &mut Connection,
    book_names: &[String],
    scope_hash: &str,
    now_ms: i64,
) -> Result<(), DomainError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| map_sqlite_error("Begin touch_book_scope_views tx", error))?;
    touch_book_scope_views_in_tx(&tx, book_names, scope_hash, now_ms)?;
    tx.commit()
        .map_err(|error| map_sqlite_error("Commit touch_book_scope_views tx", error))?;
    Ok(())
}

/// Lists deterministic sorted unique `book_name`s whose persisted
/// `world_ir_book_graph_state.scope_books_json` OR `world_ir_book_scope_views.scope_books_json`
/// includes any book in `referenced_books` (excluding books in `referenced_books` themselves).
/// Works even while a book's graph state/scope views are invalidated because invalidation
/// preserves `scope_books_json`.
pub fn list_books_with_graph_scope_referencing_conn(
    conn: &Connection,
    referenced_books: &[String],
) -> Result<Vec<String>, DomainError> {
    let referenced_set: HashSet<&str> = referenced_books
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect();
    if referenced_set.is_empty() {
        return Ok(Vec::new());
    }

    let state_rows: Vec<(String, String)> = query_vec(
        conn,
        "SELECT book_name, scope_books_json
         FROM world_ir_book_graph_state
         ORDER BY book_name ASC",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
        [
            "Prepare list world_ir_book_graph_state scope_books",
            "Query list world_ir_book_graph_state scope_books",
            "Read world_ir_book_graph_state scope_books row",
        ],
    )?;

    let view_rows: Vec<(String, String)> = query_vec(
        conn,
        "SELECT book_name, scope_books_json
         FROM world_ir_book_scope_views
         ORDER BY book_name ASC, scope_hash ASC",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
        [
            "Prepare list world_ir_book_scope_views scope_books",
            "Query list world_ir_book_scope_views scope_books",
            "Read world_ir_book_scope_views scope_books row",
        ],
    )?;

    let mut matched = BTreeSet::<String>::new();
    for (book_name, scope_books_json) in state_rows.into_iter().chain(view_rows) {
        if book_name.is_empty() || referenced_set.contains(book_name.as_str()) {
            continue;
        }
        let scope_books: Vec<String> = serde_json::from_str(&scope_books_json).unwrap_or_default();
        if scope_books
            .iter()
            .any(|scoped| referenced_set.contains(scoped.as_str()))
        {
            matched.insert(book_name);
        }
    }
    Ok(matched.into_iter().collect())
}

fn build_dependencies_for_targets_sql(target_placeholders: &str) -> String {
    // Unary `+source_book` acts as SQLite's documented ordering barrier so the planner never
    // chooses a full index scan on `idx_world_ir_dependencies_source_unit_scope` merely to avoid sorting,
    // preserving exact lexicographical `source_book ASC` order while guaranteeing indexed lookup
    // via `idx_world_ir_dependencies_target (target_book=?)`.
    format!(
        "SELECT {WORLD_IR_DEPENDENCY_SELECT_COLUMNS}
         FROM world_ir_dependencies
         WHERE target_book IN ({target_placeholders})
         ORDER BY +source_book ASC, source_uid ASC, confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC, id ASC"
    )
}

/// Lists inbound compiled dependency edges targeting any book in `target_books` via
/// `idx_world_ir_dependencies_target`, ordered deterministically by
/// `source_book ASC, source_uid ASC, confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC`.
pub fn list_compiled_dependencies_for_targets_conn(
    conn: &Connection,
    target_books: &[String],
) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
    if target_books.is_empty() {
        return Ok(Vec::new());
    }
    let scoped_targets: Vec<&str> = unique_sorted_book_names(target_books).into_iter().collect();
    if scoped_targets.is_empty() {
        return Ok(Vec::new());
    }

    let mut hits = Vec::new();
    let mut batch_count = 0usize;
    for chunk in scoped_targets.chunks(SQLITE_IN_BATCH_SIZE) {
        batch_count += 1;
        let placeholders = sql_numbered_placeholders(1, chunk.len());
        let sql = build_dependencies_for_targets_sql(&placeholders);
        hits.extend(query_vec(
            conn,
            &sql,
            params_from_iter(chunk.iter().copied()),
            decode_compiled_dependency_edge_row,
            [
                "Prepare list world_ir_dependencies for targets",
                "Query list world_ir_dependencies for targets",
                "Read world_ir_dependencies for targets row",
            ],
        )?);
    }

    if batch_count > 1 {
        hits.sort_by(|a, b| {
            a.source_book
                .cmp(&b.source_book)
                .then_with(|| a.source_uid.cmp(&b.source_uid))
                .then_with(|| b.confidence.total_cmp(&a.confidence))
                .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                .then_with(|| a.target_book.cmp(&b.target_book))
                .then_with(|| a.target_uid.cmp(&b.target_uid))
                .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
                .then_with(|| a.source_unit_id.cmp(&b.source_unit_id))
                .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
                .then_with(|| a.polarity.as_str().cmp(b.polarity.as_str()))
        });
    }

    Ok(hits)
}

fn delete_book_graph_state_in_tx(tx: &Transaction<'_>, book_name: &str) -> Result<(), DomainError> {
    if book_name.is_empty() {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM world_ir_book_graph_state WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete world_ir_book_graph_state for book", error))?;
    tx.execute(
        "DELETE FROM world_ir_book_scope_views WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete world_ir_book_scope_views for book", error))?;
    Ok(())
}

fn invalidate_book_graph_state_only_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
) -> Result<(), DomainError> {
    if book_name.is_empty() {
        return Ok(());
    }
    tx.execute(
        "UPDATE world_ir_book_graph_state
         SET graph_generation = graph_generation + 1,
             graph_fingerprint = '',
             vector_linked_model_profile = '',
             completed_at_ms = 0
         WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Invalidate world_ir_book_graph_state for book", error))?;
    Ok(())
}

/// Invalidates `source_book`'s active `world_ir_book_graph_state` ONLY when its active
/// `scope_books` actually references `target_book` (or is empty for legacy rows), so editing or
/// deleting an unrelated character book never wipes an active shared-global graph state or its
/// shared intra-book model profile.
fn invalidate_book_graph_state_if_referencing_in_tx(
    tx: &Transaction<'_>,
    source_book: &str,
    target_book: &str,
) -> Result<(), DomainError> {
    if source_book.is_empty() || target_book.is_empty() {
        return Ok(());
    }
    let scope_json: Option<String> = tx
        .query_row(
            "SELECT scope_books_json FROM world_ir_book_graph_state WHERE book_name = ?1",
            [source_book],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error(
                "Read world_ir_book_graph_state scope_books_json for inbound invalidation",
                error,
            )
        })?;
    let Some(scope_json) = scope_json else {
        return Ok(());
    };
    let scope_books: Vec<String> = serde_json::from_str(&scope_json).unwrap_or_default();
    if scope_books.is_empty() || scope_books.iter().any(|b| b == target_book) {
        invalidate_book_graph_state_only_in_tx(tx, source_book)?;
    }
    Ok(())
}

fn invalidate_specific_book_scope_view_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    scope_hash: &str,
) -> Result<(), DomainError> {
    if book_name.is_empty() || scope_hash.is_empty() {
        return Ok(());
    }
    let current_gen: Option<i64> = tx
        .query_row(
            "SELECT graph_generation
             FROM world_ir_book_scope_views
             WHERE book_name = ?1 AND scope_hash = ?2",
            params![book_name, scope_hash],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error(
                "Read world_ir_book_scope_views generation for invalidation",
                error,
            )
        })?;
    let Some(current_gen) = current_gen else {
        return Ok(());
    };
    let next_scope_gen = allocate_next_scope_generation_in_tx(tx, book_name, current_gen)?;
    tx.execute(
        "UPDATE world_ir_book_scope_views
         SET graph_generation = ?3,
             graph_fingerprint = '',
             vector_linked_model_profile = '',
             completed_at_ms = 0
         WHERE book_name = ?1 AND scope_hash = ?2",
        params![book_name, scope_hash, next_scope_gen],
    )
    .map_err(|error| {
        map_sqlite_error("Invalidate specific world_ir_book_scope_views row", error)
    })?;
    Ok(())
}

/// Monotonically advances `graph_generation` and clears completion fields (`graph_fingerprint`,
/// `vector_linked_model_profile`, `completed_at_ms`) for BOTH `world_ir_book_graph_state` AND
/// all `world_ir_book_scope_views` rows belonging to `book_name`, while preserving
/// `scope_books_json` so co-scoped sibling discovery still works while invalidated and concurrent
/// stale writers cannot experience ABA collisions.
fn invalidate_book_graph_state_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
) -> Result<(), DomainError> {
    if book_name.is_empty() {
        return Ok(());
    }
    invalidate_book_graph_state_only_in_tx(tx, book_name)?;
    let scope_rows: Vec<(String, i64)> = query_vec(
        tx,
        "SELECT scope_hash, graph_generation
         FROM world_ir_book_scope_views
         WHERE book_name = ?1
         ORDER BY scope_hash ASC",
        [book_name],
        |row| Ok((row.get(0)?, row.get(1)?)),
        [
            "Prepare list world_ir_book_scope_views for book invalidation",
            "Query list world_ir_book_scope_views for book invalidation",
            "Read world_ir_book_scope_views row for book invalidation",
        ],
    )?;
    if scope_rows.is_empty() {
        return Ok(());
    }
    let mut stmt = tx
        .prepare_cached(
            "UPDATE world_ir_book_scope_views
             SET graph_generation = ?3,
                 graph_fingerprint = '',
                 vector_linked_model_profile = '',
                 completed_at_ms = 0
             WHERE book_name = ?1 AND scope_hash = ?2",
        )
        .map_err(|error| {
            map_sqlite_error(
                "Prepare invalidate world_ir_book_scope_views for book",
                error,
            )
        })?;
    for (scope_hash, current_gen) in scope_rows {
        let next_scope_gen = allocate_next_scope_generation_in_tx(tx, book_name, current_gen)?;
        stmt.execute(params![book_name, scope_hash, next_scope_gen])
            .map_err(|error| {
                map_sqlite_error("Invalidate world_ir_book_scope_views for book", error)
            })?;
    }
    Ok(())
}

fn invalidate_inbound_dependent_book_graph_states_in_tx(
    tx: &Transaction<'_>,
    target_book: &str,
) -> Result<(), DomainError> {
    if target_book.is_empty() {
        return Ok(());
    }
    let inbound_source_books: Vec<String> = query_vec(
        tx,
        "SELECT DISTINCT source_book
         FROM world_ir_dependencies
         WHERE target_book = ?1 AND source_book != ?1",
        [target_book],
        |row| row.get(0),
        [
            "Prepare find inbound dependent source books",
            "Query find inbound dependent source books",
            "Read inbound dependent source book row",
        ],
    )?;
    for source_book in &inbound_source_books {
        invalidate_book_graph_state_if_referencing_in_tx(tx, source_book, target_book)?;
    }

    // Collect every affected `(book_name, scope_hash)` once (from inbound edges targeting
    // `target_book` UNION cached scope views whose `scope_books` includes `target_book`) so
    // unaffected scopes of the same book remain valid and no scope view is double-incremented.
    let edge_views: Vec<(String, String)> = query_vec(
        tx,
        "SELECT DISTINCT source_book, scope_hash
         FROM world_ir_dependencies
         WHERE target_book = ?1 AND source_book != ?1 AND scope_hash != ''",
        [target_book],
        |row| Ok((row.get(0)?, row.get(1)?)),
        [
            "Prepare find inbound dependent scope views",
            "Query find inbound dependent scope views",
            "Read inbound dependent scope view row",
        ],
    )?;
    let referencing_views =
        list_all_book_scope_views_referencing_conn(tx, &[target_book.to_owned()])?;
    let mut views_to_invalidate = BTreeSet::<(String, String)>::new();
    for (book, scope_hash) in edge_views {
        views_to_invalidate.insert((book, scope_hash));
    }
    for view in referencing_views {
        views_to_invalidate.insert((view.book_name, view.scope_hash));
    }
    for (book, scope_hash) in views_to_invalidate {
        invalidate_specific_book_scope_view_in_tx(tx, &book, &scope_hash)?;
    }
    Ok(())
}

fn upsert_compiled_entry_bundle_core_in_tx(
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

/// Atomically upserts one `CompiledEntryBundle` inside an active SQLite write transaction.
///
/// Prior `world_ir_units` and `world_ir_triples` rows for `(bundle.entry.book_name, bundle.entry.uid)`
/// are deleted before inserting replacements so FTS5 triggers stay consistent and no orphaned rows remain.
pub fn upsert_compiled_entry_bundle_in_tx(
    tx: &Transaction<'_>,
    bundle: &CompiledEntryBundle,
) -> Result<(), DomainError> {
    upsert_compiled_entry_bundle_core_in_tx(tx, bundle)?;
    invalidate_book_graph_state_in_tx(tx, &bundle.entry.book_name)?;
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
    let mut invalidated_books = BTreeSet::<&str>::new();
    for bundle in bundles {
        upsert_compiled_entry_bundle_core_in_tx(tx, bundle)?;
        invalidated_books.insert(bundle.entry.book_name.as_str());
    }
    for book_name in invalidated_books {
        invalidate_book_graph_state_in_tx(tx, book_name)?;
    }
    if let Some(manifest) = manifest {
        upsert_book_manifest_in_tx(tx, manifest)?;
    }
    Ok(())
}

fn prune_stale_book_ir_core_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    live_entries: &[(i64, String)],
) -> Result<(usize, bool), DomainError> {
    if book_name.is_empty() {
        return Ok((0, false));
    }

    let live_set: HashSet<(i64, &str)> = live_entries
        .iter()
        .map(|(uid, sha)| (*uid, sha.as_str()))
        .collect();
    let live_uid_set: HashSet<i64> = live_entries.iter().map(|(uid, _)| *uid).collect();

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

    let mut inbound_sources_to_invalidate = BTreeSet::<String>::new();
    let mut inbound_scope_views_to_invalidate = BTreeSet::<(String, String)>::new();
    let mut mutated_self = !stale_uids.is_empty();

    if !stale_uids.is_empty() {
        let mut del_aliases = tx
            .prepare_cached("DELETE FROM world_ir_entity_aliases WHERE book_name = ?1 AND uid = ?2")
            .map_err(|error| map_sqlite_error("Prepare prune world_ir_entity_aliases", error))?;
        let mut del_out_deps = tx
            .prepare_cached(
                "DELETE FROM world_ir_dependencies WHERE source_book = ?1 AND source_uid = ?2",
            )
            .map_err(|error| {
                map_sqlite_error("Prepare prune outbound world_ir_dependencies", error)
            })?;
        let mut find_in_dep_sources = tx
            .prepare_cached(
                "SELECT DISTINCT source_book, scope_hash
                 FROM world_ir_dependencies
                 WHERE target_book = ?1 AND target_uid = ?2 AND source_book != ?1",
            )
            .map_err(|error| {
                map_sqlite_error(
                    "Prepare find inbound dependent world_ir_book_graph_state sources",
                    error,
                )
            })?;
        let mut del_in_deps = tx
            .prepare_cached(
                "DELETE FROM world_ir_dependencies WHERE target_book = ?1 AND target_uid = ?2",
            )
            .map_err(|error| {
                map_sqlite_error("Prepare prune inbound world_ir_dependencies", error)
            })?;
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
            del_aliases
                .execute(params![book_name, uid])
                .map_err(|error| map_sqlite_error("Prune world_ir_entity_aliases row", error))?;
            del_out_deps
                .execute(params![book_name, uid])
                .map_err(|error| {
                    map_sqlite_error("Prune outbound world_ir_dependencies row", error)
                })?;
            // Only remove inbound cross-book edges targeting `uid` when the UID itself was removed
            // from the book (not merely modified in place with a new content_sha256). Record
            // affected source books & scope views BEFORE removing those inbound edges.
            if !live_uid_set.contains(uid) {
                let rows = find_in_dep_sources
                    .query_map(params![book_name, uid], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|error| {
                        map_sqlite_error(
                            "Query inbound dependent world_ir_book_graph_state sources",
                            error,
                        )
                    })?;
                for row in rows {
                    let (source_book, scope_hash) = row.map_err(|error| {
                        map_sqlite_error(
                            "Read inbound dependent world_ir_book_graph_state source",
                            error,
                        )
                    })?;
                    if !scope_hash.is_empty() {
                        inbound_scope_views_to_invalidate.insert((source_book.clone(), scope_hash));
                    }
                    inbound_sources_to_invalidate.insert(source_book);
                }
                del_in_deps
                    .execute(params![book_name, uid])
                    .map_err(|error| {
                        map_sqlite_error("Prune inbound world_ir_dependencies row", error)
                    })?;
            }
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

    // Sweep any orphaned units, triples, aliases, or dependency edges lacking a live parent entry.
    let mut orphan_deleted_self = 0usize;
    orphan_deleted_self += tx
        .execute(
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

    orphan_deleted_self += tx
        .execute(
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

    orphan_deleted_self += tx
        .execute(
            "DELETE FROM world_ir_entity_aliases
             WHERE book_name = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM world_ir_entries e
                   WHERE e.book_name = world_ir_entity_aliases.book_name
                     AND e.uid = world_ir_entity_aliases.uid
               )",
            [book_name],
        )
        .map_err(|error| map_sqlite_error("Prune orphan world_ir_entity_aliases", error))?;

    orphan_deleted_self += tx
        .execute(
            "DELETE FROM world_ir_dependencies
             WHERE source_book = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM world_ir_entries e
                   WHERE e.book_name = world_ir_dependencies.source_book
                     AND e.uid = world_ir_dependencies.source_uid
               )",
            [book_name],
        )
        .map_err(|error| map_sqlite_error("Prune orphan outbound world_ir_dependencies", error))?;

    if live_uid_set.is_empty() {
        let orphan_in_sources: Vec<(String, String)> = query_vec(
            tx,
            "SELECT DISTINCT source_book, scope_hash
             FROM world_ir_dependencies
             WHERE target_book = ?1 AND source_book != ?1",
            [book_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
            [
                "Prepare read orphan inbound dependent sources",
                "Query orphan inbound dependent sources",
                "Read orphan inbound dependent source row",
            ],
        )?;
        for (source_book, scope_hash) in orphan_in_sources {
            if !scope_hash.is_empty() {
                inbound_scope_views_to_invalidate.insert((source_book.clone(), scope_hash));
            }
            inbound_sources_to_invalidate.insert(source_book);
        }
        tx.execute(
            "DELETE FROM world_ir_dependencies WHERE target_book = ?1",
            [book_name],
        )
        .map_err(|error| map_sqlite_error("Prune orphan inbound world_ir_dependencies", error))?;
    } else {
        let orphan_target_uids: Vec<i64> = query_vec(
            tx,
            "SELECT DISTINCT target_uid
             FROM world_ir_dependencies
             WHERE target_book = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM world_ir_entries e
                   WHERE e.book_name = world_ir_dependencies.target_book
                     AND e.uid = world_ir_dependencies.target_uid
               )",
            [book_name],
            |row| row.get(0),
            [
                "Prepare read orphan inbound world_ir_dependencies",
                "Query orphan inbound world_ir_dependencies",
                "Read orphan inbound world_ir_dependencies row",
            ],
        )?;
        let removable_targets: Vec<i64> = orphan_target_uids
            .into_iter()
            .filter(|uid| !live_uid_set.contains(uid))
            .collect();
        if !removable_targets.is_empty() {
            let mut find_orphan_in_sources = tx
                .prepare_cached(
                    "SELECT DISTINCT source_book, scope_hash
                     FROM world_ir_dependencies
                     WHERE target_book = ?1 AND target_uid = ?2",
                )
                .map_err(|error| {
                    map_sqlite_error(
                        "Prepare find orphan inbound dependent world_ir_book_graph_state sources",
                        error,
                    )
                })?;
            let mut del_orphan_in = tx
                .prepare_cached(
                    "DELETE FROM world_ir_dependencies WHERE target_book = ?1 AND target_uid = ?2",
                )
                .map_err(|error| {
                    map_sqlite_error("Prepare delete orphan inbound world_ir_dependencies", error)
                })?;
            for uid in removable_targets {
                let rows = find_orphan_in_sources
                    .query_map(params![book_name, uid], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|error| {
                        map_sqlite_error(
                            "Query orphan inbound dependent world_ir_book_graph_state sources",
                            error,
                        )
                    })?;
                for row in rows {
                    let (source_book, scope_hash) = row.map_err(|error| {
                        map_sqlite_error(
                            "Read orphan inbound dependent world_ir_book_graph_state source",
                            error,
                        )
                    })?;
                    if source_book == book_name {
                        mutated_self = true;
                    } else {
                        if !scope_hash.is_empty() {
                            inbound_scope_views_to_invalidate
                                .insert((source_book.clone(), scope_hash));
                        }
                        inbound_sources_to_invalidate.insert(source_book);
                    }
                }
                del_orphan_in
                    .execute(params![book_name, uid])
                    .map_err(|error| {
                        map_sqlite_error("Delete orphan inbound world_ir_dependencies row", error)
                    })?;
            }
        }
    }

    for source_book in &inbound_sources_to_invalidate {
        invalidate_book_graph_state_if_referencing_in_tx(tx, source_book, book_name)?;
    }
    for (source_book, scope_hash) in &inbound_scope_views_to_invalidate {
        invalidate_specific_book_scope_view_in_tx(tx, source_book, scope_hash)?;
    }

    if orphan_deleted_self > 0 {
        mutated_self = true;
    }

    Ok((stale_uids.len(), mutated_self))
}

/// Removes compiled IR rows for `book_name` whose `(uid, content_sha256)` pair is no longer
/// present in `live_entries`, cleaning up `world_ir_entries`, `world_ir_units` (and FTS5),
/// and `world_ir_triples` atomically. Returns the number of pruned `world_ir_entries` rows.
pub fn prune_stale_book_ir_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    live_entries: &[(i64, String)],
) -> Result<usize, DomainError> {
    let (pruned, mutated_self) = prune_stale_book_ir_core_in_tx(tx, book_name, live_entries)?;
    if mutated_self {
        invalidate_book_graph_state_in_tx(tx, book_name)?;
    }
    Ok(pruned)
}

fn verify_world_book_revision_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    expected_book_revision: Option<i64>,
    operation: &str,
) -> Result<Option<i64>, DomainError> {
    let actual_rev: Option<i64> = tx
        .query_row(
            "SELECT revision FROM world_books WHERE name = ?1",
            [book_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error(&format!("Read world_books revision for {operation}"), error)
        })?;

    match (expected_book_revision, actual_rev) {
        (None, None) => Ok(None),
        (None, Some(actual)) => Err(DomainError::Conflict(format!(
            "world book '{book_name}' was created concurrently (expected absent, found revision {actual})"
        ))),
        (Some(expected), None) => Err(DomainError::Conflict(format!(
            "world book '{book_name}' was deleted concurrently (expected revision {expected})"
        ))),
        (Some(expected), Some(actual)) if expected != actual => {
            Err(DomainError::Conflict(format!(
                "world book '{book_name}' revision changed ({expected} -> {actual}) before {operation}"
            )))
        }
        (Some(_), Some(actual)) => Ok(Some(actual)),
    }
}

#[derive(Clone, Copy)]
enum DependencyScopeConstraint {
    Any,
    IntraOnly,
    CrossOnly,
}

fn validate_entity_aliases(
    book_name: &str,
    aliases: &[CompiledEntityAlias],
) -> Result<(), DomainError> {
    for alias in aliases {
        if alias.book_name != book_name {
            return Err(DomainError::InvalidData(format!(
                "CompiledEntityAlias owner (`{}`#{}) does not match target book `{book_name}`",
                alias.book_name, alias.uid
            )));
        }
        if alias.alias_norm.trim().is_empty() {
            return Err(DomainError::InvalidData(format!(
                "CompiledEntityAlias.alias_norm must not be empty for {}#{}",
                alias.book_name, alias.uid
            )));
        }
    }
    Ok(())
}

fn validate_dependency_edges(
    book_name: &str,
    dependencies: &[CompiledDependencyEdge],
    constraint: DependencyScopeConstraint,
) -> Result<(), DomainError> {
    for edge in dependencies {
        if edge.source_book != book_name {
            return Err(DomainError::InvalidData(format!(
                "CompiledDependencyEdge source_book (`{}`#{}) does not match target book `{book_name}`",
                edge.source_book, edge.source_uid
            )));
        }
        if edge.target_book.trim().is_empty() {
            return Err(DomainError::InvalidData(format!(
                "CompiledDependencyEdge.target_book must not be empty for {}#{}",
                edge.source_book, edge.source_uid
            )));
        }
        match constraint {
            DependencyScopeConstraint::Any => {}
            DependencyScopeConstraint::IntraOnly => {
                if edge.target_book != book_name {
                    return Err(DomainError::InvalidData(format!(
                        "Intra-book CompiledDependencyEdge target_book (`{}`) must match `{book_name}`",
                        edge.target_book
                    )));
                }
            }
            DependencyScopeConstraint::CrossOnly => {
                if edge.target_book == book_name {
                    return Err(DomainError::InvalidData(format!(
                        "Cross-book CompiledDependencyEdge target_book (`{}`) must differ from `{book_name}`",
                        edge.target_book
                    )));
                }
            }
        }
        if !edge.confidence.is_finite() {
            return Err(DomainError::InvalidData(format!(
                "CompiledDependencyEdge.confidence must be finite for {}#{}, got {}",
                edge.source_book, edge.source_uid, edge.confidence
            )));
        }
        if !edge.activation_confidence.is_finite() {
            return Err(DomainError::InvalidData(format!(
                "CompiledDependencyEdge.activation_confidence must be finite for {}#{}, got {}",
                edge.source_book, edge.source_uid, edge.activation_confidence
            )));
        }
    }
    Ok(())
}

fn replace_book_aliases_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    aliases: &[CompiledEntityAlias],
) -> Result<(), DomainError> {
    tx.execute(
        "DELETE FROM world_ir_entity_aliases WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete prior world_ir_entity_aliases for book", error))?;

    if aliases.is_empty() {
        return Ok(());
    }

    let mut insert_alias = tx
        .prepare_cached(
            "INSERT INTO world_ir_entity_aliases (
                book_name, uid, unit_id, canonical_name, alias_raw, alias_norm, alias_source
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(book_name, uid, unit_id, alias_norm) DO UPDATE SET
                canonical_name = excluded.canonical_name,
                alias_raw = excluded.alias_raw,
                alias_source = excluded.alias_source",
        )
        .map_err(|error| map_sqlite_error("Prepare insert world_ir_entity_aliases", error))?;

    for alias in aliases {
        insert_alias
            .execute(params![
                alias.book_name,
                alias.uid,
                alias.unit_id,
                alias.canonical_name,
                alias.alias_raw,
                alias.alias_norm,
                alias.alias_source,
            ])
            .map_err(|error| map_sqlite_error("Insert world_ir_entity_aliases row", error))?;
    }
    Ok(())
}

fn insert_dependencies_for_scope_in_tx(
    tx: &Transaction<'_>,
    dependencies: &[&CompiledDependencyEdge],
    scope_hash: &str,
) -> Result<(), DomainError> {
    if dependencies.is_empty() {
        return Ok(());
    }

    // Deduplicate by logical unit-to-unit edge key keeping highest (confidence, activation_confidence).
    let mut deduped = HashMap::<
        (
            i64,
            &str,
            &str,
            i64,
            &str,
            DependencyRelation,
            DependencyPolarity,
        ),
        &CompiledDependencyEdge,
    >::new();
    for &edge in dependencies {
        let key = (
            edge.source_uid,
            edge.source_unit_id.as_str(),
            edge.target_book.as_str(),
            edge.target_uid,
            edge.target_unit_id.as_str(),
            edge.relation,
            edge.polarity,
        );
        deduped
            .entry(key)
            .and_modify(|existing| {
                let better = edge
                    .confidence
                    .total_cmp(&existing.confidence)
                    .then_with(|| {
                        edge.activation_confidence
                            .total_cmp(&existing.activation_confidence)
                    })
                    .is_gt();
                if better {
                    *existing = edge;
                }
            })
            .or_insert(edge);
    }

    let mut ordered_edges: Vec<&CompiledDependencyEdge> = deduped.into_values().collect();
    ordered_edges.sort_by(|a, b| {
        a.source_uid
            .cmp(&b.source_uid)
            .then_with(|| b.confidence.total_cmp(&a.confidence))
            .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
            .then_with(|| a.target_book.cmp(&b.target_book))
            .then_with(|| a.target_uid.cmp(&b.target_uid))
            .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            .then_with(|| a.source_unit_id.cmp(&b.source_unit_id))
            .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
            .then_with(|| a.polarity.as_str().cmp(b.polarity.as_str()))
    });

    let mut insert_dep = tx
        .prepare_cached(
            "INSERT INTO world_ir_dependencies (
                source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                scope_hash, relation, polarity, confidence, activation_confidence,
                activation_condition, resolution_source, matched_mention
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )
        .map_err(|error| map_sqlite_error("Prepare insert world_ir_dependencies", error))?;

    for edge in ordered_edges {
        insert_dep
            .execute(params![
                edge.source_book,
                edge.source_uid,
                edge.source_unit_id,
                edge.target_book,
                edge.target_uid,
                edge.target_unit_id,
                scope_hash,
                edge.relation.as_str(),
                edge.polarity.as_str(),
                f64::from(edge.confidence),
                f64::from(edge.activation_confidence),
                edge.activation_condition,
                edge.resolution_source.as_str(),
                edge.matched_mention,
            ])
            .map_err(|error| map_sqlite_error("Insert world_ir_dependencies row", error))?;
    }
    Ok(())
}

/// Enforces `MAX_CACHED_SCOPE_VIEWS_PER_BOOK` LRU cap for `book_name`, evicting oldest
/// `(book_name, scope_hash)` rows (excluding `protected_scope_hash`) from BOTH
/// `world_ir_book_scope_views` and `world_ir_dependencies` inside the same transaction while
/// never touching intra-book `scope_hash = ''` edges.
fn enforce_scope_view_lru_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    protected_scope_hash: &str,
) -> Result<usize, DomainError> {
    let total_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM world_ir_book_scope_views WHERE book_name = ?1",
            [book_name],
            |row| row.get(0),
        )
        .map_err(|error| map_sqlite_error("Count world_ir_book_scope_views for LRU", error))?;
    let max_allowed = usize_to_sqlite_i64(MAX_CACHED_SCOPE_VIEWS_PER_BOOK);
    if total_count <= max_allowed {
        return Ok(0);
    }

    let excess = total_count - max_allowed;
    let to_evict: Vec<String> = query_vec(
        tx,
        "SELECT scope_hash
         FROM world_ir_book_scope_views
         WHERE book_name = ?1 AND scope_hash != ?2
         ORDER BY last_used_at_ms ASC, scope_hash ASC
         LIMIT ?3",
        params![book_name, protected_scope_hash, excess],
        |row| row.get(0),
        [
            "Prepare select LRU evicted world_ir_book_scope_views",
            "Query select LRU evicted world_ir_book_scope_views",
            "Read LRU evicted world_ir_book_scope_views row",
        ],
    )?;
    if to_evict.is_empty() {
        return Ok(0);
    }

    let mut del_view = tx
        .prepare_cached(
            "DELETE FROM world_ir_book_scope_views WHERE book_name = ?1 AND scope_hash = ?2",
        )
        .map_err(|error| map_sqlite_error("Prepare evict world_ir_book_scope_views", error))?;
    let mut del_deps = tx
        .prepare_cached(
            "DELETE FROM world_ir_dependencies WHERE source_book = ?1 AND scope_hash = ?2",
        )
        .map_err(|error| {
            map_sqlite_error("Prepare evict world_ir_dependencies for scope", error)
        })?;

    for evicted_hash in &to_evict {
        del_view
            .execute(params![book_name, evicted_hash])
            .map_err(|error| map_sqlite_error("Evict world_ir_book_scope_views row", error))?;
        if !evicted_hash.is_empty() {
            del_deps
                .execute(params![book_name, evicted_hash])
                .map_err(|error| {
                    map_sqlite_error("Evict world_ir_dependencies rows for scope", error)
                })?;
        }
    }
    Ok(to_evict.len())
}

fn replace_book_semantic_graph_core_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    expected_book_revision: Option<i64>,
    expected_graph_generation: Option<i64>,
    aliases: &[CompiledEntityAlias],
    dependencies: &[CompiledDependencyEdge],
    graph_state: Option<&CompiledBookGraphState>,
) -> Result<i64, DomainError> {
    if book_name.trim().is_empty() {
        return Err(DomainError::InvalidData(
            "replace_book_semantic_graph book_name must not be empty".to_string(),
        ));
    }

    if let Some(state) = graph_state
        && state.book_name != book_name
    {
        return Err(DomainError::InvalidData(format!(
            "CompiledBookGraphState book_name (`{}`) does not match target book `{book_name}`",
            state.book_name
        )));
    }

    validate_entity_aliases(book_name, aliases)?;
    validate_dependency_edges(book_name, dependencies, DependencyScopeConstraint::Any)?;

    let _actual_rev = verify_world_book_revision_in_tx(
        tx,
        book_name,
        expected_book_revision,
        "semantic graph publish",
    )?;

    let existing_state: Option<(i64, String)> = tx
        .query_row(
            "SELECT graph_generation, scope_books_json FROM world_ir_book_graph_state WHERE book_name = ?1",
            [book_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error("Read world_ir_book_graph_state generation for CAS", error)
        })?;
    let current_gen = existing_state.as_ref().map(|(g, _)| *g).unwrap_or(0);

    if let Some(expected_gen) = expected_graph_generation
        && current_gen != expected_gen
    {
        return Err(DomainError::Conflict(format!(
            "world_ir_book_graph_state generation conflict for '{book_name}': expected {expected_gen}, current {current_gen}"
        )));
    }

    let next_gen = current_gen.saturating_add(1);

    let mut intra_deps = Vec::<&CompiledDependencyEdge>::new();
    let mut cross_deps = Vec::<&CompiledDependencyEdge>::new();
    for edge in dependencies {
        if edge.target_book == book_name {
            intra_deps.push(edge);
        } else {
            cross_deps.push(edge);
        }
    }

    replace_book_aliases_in_tx(tx, book_name, aliases)?;

    if let Some(state) = graph_state {
        let canonical_scope = canonical_scope_books_with_owner(book_name, &state.scope_books);
        let scope_hash = compute_scope_hash(&canonical_scope);
        let scope_books_json = serde_json::to_string(&canonical_scope).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to serialize scope_books for book `{book_name}`: {error}"
            ))
        })?;

        tx.execute(
            "DELETE FROM world_ir_dependencies WHERE source_book = ?1 AND scope_hash IN ('', ?2)",
            params![book_name, scope_hash],
        )
        .map_err(|error| {
            map_sqlite_error(
                "Delete prior intra/scoped world_ir_dependencies for book",
                error,
            )
        })?;

        insert_dependencies_for_scope_in_tx(tx, &intra_deps, "")?;
        insert_dependencies_for_scope_in_tx(tx, &cross_deps, &scope_hash)?;

        let current_scope_gen: i64 = tx
            .query_row(
                "SELECT graph_generation FROM world_ir_book_scope_views WHERE book_name = ?1 AND scope_hash = ?2",
                params![book_name, scope_hash],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| {
                map_sqlite_error("Read world_ir_book_scope_views generation for sync", error)
            })?
            .unwrap_or(0);
        let next_scope_gen =
            allocate_next_scope_generation_in_tx(tx, book_name, current_scope_gen)?;

        tx.execute(
            "INSERT INTO world_ir_book_graph_state (
                book_name, book_revision, graph_generation, graph_fingerprint,
                scope_books_json, vector_linked_model_profile, completed_at_ms,
                scope_generation_seq
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(book_name) DO UPDATE SET
                book_revision = excluded.book_revision,
                graph_generation = excluded.graph_generation,
                graph_fingerprint = excluded.graph_fingerprint,
                scope_books_json = excluded.scope_books_json,
                vector_linked_model_profile = excluded.vector_linked_model_profile,
                completed_at_ms = excluded.completed_at_ms,
                scope_generation_seq = MAX(
                    world_ir_book_graph_state.scope_generation_seq,
                    excluded.scope_generation_seq
                )",
            params![
                state.book_name,
                state.book_revision,
                next_gen,
                state.graph_fingerprint,
                scope_books_json,
                state.vector_linked_model_profile,
                state.completed_at_ms,
                next_scope_gen,
            ],
        )
        .map_err(|error| map_sqlite_error("Upsert world_ir_book_graph_state row", error))?;

        let last_used_at_ms = state.completed_at_ms.max(now_epoch_ms());

        tx.execute(
            "INSERT OR REPLACE INTO world_ir_book_scope_views (
                book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
                scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                book_name,
                scope_hash,
                state.book_revision,
                next_scope_gen,
                state.graph_fingerprint,
                scope_books_json,
                state.vector_linked_model_profile,
                state.completed_at_ms,
                last_used_at_ms,
            ],
        )
        .map_err(|error| map_sqlite_error("Sync world_ir_book_scope_views row", error))?;

        enforce_scope_view_lru_in_tx(tx, book_name, &scope_hash)?;
    } else {
        tx.execute(
            "DELETE FROM world_ir_dependencies WHERE source_book = ?1",
            [book_name],
        )
        .map_err(|error| map_sqlite_error("Delete prior world_ir_dependencies for book", error))?;

        insert_dependencies_for_scope_in_tx(tx, &intra_deps, "")?;
        if !cross_deps.is_empty() {
            let cross_scope_hash = if let Some((_, ref existing_scope_json)) = existing_state {
                let existing_scope: Vec<String> =
                    serde_json::from_str(existing_scope_json).unwrap_or_default();
                let canonical = canonical_scope_books_with_owner(book_name, &existing_scope);
                compute_scope_hash(&canonical)
            } else {
                let mut inferred_scope = vec![book_name.to_owned()];
                inferred_scope.extend(cross_deps.iter().map(|e| e.target_book.clone()));
                compute_scope_hash(&inferred_scope)
            };
            insert_dependencies_for_scope_in_tx(tx, &cross_deps, &cross_scope_hash)?;
        }

        invalidate_book_graph_state_in_tx(tx, book_name)?;
    }

    Ok(next_gen)
}

/// Atomically verifies `cas` preconditions (source book revision, sibling book revisions,
/// scope-view generation, and shared book graph generation/active scope whenever shared book
/// state is modified) inside the SAME SQLite write transaction before mutating any row.
///
/// Optionally replaces `world_ir_entity_aliases` and intra-book (`scope_hash = ''`) edges,
/// replaces cross-book edges for `scope_view.scope_hash`, upserts `world_ir_book_scope_views`
/// with a strictly monotonic book-level `graph_generation` (zero ABA across LRU eviction),
/// advances `world_ir_book_graph_state.graph_generation` whenever shared book state is modified,
/// and enforces bounded LRU eviction (`MAX_CACHED_SCOPE_VIEWS_PER_BOOK = 8`) in one transaction.
/// Returns the newly published monotonic `scope_view.graph_generation`.
#[allow(clippy::too_many_arguments)]
pub fn replace_book_scoped_semantic_graph_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    cas: &ScopedSemanticGraphCas,
    aliases: Option<&[CompiledEntityAlias]>,
    intra_dependencies: Option<&[CompiledDependencyEdge]>,
    cross_dependencies: &[CompiledDependencyEdge],
    scope_view: &CompiledBookScopeView,
    book_graph_state: Option<&CompiledBookGraphState>,
) -> Result<i64, DomainError> {
    if book_name.trim().is_empty() {
        return Err(DomainError::InvalidData(
            "replace_book_scoped_semantic_graph book_name must not be empty".to_string(),
        ));
    }
    if scope_view.book_name != book_name {
        return Err(DomainError::InvalidData(format!(
            "CompiledBookScopeView.book_name (`{}`) does not match target book `{book_name}`",
            scope_view.book_name
        )));
    }
    if scope_view.scope_hash.trim().is_empty() {
        return Err(DomainError::InvalidData(format!(
            "CompiledBookScopeView.scope_hash must not be empty for book `{book_name}`"
        )));
    }
    let canonical_scope = canonical_scope_books_with_owner(book_name, &scope_view.scope_books);
    let expected_hash = compute_scope_hash(&canonical_scope);
    if expected_hash != scope_view.scope_hash {
        return Err(DomainError::InvalidData(format!(
            "CompiledBookScopeView.scope_hash (`{}`) does not match canonical scope_books hash (`{expected_hash}`) for book `{book_name}`",
            scope_view.scope_hash
        )));
    }

    if let Some(gs) = book_graph_state
        && gs.book_name != book_name
    {
        return Err(DomainError::InvalidData(format!(
            "CompiledBookGraphState.book_name (`{}`) does not match target book `{book_name}`",
            gs.book_name
        )));
    }

    let mutates_shared_graph =
        aliases.is_some() || intra_dependencies.is_some() || book_graph_state.is_some();
    if mutates_shared_graph && cas.expected_book_graph_generation.is_none() {
        return Err(DomainError::InvalidData(
            "expected_book_graph_generation is required when mutating shared aliases, intra-book edges, or book_graph_state".to_string(),
        ));
    }

    if let Some(alias_rows) = aliases {
        validate_entity_aliases(book_name, alias_rows)?;
    }
    if let Some(intra_rows) = intra_dependencies {
        validate_dependency_edges(book_name, intra_rows, DependencyScopeConstraint::IntraOnly)?;
    }
    validate_dependency_edges(
        book_name,
        cross_dependencies,
        DependencyScopeConstraint::CrossOnly,
    )?;

    // 1. Source book revision CAS.
    let _actual_rev = verify_world_book_revision_in_tx(
        tx,
        book_name,
        cas.expected_book_revision,
        "scoped semantic graph publish",
    )?;

    // 2. Sibling books revision CAS inside the SAME write transaction (eliminates P1-01 TOCTOU).
    for (sib_book, exp_rev) in &cas.expected_sibling_revisions {
        if sib_book.trim().is_empty() {
            return Err(DomainError::InvalidData(
                "expected_sibling_revisions contains empty sibling book name".to_string(),
            ));
        }
        let actual_rev: Option<i64> = tx
            .query_row(
                "SELECT revision FROM world_books WHERE name = ?1",
                [sib_book.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| {
                map_sqlite_error(
                    "Read sibling world_books revision for scoped semantic graph CAS",
                    error,
                )
            })?;
        if actual_rev != *exp_rev {
            return Err(DomainError::Conflict(format!(
                "Sibling book `{sib_book}` revision conflict while publishing `{book_name}` scope `{}`: expected {exp_rev:?}, actual {actual_rev:?}",
                scope_view.scope_hash
            )));
        }
    }

    // 3. Scope generation CAS.
    let current_scope_gen: i64 = tx
        .query_row(
            "SELECT graph_generation FROM world_ir_book_scope_views WHERE book_name = ?1 AND scope_hash = ?2",
            params![book_name, scope_view.scope_hash],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error("Read world_ir_book_scope_views generation for CAS", error)
        })?
        .unwrap_or(0);

    if let Some(expected_gen) = cas.expected_scope_generation
        && current_scope_gen != expected_gen
    {
        return Err(DomainError::Conflict(format!(
            "world_ir_book_scope_views generation conflict for ('{book_name}', '{}'): expected {expected_gen}, current {current_scope_gen}",
            scope_view.scope_hash
        )));
    }

    // 4. Shared book graph state CAS (generation + optional active scope_books pointer).
    let existing_book_state: Option<(i64, String)> = tx
        .query_row(
            "SELECT graph_generation, scope_books_json
             FROM world_ir_book_graph_state
             WHERE book_name = ?1",
            [book_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error(
                "Read world_ir_book_graph_state generation and active scope for CAS",
                error,
            )
        })?;
    let (current_book_gen, current_active_scope_json) = existing_book_state
        .as_ref()
        .map(|(g, s)| (*g, s.as_str()))
        .unwrap_or((0, "[]"));

    if let Some(exp_book_gen) = cas.expected_book_graph_generation
        && current_book_gen != exp_book_gen
    {
        return Err(DomainError::Conflict(format!(
            "world_ir_book_graph_state generation conflict for '{book_name}': expected {exp_book_gen}, current {current_book_gen}"
        )));
    }

    if book_graph_state.is_some()
        && let Some(ref exp_active_scope) = cas.expected_active_scope_books
    {
        let expected_canonical = if exp_active_scope.iter().any(|name| !name.trim().is_empty()) {
            canonical_scope_books_with_owner(book_name, exp_active_scope)
        } else {
            Vec::new()
        };
        let current_parsed: Vec<String> =
            serde_json::from_str(current_active_scope_json).unwrap_or_default();
        let current_canonical = if current_parsed.iter().any(|name| !name.trim().is_empty()) {
            canonical_scope_books_with_owner(book_name, &current_parsed)
        } else {
            Vec::new()
        };
        if current_canonical != expected_canonical {
            return Err(DomainError::Conflict(format!(
                "world_ir_book_graph_state active scope_books conflict for '{book_name}': expected {expected_canonical:?}, current {current_canonical:?}"
            )));
        }
    }

    // All CAS preconditions succeeded — allocate book-level monotonic scope generation (zero ABA).
    let next_scope_gen = allocate_next_scope_generation_in_tx(tx, book_name, current_scope_gen)?;

    if let Some(alias_rows) = aliases {
        replace_book_aliases_in_tx(tx, book_name, alias_rows)?;
    }

    if let Some(intra_rows) = intra_dependencies {
        tx.execute(
            "DELETE FROM world_ir_dependencies WHERE source_book = ?1 AND scope_hash = ''",
            [book_name],
        )
        .map_err(|error| {
            map_sqlite_error("Delete prior intra-book world_ir_dependencies", error)
        })?;
        let intra_refs: Vec<&CompiledDependencyEdge> = intra_rows.iter().collect();
        insert_dependencies_for_scope_in_tx(tx, &intra_refs, "")?;
    }

    tx.execute(
        "DELETE FROM world_ir_dependencies WHERE source_book = ?1 AND scope_hash = ?2",
        params![book_name, scope_view.scope_hash],
    )
    .map_err(|error| map_sqlite_error("Delete prior scoped world_ir_dependencies", error))?;
    let cross_refs: Vec<&CompiledDependencyEdge> = cross_dependencies.iter().collect();
    insert_dependencies_for_scope_in_tx(tx, &cross_refs, &scope_view.scope_hash)?;

    let scope_books_json = serde_json::to_string(&canonical_scope).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to serialize scope_books for book `{book_name}`: {error}"
        ))
    })?;
    let last_used_at_ms = scope_view.last_used_at_ms.max(now_epoch_ms());

    tx.execute(
        "INSERT OR REPLACE INTO world_ir_book_scope_views (
            book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
            scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            book_name,
            scope_view.scope_hash,
            scope_view.book_revision,
            next_scope_gen,
            scope_view.graph_fingerprint,
            scope_books_json,
            scope_view.vector_linked_model_profile,
            scope_view.completed_at_ms,
            last_used_at_ms,
        ],
    )
    .map_err(|error| map_sqlite_error("Upsert world_ir_book_scope_views row", error))?;

    if mutates_shared_graph {
        let next_book_gen = current_book_gen.saturating_add(1);
        if let Some(gs) = book_graph_state {
            let gs_canonical_scope = canonical_scope_books_with_owner(book_name, &gs.scope_books);
            let gs_scope_json = serde_json::to_string(&gs_canonical_scope).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to serialize book_graph_state scope_books for `{book_name}`: {error}"
                ))
            })?;
            tx.execute(
                "INSERT INTO world_ir_book_graph_state (
                    book_name, book_revision, graph_generation, graph_fingerprint,
                    scope_books_json, vector_linked_model_profile, completed_at_ms,
                    scope_generation_seq
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(book_name) DO UPDATE SET
                    book_revision = excluded.book_revision,
                    graph_generation = excluded.graph_generation,
                    graph_fingerprint = excluded.graph_fingerprint,
                    scope_books_json = excluded.scope_books_json,
                    vector_linked_model_profile = excluded.vector_linked_model_profile,
                    completed_at_ms = excluded.completed_at_ms,
                    scope_generation_seq = MAX(
                        world_ir_book_graph_state.scope_generation_seq,
                        excluded.scope_generation_seq
                    )",
                params![
                    gs.book_name,
                    gs.book_revision,
                    next_book_gen,
                    gs.graph_fingerprint,
                    gs_scope_json,
                    gs.vector_linked_model_profile,
                    gs.completed_at_ms,
                    next_scope_gen,
                ],
            )
            .map_err(|error| map_sqlite_error("Upsert world_ir_book_graph_state row", error))?;
        } else {
            tx.execute(
                "UPDATE world_ir_book_graph_state
                 SET graph_generation = ?2,
                     scope_generation_seq = MAX(scope_generation_seq, ?3)
                 WHERE book_name = ?1",
                params![book_name, next_book_gen, next_scope_gen],
            )
            .map_err(|error| {
                map_sqlite_error(
                    "Advance world_ir_book_graph_state.graph_generation for shared graph mutation",
                    error,
                )
            })?;
        }
    }

    enforce_scope_view_lru_in_tx(tx, book_name, &scope_view.scope_hash)?;

    Ok(next_scope_gen)
}

/// Opens a single `IMMEDIATE` write transaction and runs
/// [`replace_book_scoped_semantic_graph_in_tx`]. Returns the newly published monotonic
/// `scope_view.graph_generation`.
#[allow(clippy::too_many_arguments)]
pub fn replace_book_scoped_semantic_graph(
    conn: &mut Connection,
    book_name: &str,
    cas: &ScopedSemanticGraphCas,
    aliases: Option<&[CompiledEntityAlias]>,
    intra_dependencies: Option<&[CompiledDependencyEdge]>,
    cross_dependencies: &[CompiledDependencyEdge],
    scope_view: &CompiledBookScopeView,
    book_graph_state: Option<&CompiledBookGraphState>,
) -> Result<i64, DomainError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| map_sqlite_error("Begin replace_book_scoped_semantic_graph tx", error))?;
    let next_gen = replace_book_scoped_semantic_graph_in_tx(
        &tx,
        book_name,
        cas,
        aliases,
        intra_dependencies,
        cross_dependencies,
        scope_view,
        book_graph_state,
    )?;
    tx.commit()
        .map_err(|error| map_sqlite_error("Commit replace_book_scoped_semantic_graph tx", error))?;
    Ok(next_gen)
}

/// Atomically verifies `world_books.revision == expected_book_revision`, deletes prior
/// `world_ir_entity_aliases` and outbound `world_ir_dependencies` rows for `book_name`, inserts
/// replacement aliases and edges, and invalidates any existing `world_ir_book_graph_state` row
/// monotonically (since no explicit completion state was provided).
pub fn replace_book_semantic_graph_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    expected_book_revision: Option<i64>,
    aliases: &[CompiledEntityAlias],
    dependencies: &[CompiledDependencyEdge],
) -> Result<(), DomainError> {
    replace_book_semantic_graph_core_in_tx(
        tx,
        book_name,
        expected_book_revision,
        None,
        aliases,
        dependencies,
        None,
    )?;
    Ok(())
}

/// Atomically verifies `world_books.revision == expected_book_revision` and optional
/// `expected_graph_generation` (graph-level CAS), replaces a book's `world_ir_entity_aliases` and
/// outbound `world_ir_dependencies`, and records `graph_state` in `world_ir_book_graph_state` with
/// the newly incremented monotonic `graph_generation` inside one active write transaction.
/// Returns the newly published `graph_generation`.
pub fn replace_book_semantic_graph_with_state_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    expected_book_revision: Option<i64>,
    expected_graph_generation: Option<i64>,
    aliases: &[CompiledEntityAlias],
    dependencies: &[CompiledDependencyEdge],
    graph_state: &CompiledBookGraphState,
) -> Result<i64, DomainError> {
    replace_book_semantic_graph_core_in_tx(
        tx,
        book_name,
        expected_book_revision,
        expected_graph_generation,
        aliases,
        dependencies,
        Some(graph_state),
    )
}

/// Opens a single `IMMEDIATE` write transaction and runs [`replace_book_semantic_graph_in_tx`].
pub fn replace_book_semantic_graph(
    conn: &mut Connection,
    book_name: &str,
    expected_book_revision: Option<i64>,
    aliases: &[CompiledEntityAlias],
    dependencies: &[CompiledDependencyEdge],
) -> Result<(), DomainError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| map_sqlite_error("Begin replace_book_semantic_graph tx", error))?;
    replace_book_semantic_graph_in_tx(
        &tx,
        book_name,
        expected_book_revision,
        aliases,
        dependencies,
    )?;
    tx.commit()
        .map_err(|error| map_sqlite_error("Commit replace_book_semantic_graph tx", error))?;
    Ok(())
}

/// Opens a single `IMMEDIATE` write transaction and runs
/// [`replace_book_semantic_graph_with_state_in_tx`]. Returns the newly published monotonic
/// `graph_generation`.
pub fn replace_book_semantic_graph_with_state(
    conn: &mut Connection,
    book_name: &str,
    expected_book_revision: Option<i64>,
    expected_graph_generation: Option<i64>,
    aliases: &[CompiledEntityAlias],
    dependencies: &[CompiledDependencyEdge],
    graph_state: &CompiledBookGraphState,
) -> Result<i64, DomainError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| {
            map_sqlite_error("Begin replace_book_semantic_graph_with_state tx", error)
        })?;
    let next_gen = replace_book_semantic_graph_with_state_in_tx(
        &tx,
        book_name,
        expected_book_revision,
        expected_graph_generation,
        aliases,
        dependencies,
        graph_state,
    )?;
    tx.commit().map_err(|error| {
        map_sqlite_error("Commit replace_book_semantic_graph_with_state tx", error)
    })?;
    Ok(next_gen)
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

    let actual_rev =
        verify_world_book_revision_in_tx(tx, book_name, expected_book_revision, "IR publish")?;

    let (pruned, mutated_self) = prune_stale_book_ir_core_in_tx(tx, book_name, live_entries)?;
    for bundle in bundles {
        upsert_compiled_entry_bundle_core_in_tx(tx, bundle)?;
    }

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

    if mutated_self
        || !bundles.is_empty()
        || matches!(manifest, BookManifestUpdate::Delete)
        || actual_rev.is_none()
    {
        invalidate_book_graph_state_in_tx(tx, book_name)?;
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

/// Deletes all derived IR rows (entity aliases, dependency edges, graph completion state,
/// triples, units + FTS, entries, and manifest) for `book_name`, and invalidates the
/// semantic-graph completion state of any other book whose edges targeted `book_name`.
pub fn delete_book_ir_in_tx(tx: &Transaction<'_>, book_name: &str) -> Result<(), DomainError> {
    if book_name.is_empty() {
        return Ok(());
    }
    // Invalidate inbound dependent source books BEFORE deleting `world_ir_dependencies`.
    invalidate_inbound_dependent_book_graph_states_in_tx(tx, book_name)?;
    delete_book_graph_state_in_tx(tx, book_name)?;
    tx.execute(
        "DELETE FROM world_ir_entity_aliases WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete world_ir_entity_aliases for book", error))?;
    tx.execute(
        "DELETE FROM world_ir_dependencies WHERE source_book = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete outbound world_ir_dependencies for book", error))?;
    tx.execute(
        "DELETE FROM world_ir_dependencies WHERE target_book = ?1",
        [book_name],
    )
    .map_err(|error| map_sqlite_error("Delete inbound world_ir_dependencies for book", error))?;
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

struct PreparedSourceTerm {
    raw: String,
    lower: String,
    char_len: usize,
}

fn prepare_source_fts_terms(terms: &[String]) -> Vec<PreparedSourceTerm> {
    let mut prepared = Vec::<PreparedSourceTerm>::new();
    let mut seen = HashSet::<String>::new();
    for raw_term in terms {
        let cleaned_owned: String = raw_term
            .trim()
            .chars()
            .filter(|ch| !ch.is_control())
            .collect();
        let cleaned = cleaned_owned.trim();
        let char_len = cleaned.chars().count();
        if !(MIN_SOURCE_FTS_TERM_CHARS..=MAX_SOURCE_FTS_TERM_CHARS).contains(&char_len) {
            continue;
        }
        let lower = cleaned.to_lowercase();
        if lower.is_empty() || !seen.insert(lower.clone()) {
            continue;
        }
        prepared.push(PreparedSourceTerm {
            raw: cleaned.to_owned(),
            lower,
            char_len,
        });
        if prepared.len() >= MAX_SOURCE_FTS_TERMS {
            break;
        }
    }
    prepared
}

fn build_source_content_fts_expr(terms: &[PreparedSourceTerm]) -> String {
    if terms.len() == 1 {
        format!("content : \"{}\"", terms[0].raw.replace('"', "\"\""))
    } else {
        let mut expr = String::from("content : (");
        for (idx, term) in terms.iter().enumerate() {
            if idx > 0 {
                expr.push_str(" OR ");
            }
            expr.push('"');
            expr.push_str(&term.raw.replace('"', "\"\""));
            expr.push('"');
        }
        expr.push(')');
        expr
    }
}

fn build_scoped_source_entry_count_sql(book_placeholders: &str) -> String {
    format!(
        "SELECT COUNT(*)
         FROM world_entries
         WHERE book_name IN ({book_placeholders})
           AND disabled = 0"
    )
}

fn build_scoped_source_fts_sql(book_placeholders: &str, limit_placeholder: usize) -> String {
    format!(
        "WITH bounds AS (
             SELECT MIN(id) AS min_id, MAX(id) AS max_id
             FROM world_entries
             WHERE book_name IN ({book_placeholders})
               AND disabled = 0
         )
         SELECT e.id, e.book_name, e.uid, e.content_sha256,
                bm25(world_entries_fts, 0.0, 0.0, 0.0, 1.0) AS fts_bm25
         FROM bounds
         CROSS JOIN world_entries_fts
         CROSS JOIN world_entries e ON e.id = world_entries_fts.rowid
         CROSS JOIN world_ir_entries ir
           ON ir.book_name = e.book_name
          AND ir.uid = e.uid
         WHERE bounds.min_id IS NOT NULL
           AND world_entries_fts MATCH ?1
           AND world_entries_fts.rowid BETWEEN bounds.min_id AND bounds.max_id
           AND e.book_name IN ({book_placeholders})
           AND e.disabled = 0
           AND ir.content_sha256 = e.content_sha256
           AND ir.audience = 'foreground'
           AND ir.role_kind NOT IN ('executable', 'asset_component')
           AND (ir.guarded_external_predicate IS NULL OR TRIM(ir.guarded_external_predicate) = '')
           AND ir.requires_runtime_eval = 0
         ORDER BY fts_bm25 ASC, e.book_name ASC, e.uid ASC
         LIMIT ?{limit_placeholder}"
    )
}

/// Lowercases `text` while recording, for each byte index in the lowercased output (plus a
/// trailing sentinel), the corresponding valid UTF-8 byte boundary in `text`.
fn lowercase_with_orig_byte_map(text: &str) -> (String, Vec<usize>) {
    let mut lower = String::with_capacity(text.len());
    let mut orig_offsets = Vec::with_capacity(text.len() + 1);
    for (orig_idx, ch) in text.char_indices() {
        if ch.is_ascii() {
            lower.push(ch.to_ascii_lowercase());
            orig_offsets.push(orig_idx);
        } else if !ch.is_uppercase() {
            let before = lower.len();
            lower.push(ch);
            for _ in before..lower.len() {
                orig_offsets.push(orig_idx);
            }
        } else {
            let before = lower.len();
            for lc in ch.to_lowercase() {
                lower.push(lc);
            }
            for _ in before..lower.len() {
                orig_offsets.push(orig_idx);
            }
        }
    }
    orig_offsets.push(text.len());
    (lower, orig_offsets)
}

fn find_term_spans_in_slice(
    slice: &str,
    lower_slice: &str,
    orig_offsets: &[usize],
    term_lower: &str,
) -> Vec<(usize, usize)> {
    if term_lower.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    while cursor < lower_slice.len() && spans.len() < MAX_TERM_OCCURRENCES_PER_UNIT {
        let Some(rel_pos) = lower_slice[cursor..].find(term_lower) else {
            break;
        };
        let lower_start = cursor + rel_pos;
        let lower_end = lower_start + term_lower.len();
        let orig_start = orig_offsets[lower_start];
        let mut orig_end = orig_offsets[lower_end];
        if orig_end <= orig_start && orig_start < slice.len() {
            orig_end = slice[orig_start..]
                .chars()
                .next()
                .map(|ch| orig_start + ch.len_utf8())
                .unwrap_or(orig_start);
        }
        if orig_start < orig_end && orig_end <= slice.len() {
            spans.push((orig_start, orig_end));
        }
        cursor = lower_end.max(lower_start + 1);
        while cursor < lower_slice.len() && !lower_slice.is_char_boundary(cursor) {
            cursor += 1;
        }
    }
    spans
}

/// Counts non-overlapping distinct-term clue matches greedily in descending term-weight order so
/// repeated occurrences or overlapping n-grams do not inflate independent clue counts.
fn aggregate_independent_clues(
    hits_by_term: &HashMap<usize, Vec<(usize, usize)>>,
    term_weights: &[f64],
) -> (usize, f64) {
    let mut ordered_terms: Vec<usize> = hits_by_term.keys().copied().collect();
    ordered_terms.sort_by(|&a, &b| {
        term_weights[b]
            .total_cmp(&term_weights[a])
            .then_with(|| a.cmp(&b))
    });

    let mut covered = Vec::<(usize, usize)>::new();
    let mut independent_count = 0usize;
    let mut idf_sum = 0.0_f64;

    for term_idx in ordered_terms {
        let Some(spans) = hits_by_term.get(&term_idx) else {
            continue;
        };
        if let Some(&(start, end)) = spans
            .iter()
            .find(|&&(s, e)| covered.iter().all(|&(cs, ce)| e <= cs || s >= ce))
        {
            covered.push((start, end));
            independent_count += 1;
            idf_sum += term_weights[term_idx];
        }
    }

    (independent_count, idf_sum)
}

fn expand_char_window(slice: &str, hit_start: usize, hit_end: usize) -> (usize, usize) {
    let safe_start = hit_start.min(slice.len());
    let safe_end = hit_end.clamp(safe_start, slice.len());

    let mut win_start = safe_start;
    for (count, (idx, _)) in slice[..safe_start].char_indices().rev().enumerate() {
        win_start = idx;
        if count + 1 >= SOURCE_EVIDENCE_WINDOW_BEFORE_CHARS {
            break;
        }
    }

    let mut win_end = safe_end;
    for (count, (rel_idx, ch)) in slice[safe_end..].char_indices().enumerate() {
        win_end = safe_end + rel_idx + ch.len_utf8();
        if count + 1 >= SOURCE_EVIDENCE_WINDOW_AFTER_CHARS {
            break;
        }
    }

    (win_start, win_end)
}

fn collapse_excerpt_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn truncate_chars_boundary(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

fn build_missing_evidence_excerpt(
    unit_slice: &str,
    compact_text: &str,
    rel_hits: &HashMap<usize, Vec<(usize, usize)>>,
    terms: &[PreparedSourceTerm],
    term_weights: &[f64],
) -> Option<String> {
    let compact_lower = compact_text.to_lowercase();
    let mut missing_terms: Vec<usize> = rel_hits
        .keys()
        .copied()
        .filter(|&term_idx| !compact_lower.contains(&terms[term_idx].lower))
        .collect();
    if missing_terms.is_empty() {
        return None;
    }

    missing_terms.sort_by(|&a, &b| {
        term_weights[b]
            .total_cmp(&term_weights[a])
            .then_with(|| a.cmp(&b))
    });

    let mut raw_windows = Vec::<(usize, usize)>::new();
    for term_idx in missing_terms {
        let Some(spans) = rel_hits.get(&term_idx) else {
            continue;
        };
        let Some(&(hit_start, hit_end)) = spans.first() else {
            continue;
        };
        if raw_windows
            .iter()
            .any(|&(ws, we)| hit_start >= ws && hit_end <= we)
        {
            continue;
        }
        raw_windows.push(expand_char_window(unit_slice, hit_start, hit_end));
        if raw_windows.len() >= MAX_SOURCE_EVIDENCE_WINDOWS {
            break;
        }
    }
    if raw_windows.is_empty() {
        return None;
    }

    raw_windows.sort_by_key(|&(start, end)| (start, end));
    let mut merged = Vec::<(usize, usize)>::with_capacity(raw_windows.len());
    for (start, end) in raw_windows {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }

    let mut parts = Vec::<String>::with_capacity(merged.len());
    let mut remaining_chars = MAX_SOURCE_EVIDENCE_TOTAL_CHARS;
    for (start, end) in merged {
        if remaining_chars == 0 {
            break;
        }
        let Some(raw_seg) = unit_slice.get(start..end) else {
            continue;
        };
        let collapsed = collapse_excerpt_whitespace(raw_seg);
        if collapsed.is_empty() {
            continue;
        }
        let truncated = truncate_chars_boundary(&collapsed, remaining_chars);
        let was_trimmed_right = truncated.len() < collapsed.len() || end < unit_slice.len();
        let mut formatted = String::with_capacity(truncated.len() + 6);
        if start > 0 {
            formatted.push('…');
        }
        formatted.push_str(truncated);
        if was_trimmed_right {
            formatted.push('…');
        }
        remaining_chars = remaining_chars.saturating_sub(truncated.chars().count());
        parts.push(formatted);
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" / "))
    }
}

struct SourceFtsEntryStub {
    entry_rowid: i64,
    book_name: String,
    uid: i64,
    content_sha256: String,
    fts_bm25: f64,
}

struct HydratedSourceEntry {
    book_name: String,
    uid: i64,
    content_sha256: String,
    content: String,
    fts_bm25: f64,
}

struct MatchedSourceUnit {
    entry_idx: usize,
    unit: CompiledUnit,
    rel_hits: HashMap<usize, Vec<(usize, usize)>>,
}

struct MatchedSourceEntry {
    entry_idx: usize,
    abs_hits: HashMap<usize, Vec<(usize, usize)>>,
    units: Vec<MatchedSourceUnit>,
}

struct ScoredSourceUnit {
    entry_idx: usize,
    unit: CompiledUnit,
    rel_hits: HashMap<usize, Vec<(usize, usize)>>,
    unit_clue_count: usize,
    entry_clue_count: usize,
    raw_score: f64,
}

struct SelectedSourceUnit {
    entry_idx: usize,
    unit: CompiledUnit,
    rel_hits: HashMap<usize, Vec<(usize, usize)>>,
    effective_score: f64,
}

/// Searches original `world_entries.content` via the existing `world_entries_fts` trigram index
/// using scoped `content : (... OR ...)` queries, aggregates multi-clue & rare-term evidence
/// across verified static `CompiledUnit` `source_span` slices, enforces per-entry result
/// diversity, and prepends a concise source excerpt window to the returned clone's `compact_text`
/// only when the original `compact_text` omits matched evidence.
pub fn search_source_units_fts_conn(
    conn: &Connection,
    terms: &[String],
    book_names: &[String],
    limit: usize,
) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
    if limit == 0 || book_names.is_empty() || terms.is_empty() {
        return Ok(Vec::new());
    }

    let scoped_books: Vec<&str> = unique_sorted_book_names(book_names).into_iter().collect();
    if scoped_books.is_empty() {
        return Ok(Vec::new());
    }

    let prepared_terms = prepare_source_fts_terms(terms);
    if prepared_terms.is_empty() {
        return Ok(Vec::new());
    }

    let mut total_scoped_entries = 0usize;
    for chunk in scoped_books.chunks(SQLITE_IN_BATCH_SIZE) {
        let count_placeholders = sql_numbered_placeholders(1, chunk.len());
        let count_sql = build_scoped_source_entry_count_sql(&count_placeholders);
        let mut stmt = conn
            .prepare_cached(&count_sql)
            .map_err(|error| map_sqlite_error("Prepare scoped world_entries count", error))?;
        let chunk_count: i64 = stmt
            .query_row(params_from_iter(chunk.iter().copied()), |row| row.get(0))
            .map_err(|error| map_sqlite_error("Query scoped world_entries count", error))?;
        total_scoped_entries =
            total_scoped_entries.saturating_add(usize::try_from(chunk_count.max(0)).unwrap_or(0));
    }
    if total_scoped_entries == 0 {
        return Ok(Vec::new());
    }

    let fts_expr = build_source_content_fts_expr(&prepared_terms);
    let candidate_entry_limit = limit
        .saturating_mul(8)
        .clamp(48, MAX_SOURCE_FTS_CANDIDATE_ENTRIES);
    let candidate_limit_i64 = usize_to_sqlite_i64(candidate_entry_limit);

    let mut dedup_candidates = HashMap::<(String, i64), SourceFtsEntryStub>::new();
    for chunk in scoped_books.chunks(SQLITE_IN_BATCH_SIZE) {
        let book_placeholders = sql_numbered_placeholders(2, chunk.len());
        let limit_placeholder = 2 + chunk.len();
        let sql = build_scoped_source_fts_sql(&book_placeholders, limit_placeholder);
        let mut bound = Vec::<ValueRef<'_>>::with_capacity(2 + chunk.len());
        bound.push(ValueRef::Text(fts_expr.as_bytes()));
        for &book in chunk {
            bound.push(ValueRef::Text(book.as_bytes()));
        }
        bound.push(ValueRef::Integer(candidate_limit_i64));

        let rows = query_vec(
            conn,
            &sql,
            params_from_iter(bound),
            |row| {
                Ok(SourceFtsEntryStub {
                    entry_rowid: row.get(0)?,
                    book_name: row.get(1)?,
                    uid: row.get(2)?,
                    content_sha256: row.get(3)?,
                    fts_bm25: row.get(4)?,
                })
            },
            [
                "Prepare scoped world_entries_fts source search",
                "Query scoped world_entries_fts source search",
                "Read scoped world_entries_fts source search row",
            ],
        )?;
        for stub in rows {
            let key = (stub.book_name.clone(), stub.uid);
            match dedup_candidates.get_mut(&key) {
                Some(existing) if stub.fts_bm25 < existing.fts_bm25 => *existing = stub,
                Some(_) => {}
                None => {
                    dedup_candidates.insert(key, stub);
                }
            }
        }
    }

    if dedup_candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut candidate_stubs: Vec<SourceFtsEntryStub> = dedup_candidates.into_values().collect();
    candidate_stubs.sort_by(|a, b| {
        a.fts_bm25
            .total_cmp(&b.fts_bm25)
            .then_with(|| a.book_name.cmp(&b.book_name))
            .then_with(|| a.uid.cmp(&b.uid))
    });
    candidate_stubs.truncate(candidate_entry_limit);

    let max_entry_bytes_i64 = usize_to_sqlite_i64(MAX_SOURCE_FTS_ENTRY_BYTES);
    let mut content_stmt = conn
        .prepare_cached(
            "SELECT content
             FROM world_entries
             WHERE id = ?1
               AND book_name = ?3 AND uid = ?4 AND content_sha256 = ?5 AND disabled = 0
               AND LENGTH(CAST(content AS BLOB)) BETWEEN 1 AND ?2",
        )
        .map_err(|error| map_sqlite_error("Prepare hydrate world_entries content", error))?;

    let mut hydrated_entries = Vec::<HydratedSourceEntry>::with_capacity(candidate_stubs.len());
    let mut total_content_bytes = 0usize;
    for stub in candidate_stubs {
        let Some(content) = content_stmt
            .query_row(
                params![
                    stub.entry_rowid,
                    max_entry_bytes_i64,
                    stub.book_name,
                    stub.uid,
                    stub.content_sha256
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| map_sqlite_error("Hydrate world_entries content", error))?
        else {
            continue;
        };
        if content.trim().is_empty() {
            continue;
        }
        if total_content_bytes.saturating_add(content.len()) > MAX_SOURCE_FTS_TOTAL_CONTENT_BYTES {
            if !hydrated_entries.is_empty() {
                break;
            }
            continue;
        }
        if has_dynamic_ejs_logic(&content) {
            continue;
        }
        total_content_bytes = total_content_bytes.saturating_add(content.len());
        hydrated_entries.push(HydratedSourceEntry {
            book_name: stub.book_name,
            uid: stub.uid,
            content_sha256: stub.content_sha256,
            content,
            fts_bm25: stub.fts_bm25,
        });
    }

    if hydrated_entries.is_empty() {
        return Ok(Vec::new());
    }

    let entry_keys: Vec<(String, i64)> = hydrated_entries
        .iter()
        .map(|entry| (entry.book_name.clone(), entry.uid))
        .collect();
    let loaded_units = list_compiled_units_for_entries_conn(conn, &entry_keys)?;
    let mut units_by_entry = HashMap::<(String, i64), Vec<CompiledUnit>>::new();
    for unit in loaded_units {
        units_by_entry
            .entry((unit.book_name.clone(), unit.uid))
            .or_default()
            .push(unit);
    }

    let mut term_entry_df = vec![0usize; prepared_terms.len()];
    let mut matched_entries = Vec::<MatchedSourceEntry>::new();

    for (entry_idx, entry) in hydrated_entries.iter().enumerate() {
        let Some(entry_units) = units_by_entry.remove(&(entry.book_name.clone(), entry.uid)) else {
            continue;
        };
        // Propagate dynamic EJS protection across whole entries so sibling slices of a dynamic
        // entry can never leak via source FTS.
        let has_dynamic_unit = entry_units.iter().any(|u| {
            u.requires_runtime_eval || u.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER)
        });
        if has_dynamic_unit {
            continue;
        }

        let mut abs_hits = HashMap::<usize, Vec<(usize, usize)>>::new();
        let mut matched_units = Vec::<MatchedSourceUnit>::new();

        for unit in entry_units {
            if unit.content_sha256 != entry.content_sha256 {
                continue;
            }
            let Some(unit_slice) = unit.source_span().extract_slice(&entry.content) else {
                continue;
            };
            if unit_slice.trim().is_empty() {
                continue;
            }

            let (lower_slice, orig_offsets) = lowercase_with_orig_byte_map(unit_slice);
            let mut rel_hits = HashMap::<usize, Vec<(usize, usize)>>::new();
            for (term_idx, term) in prepared_terms.iter().enumerate() {
                let spans =
                    find_term_spans_in_slice(unit_slice, &lower_slice, &orig_offsets, &term.lower);
                if spans.is_empty() {
                    continue;
                }
                let entry_spans = abs_hits.entry(term_idx).or_default();
                for &(start, end) in &spans {
                    entry_spans.push((unit.byte_start + start, unit.byte_start + end));
                }
                rel_hits.insert(term_idx, spans);
            }

            if !rel_hits.is_empty() {
                matched_units.push(MatchedSourceUnit {
                    entry_idx,
                    unit,
                    rel_hits,
                });
            }
        }

        if !matched_units.is_empty() {
            for &term_idx in abs_hits.keys() {
                term_entry_df[term_idx] += 1;
            }
            matched_entries.push(MatchedSourceEntry {
                entry_idx,
                abs_hits,
                units: matched_units,
            });
        }
    }

    if matched_entries.is_empty() {
        return Ok(Vec::new());
    }

    let idf_corpus_size = total_scoped_entries.max(matched_entries.len()).max(1);
    let term_weights: Vec<f64> = prepared_terms
        .iter()
        .enumerate()
        .map(|(idx, term)| {
            let idf = compute_scoped_idf(idf_corpus_size, term_entry_df[idx]);
            let specificity = 1.0 + 0.08 * (term.char_len.min(8).saturating_sub(3) as f64);
            idf * specificity
        })
        .collect();

    let mut scored_units = Vec::<ScoredSourceUnit>::new();
    for matched_entry in matched_entries {
        let entry = &hydrated_entries[matched_entry.entry_idx];
        let (entry_clue_count, entry_idf_sum) =
            aggregate_independent_clues(&matched_entry.abs_hits, &term_weights);
        let entry_bm25_signal = f64::from(bm25_to_relevance_score(entry.fts_bm25));
        let entry_synergy = 1.0 + 0.45 * (entry_clue_count.saturating_sub(1) as f64);
        let entry_component = entry_idf_sum * entry_synergy;

        for matched_unit in matched_entry.units {
            let (unit_clue_count, unit_idf_sum) =
                aggregate_independent_clues(&matched_unit.rel_hits, &term_weights);
            let unit_synergy = 1.0 + 0.35 * (unit_clue_count.saturating_sub(1) as f64);
            let unit_component = unit_idf_sum * unit_synergy;
            let raw_score =
                (0.55 * unit_component + 0.45 * entry_component) * (1.0 + 0.05 * entry_bm25_signal);

            scored_units.push(ScoredSourceUnit {
                entry_idx: matched_unit.entry_idx,
                unit: matched_unit.unit,
                rel_hits: matched_unit.rel_hits,
                unit_clue_count,
                entry_clue_count,
                raw_score,
            });
        }
    }

    scored_units.sort_by(|a, b| {
        b.raw_score
            .total_cmp(&a.raw_score)
            .then_with(|| b.unit_clue_count.cmp(&a.unit_clue_count))
            .then_with(|| b.entry_clue_count.cmp(&a.entry_clue_count))
            .then_with(|| a.unit.book_name.cmp(&b.unit.book_name))
            .then_with(|| a.unit.uid.cmp(&b.unit.uid))
            .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    });

    // Enforce per-entry diversity so one multi-unit entry cannot hog all top-K slots while still
    // gracefully backfilling remaining capacity if fewer distinct entries matched.
    let per_entry_cap = if limit <= 3 {
        1
    } else if limit <= 8 {
        2
    } else {
        3
    };
    let mut selected = Vec::<SelectedSourceUnit>::with_capacity(limit.min(scored_units.len()));
    let mut overflow = Vec::<ScoredSourceUnit>::new();
    let mut count_by_entry = HashMap::<usize, usize>::new();

    for cand in scored_units {
        let count = count_by_entry.entry(cand.entry_idx).or_insert(0);
        if *count < per_entry_cap && selected.len() < limit {
            *count += 1;
            selected.push(SelectedSourceUnit {
                entry_idx: cand.entry_idx,
                unit: cand.unit,
                rel_hits: cand.rel_hits,
                effective_score: cand.raw_score,
            });
        } else {
            overflow.push(cand);
        }
    }

    if selected.len() < limit && !overflow.is_empty() {
        let mut ceiling = selected
            .last()
            .map(|item| item.effective_score * 0.98)
            .unwrap_or(1.0);
        for cand in overflow {
            if selected.len() >= limit {
                break;
            }
            let effective_score = cand.raw_score.min(ceiling).max(f64::MIN_POSITIVE);
            ceiling = effective_score;
            selected.push(SelectedSourceUnit {
                entry_idx: cand.entry_idx,
                unit: cand.unit,
                rel_hits: cand.rel_hits,
                effective_score,
            });
        }
    }

    let max_score = selected
        .first()
        .map(|item| item.effective_score)
        .unwrap_or(1.0)
        .max(f64::MIN_POSITIVE);

    let mut results = Vec::with_capacity(selected.len());
    for mut item in selected {
        let rank = ((item.effective_score / max_score) as f32).clamp(f32::MIN_POSITIVE, 1.0);
        let entry = &hydrated_entries[item.entry_idx];
        if let Some(unit_slice) = item.unit.source_span().extract_slice(&entry.content)
            && let Some(excerpt) = build_missing_evidence_excerpt(
                unit_slice,
                &item.unit.compact_text,
                &item.rel_hits,
                &prepared_terms,
                &term_weights,
            )
        {
            if item.unit.compact_text.trim().is_empty() {
                item.unit.compact_text = format!("[原文摘录] {excerpt}");
            } else {
                item.unit.compact_text =
                    format!("[原文摘录] {excerpt}\n{}", item.unit.compact_text);
            }
        }
        results.push(CompiledUnitFtsHit {
            unit: item.unit,
            rank,
        });
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};
    use tt_domain::errors::DomainError;
    use tt_domain::models::world_info::compiler::{
        CompiledBookGraphState, CompiledBookManifest, CompiledBookScopeView,
        CompiledDependencyEdge, CompiledEntityAlias, CompiledEntryBundle, CompiledEntryRecord,
        CompiledTriple, CompiledUnit, CompilerSourceMode, DependencyPolarity, DependencyRelation,
        EdgeResolutionSource, EntryAudience, EntrySemanticRole, MAX_CACHED_SCOPE_VIEWS_PER_BOOK,
        TripleViewKind, UnitKind, WORLD_IR_VERSION, compute_scope_hash,
    };
    use tt_ports::repositories::world_compiler_repository::{
        BookManifestUpdate, ScopedSemanticGraphCas,
    };

    use super::{
        SQLITE_IN_BATCH_SIZE, bm25_to_relevance_score, build_dependencies_for_source_units_sql,
        build_dependencies_for_sources_in_scope_sql, build_dependencies_for_sources_sql,
        build_dependencies_for_targets_sql, build_entity_triples_union_sql,
        build_scoped_fts_trigram_sql, build_scoped_short_instr_sql, build_scoped_unit_count_sql,
        build_units_by_slot_sql, check_books_ir_summary_conn, compute_scoped_idf,
        count_compiled_units_for_books_conn, delete_book_ir_in_tx, get_compiled_unit_conn,
        invalidate_book_scope_views_referencing, list_all_book_scope_views_referencing_conn,
        list_book_graph_states_conn, list_book_manifests_for_books_conn,
        list_book_scope_views_conn, list_books_with_graph_scope_referencing_conn,
        list_compiled_dependencies_for_books_conn, list_compiled_dependencies_for_sources_conn,
        list_compiled_dependencies_for_sources_in_scope_conn,
        list_compiled_dependencies_for_targets_conn, list_compiled_dependencies_in_scope_conn,
        list_compiled_entity_aliases_for_books_conn, list_compiled_entries_for_books_conn,
        list_compiled_entries_for_keys_conn, list_compiled_triples_for_books_conn,
        list_compiled_triples_for_entities_conn, list_compiled_triples_for_entries_conn,
        list_compiled_units_by_slots_conn, list_compiled_units_for_books_conn,
        list_compiled_units_for_entries_conn, prune_stale_book_ir_in_tx,
        publish_compiled_book_snapshot, replace_book_scoped_semantic_graph,
        replace_book_semantic_graph, replace_book_semantic_graph_with_state,
        search_compiled_units_fts_conn, search_source_units_fts_conn, sql_numbered_placeholders,
        touch_book_scope_views, upsert_compiled_book_bundles_in_tx,
        upsert_compiled_entry_bundle_in_tx,
    };
    use crate::sqlite::{SqliteLibrary, library_db_path, now_epoch_ms};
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

    #[test]
    fn v14_semantic_graph_cas_queries_prune_delete_and_index_plan() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v14 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 2);
        seed_world_book(&conn, "BookB", 1);

        // Seed parent compiled entries so prune/snapshot tests can verify orphan cleanup.
        publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(2),
            &[(1, "sha-a1".to_string()), (2, "sha-a2".to_string())],
            &[
                CompiledEntryBundle {
                    entry: make_entry("BookA", 1, "sha-a1"),
                    units: Vec::new(),
                    triples: Vec::new(),
                },
                CompiledEntryBundle {
                    entry: make_entry("BookA", 2, "sha-a2"),
                    units: Vec::new(),
                    triples: Vec::new(),
                },
            ],
            &BookManifestUpdate::Keep,
        )
        .expect("seed BookA entries");
        publish_compiled_book_snapshot(
            &mut conn,
            "BookB",
            Some(1),
            &[(10, "sha-b10".to_string())],
            &[CompiledEntryBundle {
                entry: make_entry("BookB", 10, "sha-b10"),
                units: Vec::new(),
                triples: Vec::new(),
            }],
            &BookManifestUpdate::Keep,
        )
        .expect("seed BookB entries");

        let aliases_a = vec![
            CompiledEntityAlias {
                book_name: "BookA".to_string(),
                uid: 1,
                unit_id: String::new(),
                canonical_name: "月蚀仪式".to_string(),
                alias_raw: "月蚀仪式".to_string(),
                alias_norm: "月蚀仪式".to_string(),
                alias_source: "comment".to_string(),
            },
            CompiledEntityAlias {
                book_name: "BookA".to_string(),
                uid: 2,
                unit_id: String::new(),
                canonical_name: "血石祭坛".to_string(),
                alias_raw: "血石祭坛".to_string(),
                alias_norm: "血石祭坛".to_string(),
                alias_source: "comment".to_string(),
            },
        ];
        let deps_a = vec![
            CompiledDependencyEdge {
                source_book: "BookA".to_string(),
                source_uid: 2,
                source_unit_id: "BookA#2#u00:core".to_string(),
                target_book: "BookA".to_string(),
                target_uid: 1,
                target_unit_id: String::new(),
                relation: DependencyRelation::Triggers,
                polarity: DependencyPolarity::Positive,
                confidence: 0.96,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "月蚀仪式".to_string(),
            },
            CompiledDependencyEdge {
                source_book: "BookA".to_string(),
                source_uid: 2,
                source_unit_id: "BookA#2#u00:core".to_string(),
                target_book: "BookB".to_string(),
                target_uid: 10,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.78,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::FuzzyAlias,
                matched_mention: "星港之约".to_string(),
            },
        ];
        let deps_b = vec![CompiledDependencyEdge {
            source_book: "BookB".to_string(),
            source_uid: 10,
            source_unit_id: "BookB#10#u00:core".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 2,
            target_unit_id: String::new(),
            relation: DependencyRelation::Requires,
            polarity: DependencyPolarity::Positive,
            confidence: 0.85,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::NormalizedAlias,
            matched_mention: "血石 祭坛".to_string(),
        }];

        // CAS mismatch must fail with Conflict and leave tables empty.
        let conflict =
            replace_book_semantic_graph(&mut conn, "BookA", Some(1), &aliases_a, &deps_a)
                .expect_err("stale revision must fail with Conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));
        assert!(
            list_compiled_entity_aliases_for_books_conn(&conn, &["BookA".to_string()])
                .unwrap()
                .is_empty()
        );

        // Matching revision commits cleanly.
        replace_book_semantic_graph(&mut conn, "BookA", Some(2), &aliases_a, &deps_a)
            .expect("replace BookA semantic graph");
        replace_book_semantic_graph(&mut conn, "BookB", Some(1), &[], &deps_b)
            .expect("replace BookB semantic graph");

        let stored_aliases =
            list_compiled_entity_aliases_for_books_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(stored_aliases, aliases_a);
        let stored_deps =
            list_compiled_dependencies_for_books_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(stored_deps, deps_a);

        // Multi-book `list_compiled_dependencies_for_sources_conn` returns globally sorted top-K.
        let top2 = list_compiled_dependencies_for_sources_conn(
            &conn,
            &[("BookA".to_string(), 2), ("BookB".to_string(), 10)],
            2,
        )
        .unwrap();
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0], deps_a[0]); // 0.96
        assert_eq!(top2[1], deps_b[0]); // 0.85

        // Verify EXPLAIN QUERY PLAN uses `idx_world_ir_dependencies_source_unit_scope` (zero full-table scan).
        let uid_placeholders = sql_numbered_placeholders(2, 2);
        let explain_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_dependencies_for_sources_sql(&uid_placeholders, 4)
        );
        let plans: Vec<String> = {
            let mut stmt = conn.prepare(&explain_sql).expect("prepare deps explain");
            stmt.query_map(params!["BookA", 1_i64, 2_i64, 10_i64], |r| {
                r.get::<_, String>(3)
            })
            .expect("query deps explain")
            .map(|r| r.expect("read deps explain"))
            .collect()
        };
        assert!(
            plans
                .iter()
                .any(|d| d.contains("idx_world_ir_dependencies_source_unit_scope")),
            "list_compiled_dependencies_for_sources must use idx_world_ir_dependencies_source_unit_scope, got: {plans:?}"
        );
        assert!(
            !plans
                .iter()
                .any(|d| d.starts_with("SCAN world_ir_dependencies")),
            "list_compiled_dependencies_for_sources must not full-scan world_ir_dependencies, got: {plans:?}"
        );

        // Removing uid 2 via `publish_compiled_book_snapshot` prunes uid 2's alias, outbound edges,
        // AND inbound cross-book edge from BookB#10 -> BookA#2, while keeping BookA#1's alias.
        publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(2),
            &[(1, "sha-a1".to_string())],
            &[],
            &BookManifestUpdate::Keep,
        )
        .expect("prune BookA#2 via snapshot publish");

        assert_eq!(
            list_compiled_entity_aliases_for_books_conn(&conn, &["BookA".to_string()]).unwrap(),
            vec![aliases_a[0].clone()]
        );
        assert!(
            list_compiled_dependencies_for_books_conn(&conn, &["BookA".to_string()])
                .unwrap()
                .is_empty()
        );
        assert!(
            list_compiled_dependencies_for_books_conn(&conn, &["BookB".to_string()])
                .unwrap()
                .is_empty(),
            "inbound cross-book edge targeting deleted BookA#2 must be pruned"
        );

        // Re-seed BookB -> BookA#1 edge, then delete BookA via `delete_book_ir_in_tx`: both BookA's
        // aliases and BookB's inbound edge to BookA#1 must be removed.
        let inbound_to_a1 = vec![CompiledDependencyEdge {
            source_book: "BookB".to_string(),
            source_uid: 10,
            source_unit_id: "BookB#10#u00:core".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 1,
            target_unit_id: String::new(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Positive,
            confidence: 0.90,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "月蚀仪式".to_string(),
        }];
        replace_book_semantic_graph(&mut conn, "BookB", Some(1), &[], &inbound_to_a1)
            .expect("seed inbound edge to BookA#1");
        let tx = conn.transaction().expect("begin delete tx");
        delete_book_ir_in_tx(&tx, "BookA").expect("delete BookA IR");
        tx.commit().expect("commit delete tx");

        assert!(
            list_compiled_entity_aliases_for_books_conn(&conn, &["BookA".to_string()])
                .unwrap()
                .is_empty()
        );
        assert!(
            list_compiled_dependencies_for_books_conn(&conn, &["BookB".to_string()])
                .unwrap()
                .is_empty(),
            "delete_book_ir must delete inbound edges targeting the deleted book"
        );
    }

    #[test]
    fn book_graph_state_roundtrip_cas_invalidation_and_target_dependencies_index_plan() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v14 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 2);
        seed_world_book(&conn, "BookB", 3);
        seed_world_book(&conn, "BookC", 1);

        for (book, rev, uid, sha) in [
            ("BookA", 2, 1_i64, "sha-a1"),
            ("BookB", 3, 10_i64, "sha-b10"),
            ("BookC", 1, 20_i64, "sha-c20"),
        ] {
            publish_compiled_book_snapshot(
                &mut conn,
                book,
                Some(rev),
                &[(uid, sha.to_string())],
                &[CompiledEntryBundle {
                    entry: make_entry(book, uid, sha),
                    units: Vec::new(),
                    triples: Vec::new(),
                }],
                &BookManifestUpdate::Keep,
            )
            .expect("seed compiled book");
        }

        let state_a = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: 2,
            graph_generation: 0,
            graph_fingerprint: "fp-graph-a-v1".to_string(),
            scope_books: vec![
                "BookC".to_string(),
                "BookA".to_string(),
                "BookA".to_string(),
                String::new(),
            ],
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: 1_700_000_001,
        };
        let state_b = CompiledBookGraphState {
            book_name: "BookB".to_string(),
            book_revision: 3,
            graph_generation: 0,
            graph_fingerprint: "fp-graph-b-v1".to_string(),
            scope_books: vec!["BookB".to_string(), "BookA".to_string()],
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: 1_700_000_002,
        };
        let state_c = CompiledBookGraphState {
            book_name: "BookC".to_string(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-graph-c-v1".to_string(),
            scope_books: vec!["BookC".to_string()],
            vector_linked_model_profile: String::new(),
            completed_at_ms: 1_700_000_003,
        };

        let edge_b_to_a_high = CompiledDependencyEdge {
            source_book: "BookB".to_string(),
            source_uid: 10,
            source_unit_id: "BookB#10#u00:core".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 1,
            target_unit_id: String::new(),
            relation: DependencyRelation::Requires,
            polarity: DependencyPolarity::Positive,
            confidence: 0.94,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "月蚀仪式".to_string(),
        };
        let edge_b_to_a_low = CompiledDependencyEdge {
            source_book: "BookB".to_string(),
            source_uid: 10,
            source_unit_id: "BookB#10#u01:detail".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 1,
            target_unit_id: String::new(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Positive,
            confidence: 0.68,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::FuzzyAlias,
            matched_mention: "月蚀".to_string(),
        };
        let edge_a_to_c = CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00:core".to_string(),
            target_book: "BookC".to_string(),
            target_uid: 20,
            target_unit_id: String::new(),
            relation: DependencyRelation::Triggers,
            polarity: DependencyPolarity::Positive,
            confidence: 0.88,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::NormalizedAlias,
            matched_mention: "星门".to_string(),
        };

        let gen_a1 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(2),
            Some(0),
            &[],
            std::slice::from_ref(&edge_a_to_c),
            &state_a,
        )
        .expect("persist BookA graph state");
        assert_eq!(gen_a1, 1);

        let gen_b1 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookB",
            Some(3),
            Some(0),
            &[],
            &[edge_b_to_a_low.clone(), edge_b_to_a_high.clone()],
            &state_b,
        )
        .expect("persist BookB graph state");
        assert_eq!(gen_b1, 1);

        let gen_c1 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookC",
            Some(1),
            Some(0),
            &[],
            &[],
            &state_c,
        )
        .expect("persist BookC graph state");
        assert_eq!(gen_c1, 1);

        let expected_state_a = CompiledBookGraphState {
            graph_generation: 1,
            scope_books: vec!["BookA".to_string(), "BookC".to_string()],
            ..state_a.clone()
        };
        let expected_state_b = CompiledBookGraphState {
            graph_generation: 1,
            scope_books: vec!["BookA".to_string(), "BookB".to_string()],
            ..state_b.clone()
        };
        let expected_state_c = CompiledBookGraphState {
            graph_generation: 1,
            scope_books: vec!["BookC".to_string()],
            ..state_c.clone()
        };

        let all_books = vec![
            "BookC".to_string(),
            "BookA".to_string(),
            "BookB".to_string(),
            "BookA".to_string(),
            String::new(),
        ];
        assert_eq!(
            list_book_graph_states_conn(&conn, &all_books).unwrap(),
            vec![
                expected_state_a.clone(),
                expected_state_b.clone(),
                expected_state_c.clone(),
            ]
        );

        // Revision CAS conflict must reject write and preserve prior state & edges untouched.
        let conflict_state = CompiledBookGraphState {
            graph_fingerprint: "fp-should-not-commit".to_string(),
            ..state_a.clone()
        };
        let conflict = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(999),
            Some(1),
            &[],
            &[],
            &conflict_state,
        )
        .expect_err("stale revision must conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));
        assert_eq!(
            list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap(),
            vec![expected_state_a.clone()]
        );
        assert_eq!(
            list_compiled_dependencies_for_books_conn(&conn, &["BookA".to_string()]).unwrap(),
            vec![edge_a_to_c.clone()]
        );

        // `list_compiled_dependencies_for_targets_conn` orders deterministically by
        // `source_book ASC, source_uid ASC, confidence DESC, target_book ASC, target_uid ASC`.
        let inbound = list_compiled_dependencies_for_targets_conn(
            &conn,
            &[
                "BookC".to_string(),
                "BookA".to_string(),
                "BookA".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(
            inbound,
            vec![
                edge_a_to_c.clone(),
                edge_b_to_a_high.clone(),
                edge_b_to_a_low.clone(),
            ]
        );

        // EXPLAIN QUERY PLAN proves `idx_world_ir_dependencies_target` is used with zero full scan.
        let target_placeholders = sql_numbered_placeholders(1, 2);
        let explain_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_dependencies_for_targets_sql(&target_placeholders)
        );
        let plans: Vec<String> = {
            let mut stmt = conn.prepare(&explain_sql).expect("prepare target explain");
            stmt.query_map(params!["BookA", "BookC"], |r| r.get::<_, String>(3))
                .expect("query target explain")
                .map(|r| r.expect("read target explain"))
                .collect()
        };
        assert!(
            plans
                .iter()
                .any(|d| d.contains("idx_world_ir_dependencies_target")),
            "list_compiled_dependencies_for_targets must use idx_world_ir_dependencies_target, got: {plans:?}"
        );
        assert!(
            !plans
                .iter()
                .any(|d| d.starts_with("SCAN world_ir_dependencies")),
            "list_compiled_dependencies_for_targets must not full-scan world_ir_dependencies, got: {plans:?}"
        );

        // Atomic monotonic invalidation on `publish_compiled_book_snapshot` (gen 1 -> 2 tombstoned,
        // preserving `scope_books` so co-scoped discovery still works while invalidated).
        publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(2),
            &[(1, "sha-a1-v2".to_string())],
            &[CompiledEntryBundle {
                entry: make_entry("BookA", 1, "sha-a1-v2"),
                units: Vec::new(),
                triples: Vec::new(),
            }],
            &BookManifestUpdate::Keep,
        )
        .expect("republish BookA snapshot");
        let after_publish_a = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(after_publish_a.len(), 1);
        assert_eq!(after_publish_a[0].graph_generation, 2);
        assert!(!after_publish_a[0].is_complete());
        assert!(after_publish_a[0].graph_fingerprint.is_empty());
        assert!(after_publish_a[0].vector_linked_model_profile.is_empty());
        assert_eq!(after_publish_a[0].completed_at_ms, 0);
        assert_eq!(
            after_publish_a[0].scope_books,
            vec!["BookA".to_string(), "BookC".to_string()]
        );
        // Unrelated BookC remains valid at gen 1.
        assert_eq!(
            list_book_graph_states_conn(&conn, &["BookC".to_string()]).unwrap(),
            vec![expected_state_c.clone()]
        );

        // Re-publish BookA with expected_graph_generation=Some(2) advances 2 -> 3 (zero ABA!).
        let gen_a3 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(2),
            Some(2),
            &[],
            std::slice::from_ref(&edge_a_to_c),
            &state_a,
        )
        .expect("restore BookA graph state at gen 3");
        assert_eq!(gen_a3, 3);
        let expected_state_a_gen3 = CompiledBookGraphState {
            graph_generation: 3,
            ..expected_state_a.clone()
        };
        assert_eq!(
            list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap(),
            vec![expected_state_a_gen3.clone()]
        );

        // No-op prune keeps state at gen 3 untouched.
        {
            let tx = conn.transaction().expect("begin noop prune tx");
            let pruned = prune_stale_book_ir_in_tx(&tx, "BookA", &[(1, "sha-a1-v2".to_string())])
                .expect("noop prune");
            tx.commit().expect("commit noop prune");
            assert_eq!(pruned, 0);
        }
        assert_eq!(
            list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap(),
            vec![expected_state_a_gen3]
        );

        // Direct `upsert_compiled_entry_bundle_in_tx` monotonically invalidates graph state (3 -> 4).
        {
            let tx = conn.transaction().expect("begin upsert tx");
            upsert_compiled_entry_bundle_in_tx(
                &tx,
                &CompiledEntryBundle {
                    entry: make_entry("BookA", 1, "sha-a1-v3"),
                    units: Vec::new(),
                    triples: Vec::new(),
                },
            )
            .expect("upsert BookA entry");
            tx.commit().expect("commit upsert tx");
        }
        let after_upsert_a = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(after_upsert_a.len(), 1);
        assert_eq!(after_upsert_a[0].graph_generation, 4);
        assert!(!after_upsert_a[0].is_complete());

        // Restore BookA state (4 -> 5) and verify `upsert_compiled_book_bundles_in_tx` with
        // multiple bundles invalidates monotonically once (5 -> 6).
        let gen_a5 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(2),
            Some(4),
            &[],
            std::slice::from_ref(&edge_a_to_c),
            &state_a,
        )
        .expect("restore BookA state at gen 5");
        assert_eq!(gen_a5, 5);
        {
            let tx = conn.transaction().expect("begin batch upsert tx");
            upsert_compiled_book_bundles_in_tx(
                &tx,
                &[
                    CompiledEntryBundle {
                        entry: make_entry("BookA", 1, "sha-a1-v3b"),
                        units: Vec::new(),
                        triples: Vec::new(),
                    },
                    CompiledEntryBundle {
                        entry: make_entry("BookA", 2, "sha-a2-v1"),
                        units: Vec::new(),
                        triples: Vec::new(),
                    },
                ],
                None,
            )
            .expect("batch upsert BookA bundles");
            tx.commit().expect("commit batch upsert tx");
        }
        let after_batch_a = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(after_batch_a[0].graph_generation, 6);
        assert!(!after_batch_a[0].is_complete());

        // Restore BookA state (6 -> 7) and test legacy `replace_book_semantic_graph` invalidates
        // monotonically (7 -> 8) while keeping `scope_books`.
        let gen_a7 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(2),
            Some(6),
            &[],
            std::slice::from_ref(&edge_a_to_c),
            &state_a,
        )
        .expect("restore BookA state at gen 7");
        assert_eq!(gen_a7, 7);
        replace_book_semantic_graph(
            &mut conn,
            "BookA",
            Some(2),
            &[],
            std::slice::from_ref(&edge_a_to_c),
        )
        .expect("legacy replace_book_semantic_graph");
        let after_legacy_a = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(after_legacy_a.len(), 1);
        assert_eq!(after_legacy_a[0].graph_generation, 8);
        assert!(!after_legacy_a[0].is_complete());
        assert_eq!(
            after_legacy_a[0].scope_books,
            vec!["BookA".to_string(), "BookC".to_string()]
        );

        // Real prune removing BookA#1 and BookA#2 monotonically invalidates BOTH BookA (9 -> 10)
        // AND BookB (1 -> 2, because BookB#10 -> BookA#1 inbound edge is pruned), while leaving
        // BookC intact at gen 1!
        let gen_a9 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(2),
            Some(8),
            &[],
            std::slice::from_ref(&edge_a_to_c),
            &state_a,
        )
        .expect("restore BookA state before prune");
        assert_eq!(gen_a9, 9);
        {
            let tx = conn.transaction().expect("begin prune remove all uids tx");
            let pruned = prune_stale_book_ir_in_tx(&tx, "BookA", &[]).expect("prune BookA");
            tx.commit().expect("commit prune remove all uids tx");
            assert_eq!(pruned, 2);
        }
        let after_prune_ab =
            list_book_graph_states_conn(&conn, &["BookA".to_string(), "BookB".to_string()])
                .unwrap();
        assert_eq!(after_prune_ab.len(), 2);
        assert_eq!(after_prune_ab[0].book_name, "BookA");
        assert_eq!(after_prune_ab[0].graph_generation, 10);
        assert!(!after_prune_ab[0].is_complete());
        assert_eq!(after_prune_ab[1].book_name, "BookB");
        assert_eq!(after_prune_ab[1].graph_generation, 2);
        assert!(!after_prune_ab[1].is_complete());
        assert_eq!(
            after_prune_ab[1].scope_books,
            vec!["BookA".to_string(), "BookB".to_string()]
        );
        assert_eq!(
            list_book_graph_states_conn(&conn, &["BookC".to_string()]).unwrap(),
            vec![expected_state_c.clone()]
        );

        // Restore BookA#1, BookA state (10 -> 11 -> 12), and BookB edge/state (2 -> 3), then delete
        // BookA via `delete_book_ir_in_tx`:
        // - BookA's own row is deleted (absent) since BookA itself is deleted.
        // - BookB's row (inbound edge BookB#10 -> BookA#1) is monotonically invalidated (3 -> 4,
        //   incomplete, `scope_books` preserved).
        // - Unrelated BookC remains intact at gen 1!
        publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(2),
            &[(1, "sha-a1-v4".to_string())],
            &[CompiledEntryBundle {
                entry: make_entry("BookA", 1, "sha-a1-v4"),
                units: Vec::new(),
                triples: Vec::new(),
            }],
            &BookManifestUpdate::Keep,
        )
        .expect("re-seed BookA#1");
        let gen_a12 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(2),
            Some(11),
            &[],
            &[],
            &state_a,
        )
        .expect("restore BookA state before delete");
        assert_eq!(gen_a12, 12);
        let gen_b3 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookB",
            Some(3),
            Some(2),
            &[],
            &[edge_b_to_a_high],
            &state_b,
        )
        .expect("restore BookB edge and state before delete");
        assert_eq!(gen_b3, 3);
        {
            let tx = conn.transaction().expect("begin delete BookA tx");
            delete_book_ir_in_tx(&tx, "BookA").expect("delete BookA IR");
            tx.commit().expect("commit delete BookA tx");
        }
        assert!(
            list_book_graph_states_conn(&conn, &["BookA".to_string()])
                .unwrap()
                .is_empty(),
            "delete_book_ir must delete the deleted book's own graph state row"
        );
        let after_delete_b = list_book_graph_states_conn(&conn, &["BookB".to_string()]).unwrap();
        assert_eq!(after_delete_b.len(), 1);
        assert_eq!(after_delete_b[0].graph_generation, 4);
        assert!(!after_delete_b[0].is_complete());
        assert_eq!(
            after_delete_b[0].scope_books,
            vec!["BookA".to_string(), "BookB".to_string()]
        );
        assert_eq!(
            list_book_graph_states_conn(&conn, &["BookC".to_string()]).unwrap(),
            vec![expected_state_c],
            "unrelated BookC graph state must remain intact"
        );
    }

    #[test]
    fn graph_generation_monotonic_cas_prevents_aba_and_scope_referencing_discovers_zero_edge_siblings()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v14 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 5);
        seed_world_book(&conn, "BookB", 2);
        seed_world_book(&conn, "BookC", 1);

        // 1. Publish BookA at gen 1 with aliases & edges and co-scope [BookA, BookB] (ZERO edges to BookB!).
        let alias_v1 = CompiledEntityAlias {
            book_name: "BookA".to_string(),
            uid: 1,
            unit_id: String::new(),
            canonical_name: "星轨法典".to_string(),
            alias_raw: "星轨法典".to_string(),
            alias_norm: "星轨法典".to_string(),
            alias_source: "comment".to_string(),
        };
        let edge_v1 = CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00:core".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 2,
            target_unit_id: String::new(),
            relation: DependencyRelation::Requires,
            polarity: DependencyPolarity::Positive,
            confidence: 0.91,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "星轨核心".to_string(),
        };
        let state_a_v1 = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: 5,
            graph_generation: 0,
            graph_fingerprint: "fp-gen-1".to_string(),
            scope_books: vec![
                "BookB".to_string(),
                "BookA".to_string(),
                "BookB".to_string(),
            ],
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: 1_700_000_100,
        };

        let gen1 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(5),
            Some(0),
            std::slice::from_ref(&alias_v1),
            std::slice::from_ref(&edge_v1),
            &state_a_v1,
        )
        .expect("publish gen 1");
        assert_eq!(gen1, 1);

        // Also publish BookB with scope [BookA, BookB] and BookC with scope [BookC] (no edges anywhere).
        let state_b = CompiledBookGraphState {
            book_name: "BookB".to_string(),
            book_revision: 2,
            graph_generation: 0,
            graph_fingerprint: "fp-b-1".to_string(),
            scope_books: vec!["BookA".to_string(), "BookB".to_string()],
            vector_linked_model_profile: String::new(),
            completed_at_ms: 1_700_000_101,
        };
        let state_c = CompiledBookGraphState {
            book_name: "BookC".to_string(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-c-1".to_string(),
            scope_books: vec!["BookC".to_string()],
            vector_linked_model_profile: String::new(),
            completed_at_ms: 1_700_000_102,
        };
        assert_eq!(
            replace_book_semantic_graph_with_state(
                &mut conn,
                "BookB",
                Some(2),
                Some(0),
                &[],
                &[],
                &state_b
            )
            .expect("publish BookB gen 1"),
            1
        );
        assert_eq!(
            replace_book_semantic_graph_with_state(
                &mut conn,
                "BookC",
                Some(1),
                Some(0),
                &[],
                &[],
                &state_c
            )
            .expect("publish BookC gen 1"),
            1
        );

        // 2. Strict graph-level CAS at the EXACT SAME `book_revision` (5):
        // Publish gen 2 overwriting aliases, edges, and fingerprint.
        let alias_v2 = CompiledEntityAlias {
            book_name: "BookA".to_string(),
            uid: 1,
            unit_id: String::new(),
            canonical_name: "星轨法典·修订".to_string(),
            alias_raw: "星轨法典·修订".to_string(),
            alias_norm: "星轨法典修订".to_string(),
            alias_source: "comment".to_string(),
        };
        let edge_v2 = CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00:core".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 3,
            target_unit_id: String::new(),
            relation: DependencyRelation::Triggers,
            polarity: DependencyPolarity::Positive,
            confidence: 0.97,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "星穹律令".to_string(),
        };
        let state_a_v2 = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: 5,
            graph_generation: 0,
            graph_fingerprint: "fp-gen-2".to_string(),
            scope_books: vec!["BookA".to_string(), "BookB".to_string()],
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: 1_700_000_200,
        };
        let gen2 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(5),
            Some(1),
            std::slice::from_ref(&alias_v2),
            std::slice::from_ref(&edge_v2),
            &state_a_v2,
        )
        .expect("publish gen 2 at same book_revision");
        assert_eq!(gen2, 2);

        // Concurrent stale writer carrying `expected_graph_generation = Some(1)` at the EXACT SAME
        // `book_revision = 5` MUST fail with DomainError::Conflict and leave gen 2's aliases,
        // edges, and fingerprint 100% intact!
        let stale_state = CompiledBookGraphState {
            graph_fingerprint: "fp-stale-overwrite".to_string(),
            completed_at_ms: 1_700_000_999,
            ..state_a_v1.clone()
        };
        let cas_err = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(5),
            Some(1),
            std::slice::from_ref(&alias_v1),
            std::slice::from_ref(&edge_v1),
            &stale_state,
        )
        .expect_err("stale graph_generation at same book_revision must fail with Conflict");
        assert!(matches!(cas_err, DomainError::Conflict(_)));

        // Gen 2 aliases, edges, and fingerprint remain 100% intact.
        assert_eq!(
            list_compiled_entity_aliases_for_books_conn(&conn, &["BookA".to_string()]).unwrap(),
            vec![alias_v2]
        );
        assert_eq!(
            list_compiled_dependencies_for_books_conn(&conn, &["BookA".to_string()]).unwrap(),
            vec![edge_v2]
        );
        let current_a = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(current_a.len(), 1);
        assert_eq!(current_a[0].graph_generation, 2);
        assert_eq!(current_a[0].graph_fingerprint, "fp-gen-2");
        assert!(current_a[0].is_complete());

        // 3. Monotonic invalidation -> re-publish (proving zero ABA: 2 -> 3(invalidated) -> 4).
        publish_compiled_book_snapshot(
            &mut conn,
            "BookA",
            Some(5),
            &[(1, "sha-a1".to_string())],
            &[CompiledEntryBundle {
                entry: make_entry("BookA", 1, "sha-a1"),
                units: Vec::new(),
                triples: Vec::new(),
            }],
            &BookManifestUpdate::Keep,
        )
        .expect("invalidate BookA via snapshot publish");
        let invalidated_a = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(invalidated_a.len(), 1);
        assert_eq!(invalidated_a[0].graph_generation, 3);
        assert!(!invalidated_a[0].is_complete());
        assert_eq!(
            invalidated_a[0].scope_books,
            vec!["BookA".to_string(), "BookB".to_string()]
        );

        // Zero-edge co-scoped sibling discovery: querying `[BookB]` discovers `BookA` even though
        // `world_ir_dependencies` has ZERO edges between BookA and BookB AND even while BookA is
        // invalidated (tombstoned at gen 3)! Excludes `BookB` itself and unrelated `BookC`.
        assert_eq!(
            list_books_with_graph_scope_referencing_conn(&conn, &["BookB".to_string()]).unwrap(),
            vec!["BookA".to_string()]
        );
        assert_eq!(
            list_books_with_graph_scope_referencing_conn(&conn, &["BookA".to_string()]).unwrap(),
            vec!["BookB".to_string()]
        );
        assert!(
            list_books_with_graph_scope_referencing_conn(
                &conn,
                &["BookA".to_string(), "BookB".to_string()]
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            list_books_with_graph_scope_referencing_conn(&conn, &["BookC".to_string()])
                .unwrap()
                .is_empty()
        );

        // Stale writer still expecting gen 2 fails after invalidation (now gen 3); fresh writer
        // expecting gen 3 publishes gen 4 cleanly.
        let stale_after_inv = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(5),
            Some(2),
            &[],
            &[],
            &state_a_v2,
        )
        .expect_err("stale expected gen 2 must fail against tombstoned gen 3");
        assert!(matches!(stale_after_inv, DomainError::Conflict(_)));

        let gen4 = replace_book_semantic_graph_with_state(
            &mut conn,
            "BookA",
            Some(5),
            Some(3),
            &[],
            &[],
            &CompiledBookGraphState {
                graph_fingerprint: "fp-gen-4".to_string(),
                completed_at_ms: 1_700_000_400,
                ..state_a_v2
            },
        )
        .expect("re-publish from tombstoned gen 3 to gen 4");
        assert_eq!(gen4, 4);
        let final_a = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(final_a[0].graph_generation, 4);
        assert_eq!(final_a[0].graph_fingerprint, "fp-gen-4");
        assert!(final_a[0].is_complete());
    }

    #[test]
    fn unit_scoped_aliases_unit_to_unit_edges_multi_scope_caching_lru_and_sql_unit_filter() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v15 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "SharedCore", 5);
        seed_world_book(&conn, "Arknights", 2);
        seed_world_book(&conn, "Genshin", 3);

        // 1. Unit-scoped aliases (same `(book, uid, alias_norm)` with distinct `unit_id`s) +
        // Unit-to-Unit edges carrying polarity, activation_confidence, activation_condition.
        let aliases = vec![
            CompiledEntityAlias {
                book_name: "SharedCore".to_string(),
                uid: 1,
                unit_id: String::new(),
                canonical_name: "源石技艺".to_string(),
                alias_raw: "源石技艺".to_string(),
                alias_norm: "源石技艺".to_string(),
                alias_source: "comment".to_string(),
            },
            CompiledEntityAlias {
                book_name: "SharedCore".to_string(),
                uid: 1,
                unit_id: "SharedCore#1#u00:combat".to_string(),
                canonical_name: "源石技艺".to_string(),
                alias_raw: "源石技艺".to_string(),
                alias_norm: "源石技艺".to_string(),
                alias_source: "unit_title".to_string(),
            },
            CompiledEntityAlias {
                book_name: "SharedCore".to_string(),
                uid: 1,
                unit_id: "SharedCore#1#u01:lore".to_string(),
                canonical_name: "源石技艺".to_string(),
                alias_raw: "源石技艺".to_string(),
                alias_norm: "源石技艺".to_string(),
                alias_source: "unit_title".to_string(),
            },
        ];

        let intra_edges = vec![
            CompiledDependencyEdge {
                source_book: "SharedCore".to_string(),
                source_uid: 1,
                source_unit_id: "SharedCore#1#u00:combat".to_string(),
                target_book: "SharedCore".to_string(),
                target_uid: 2,
                target_unit_id: "SharedCore#2#u03:mana_cost".to_string(),
                relation: DependencyRelation::Requires,
                polarity: DependencyPolarity::Positive,
                confidence: 0.94,
                activation_confidence: 0.92,
                activation_condition: "战斗施法时".to_string(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "法力消耗".to_string(),
            },
            CompiledDependencyEdge {
                source_book: "SharedCore".to_string(),
                source_uid: 1,
                source_unit_id: "SharedCore#1#u00:combat".to_string(),
                target_book: "SharedCore".to_string(),
                target_uid: 2,
                target_unit_id: "SharedCore#2#u04:legacy".to_string(),
                relation: DependencyRelation::Supersedes,
                polarity: DependencyPolarity::DeprecatedOrSuperseded,
                confidence: 0.88,
                activation_confidence: 0.25,
                activation_condition: "已废弃旧规".to_string(),
                resolution_source: EdgeResolutionSource::NormalizedAlias,
                matched_mention: "旧法力表".to_string(),
            },
        ];

        let scope_arknights = vec!["Arknights".to_string(), "SharedCore".to_string()];
        let h_arknights = compute_scope_hash(&scope_arknights);
        let scope_genshin = vec!["Genshin".to_string(), "SharedCore".to_string()];
        let h_genshin = compute_scope_hash(&scope_genshin);

        let cross_arknights = vec![CompiledDependencyEdge {
            source_book: "SharedCore".to_string(),
            source_uid: 1,
            source_unit_id: "SharedCore#1#u00:combat".to_string(),
            target_book: "Arknights".to_string(),
            target_uid: 10,
            target_unit_id: "Arknights#10#u02:rhodes".to_string(),
            relation: DependencyRelation::Triggers,
            polarity: DependencyPolarity::Negated,
            confidence: 0.91,
            activation_confidence: 0.12,
            activation_condition: "不适用罗德岛医疗部".to_string(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "罗德岛".to_string(),
        }];
        let cross_genshin = vec![CompiledDependencyEdge {
            source_book: "SharedCore".to_string(),
            source_uid: 1,
            source_unit_id: "SharedCore#1#u00:combat".to_string(),
            target_book: "Genshin".to_string(),
            target_uid: 20,
            target_unit_id: "Genshin#20#u01:vision".to_string(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Uncertain,
            confidence: 0.82,
            activation_confidence: 0.55,
            activation_condition: "可能关联神之眼".to_string(),
            resolution_source: EdgeResolutionSource::SemanticVector,
            matched_mention: "神之眼".to_string(),
        }];

        let base_ms = now_epoch_ms() + 100_000;
        let view_arknights = CompiledBookScopeView {
            book_name: "SharedCore".to_string(),
            scope_hash: h_arknights.clone(),
            book_revision: 5,
            graph_generation: 0,
            graph_fingerprint: "fp-arknights".to_string(),
            scope_books: vec![
                "SharedCore".to_string(),
                "Arknights".to_string(),
                "Arknights".to_string(),
            ],
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: base_ms,
            last_used_at_ms: base_ms + 1_000,
        };
        let gs_arknights = CompiledBookGraphState {
            book_name: "SharedCore".to_string(),
            book_revision: 5,
            graph_generation: 0,
            graph_fingerprint: "fp-arknights".to_string(),
            scope_books: scope_arknights.clone(),
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: base_ms,
        };

        // Hash/scope drift must be rejected with InvalidData before mutation.
        let bad_hash_view = CompiledBookScopeView {
            scope_hash: h_genshin.clone(),
            ..view_arknights.clone()
        };
        let drift_err = replace_book_scoped_semantic_graph(
            &mut conn,
            "SharedCore",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(5),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(0),
                ..Default::default()
            },
            Some(&aliases),
            Some(&intra_edges),
            &cross_arknights,
            &bad_hash_view,
            None,
        )
        .expect_err("scope_hash mismatch must return InvalidData");
        assert!(matches!(drift_err, DomainError::InvalidData(_)));

        // Intra-book edge passed in cross_dependencies must be rejected.
        let wrong_cross_err = replace_book_scoped_semantic_graph(
            &mut conn,
            "SharedCore",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(5),
                expected_scope_generation: Some(0),
                ..Default::default()
            },
            None,
            None,
            &intra_edges,
            &view_arknights,
            None,
        )
        .expect_err("intra-book edge in cross_dependencies must fail");
        assert!(matches!(wrong_cross_err, DomainError::InvalidData(_)));

        // 2. Publish Arknights scope (with aliases + intra + cross + active book_graph_state).
        let gen_ark_1 = replace_book_scoped_semantic_graph(
            &mut conn,
            "SharedCore",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(5),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(0),
                expected_sibling_revisions: vec![("Arknights".to_string(), Some(2))],
                ..Default::default()
            },
            Some(&aliases),
            Some(&intra_edges),
            &cross_arknights,
            &view_arknights,
            Some(&gs_arknights),
        )
        .expect("publish Arknights scope view");
        assert_eq!(gen_ark_1, 1);

        // Publish Genshin scope side-by-side WITHOUT overwriting aliases, intra edges, or Arknights cross edges.
        let view_genshin = CompiledBookScopeView {
            book_name: "SharedCore".to_string(),
            scope_hash: h_genshin.clone(),
            book_revision: 5,
            graph_generation: 0,
            graph_fingerprint: "fp-genshin".to_string(),
            scope_books: scope_genshin.clone(),
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: base_ms + 500,
            last_used_at_ms: base_ms + 2_000,
        };
        let gen_gen_1 = replace_book_scoped_semantic_graph(
            &mut conn,
            "SharedCore",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(5),
                expected_scope_generation: Some(0),
                expected_sibling_revisions: vec![("Genshin".to_string(), Some(3))],
                ..Default::default()
            },
            None,
            None,
            &cross_genshin,
            &view_genshin,
            None,
        )
        .expect("publish Genshin scope view side-by-side");
        assert_eq!(gen_gen_1, 2);

        // Verify all 3 unit-scoped aliases round-tripped identically.
        assert_eq!(
            list_compiled_entity_aliases_for_books_conn(&conn, &["SharedCore".to_string()])
                .unwrap(),
            aliases
        );

        // Verify scoped queries return intra + ONLY that scope's cross-book edges.
        let arknights_deps = list_compiled_dependencies_in_scope_conn(
            &conn,
            &["SharedCore".to_string()],
            &h_arknights,
        )
        .unwrap();
        assert_eq!(
            arknights_deps,
            vec![
                intra_edges[0].clone(),
                cross_arknights[0].clone(),
                intra_edges[1].clone(),
            ]
        );
        let genshin_deps = list_compiled_dependencies_in_scope_conn(
            &conn,
            &["SharedCore".to_string()],
            &h_genshin,
        )
        .unwrap();
        assert_eq!(
            genshin_deps,
            vec![
                intra_edges[0].clone(),
                intra_edges[1].clone(),
                cross_genshin[0].clone(),
            ]
        );

        // Active-scope `list_compiled_dependencies_for_books_conn` returns Arknights (active) and NOT Genshin!
        assert_eq!(
            list_compiled_dependencies_for_books_conn(&conn, &["SharedCore".to_string()]).unwrap(),
            arknights_deps
        );

        // 3. Scope-level CAS rejects stale `expected_scope_generation` without mutating rows.
        let stale_cas = replace_book_scoped_semantic_graph(
            &mut conn,
            "SharedCore",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(5),
                expected_scope_generation: Some(0),
                ..Default::default()
            },
            None,
            None,
            &[],
            &CompiledBookScopeView {
                graph_fingerprint: "fp-stale".to_string(),
                ..view_genshin.clone()
            },
            None,
        )
        .expect_err("stale expected_scope_generation must conflict");
        assert!(matches!(stale_cas, DomainError::Conflict(_)));
        assert_eq!(
            list_compiled_dependencies_in_scope_conn(
                &conn,
                &["SharedCore".to_string()],
                &h_genshin
            )
            .unwrap(),
            genshin_deps
        );

        // 4. `list_all_book_scope_views_referencing_conn` & `invalidate_book_scope_views_referencing`
        // invalidate ONLY the Genshin scope when Genshin changes, leaving Arknights 100% valid!
        let refs_genshin =
            list_all_book_scope_views_referencing_conn(&conn, &["Genshin".to_string()]).unwrap();
        assert_eq!(refs_genshin.len(), 1);
        assert_eq!(refs_genshin[0].scope_hash, h_genshin);

        // `list_books_with_graph_scope_referencing_conn` discovers `SharedCore` via `world_ir_book_scope_views`
        // even though `world_ir_book_graph_state` currently points to Arknights!
        assert_eq!(
            list_books_with_graph_scope_referencing_conn(&conn, &["Genshin".to_string()]).unwrap(),
            vec!["SharedCore".to_string()]
        );

        let invalidated_count =
            invalidate_book_scope_views_referencing(&mut conn, &["Genshin".to_string()])
                .expect("invalidate views referencing Genshin");
        assert_eq!(invalidated_count, 1);

        let genshin_after =
            list_book_scope_views_conn(&conn, &["SharedCore".to_string()], &h_genshin).unwrap();
        assert_eq!(genshin_after.len(), 1);
        assert_eq!(genshin_after[0].graph_generation, 3);
        assert!(!genshin_after[0].is_complete());
        assert_eq!(genshin_after[0].scope_books, scope_genshin);

        let arknights_after =
            list_book_scope_views_conn(&conn, &["SharedCore".to_string()], &h_arknights).unwrap();
        assert_eq!(arknights_after.len(), 1);
        assert_eq!(arknights_after[0].graph_generation, 1);
        assert!(arknights_after[0].is_complete());

        // 5. `touch_book_scope_views` + bounded LRU eviction at 9th scope (`MAX_CACHED_SCOPE_VIEWS_PER_BOOK = 8`):
        // Touch Arknights (currently oldest at base_ms+1000) to base_ms+50_000 so Genshin (base_ms+2000)
        // becomes the oldest and gets evicted when scopes 3..=9 are added!
        touch_book_scope_views(
            &mut conn,
            &["SharedCore".to_string()],
            &h_arknights,
            base_ms + 50_000,
        )
        .expect("touch Arknights scope view");

        let mut extra_hashes = Vec::new();
        for idx in 3..=(MAX_CACHED_SCOPE_VIEWS_PER_BOOK + 1) {
            let sibling = format!("CharBook{idx}");
            let s_books = vec!["SharedCore".to_string(), sibling.clone()];
            let s_hash = compute_scope_hash(&s_books);
            let s_view = CompiledBookScopeView {
                book_name: "SharedCore".to_string(),
                scope_hash: s_hash.clone(),
                book_revision: 5,
                graph_generation: 0,
                graph_fingerprint: format!("fp-char-{idx}"),
                scope_books: s_books,
                vector_linked_model_profile: String::new(),
                completed_at_ms: base_ms + (idx as i64) * 1_000,
                last_used_at_ms: base_ms + (idx as i64) * 1_000,
            };
            let s_edge = CompiledDependencyEdge {
                source_book: "SharedCore".to_string(),
                source_uid: 1,
                source_unit_id: "SharedCore#1#u00:combat".to_string(),
                target_book: sibling,
                target_uid: idx as i64,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.80,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: format!("m-{idx}"),
            };
            replace_book_scoped_semantic_graph(
                &mut conn,
                "SharedCore",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(5),
                    expected_scope_generation: Some(0),
                    ..Default::default()
                },
                None,
                None,
                &[s_edge],
                &s_view,
                None,
            )
            .expect("publish extra scope view");
            extra_hashes.push(s_hash);
        }

        // Total cached scope views for SharedCore is capped strictly at 8.
        let total_views: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM world_ir_book_scope_views WHERE book_name = 'SharedCore'",
                [],
                |r| r.get(0),
            )
            .expect("count cached scope views");
        assert_eq!(total_views as usize, MAX_CACHED_SCOPE_VIEWS_PER_BOOK);

        // Touched Arknights survived; untouched oldest Genshin was evicted along with its cross-book edges!
        assert_eq!(
            list_book_scope_views_conn(&conn, &["SharedCore".to_string()], &h_arknights)
                .unwrap()
                .len(),
            1
        );
        assert!(
            list_book_scope_views_conn(&conn, &["SharedCore".to_string()], &h_genshin)
                .unwrap()
                .is_empty(),
            "oldest untouched Genshin scope view must be evicted on 9th scope insert"
        );
        let evicted_genshin_edges: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM world_ir_dependencies WHERE source_book = 'SharedCore' AND scope_hash = ?1",
                [&h_genshin],
                |r| r.get(0),
            )
            .expect("count evicted Genshin edges");
        assert_eq!(
            evicted_genshin_edges, 0,
            "LRU eviction must delete cross-book edges of evicted scope"
        );
        // Intra-book edges (`scope_hash = ''`) MUST survive LRU eviction untouched!
        let intra_surviving =
            list_compiled_dependencies_in_scope_conn(&conn, &["SharedCore".to_string()], "")
                .unwrap();
        assert_eq!(intra_surviving, intra_edges);

        // 6. SQL-side `source_unit_ids` filtering BEFORE SQL `LIMIT`:
        // Seed 20 high-confidence edges on unadmitted `u14` @ 0.99 + 1 edge on admitted `u00` @ 0.85
        // + 1 entry-level edge (`source_unit_id = ""`) @ 0.80, then query with `limit = 5`.
        let mut flood_intra = Vec::new();
        for i in 0..20_i64 {
            flood_intra.push(CompiledDependencyEdge {
                source_book: "SharedCore".to_string(),
                source_uid: 1,
                source_unit_id: "SharedCore#1#u14:noise".to_string(),
                target_book: "SharedCore".to_string(),
                target_uid: 100 + i,
                target_unit_id: format!("SharedCore#{}#u00", 100 + i),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.99,
                activation_confidence: 0.99,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: format!("noise-{i}"),
            });
        }
        let admitted_edge = CompiledDependencyEdge {
            source_book: "SharedCore".to_string(),
            source_uid: 1,
            source_unit_id: "SharedCore#1#u00:admitted".to_string(),
            target_book: "SharedCore".to_string(),
            target_uid: 200,
            target_unit_id: "SharedCore#200#u00:target".to_string(),
            relation: DependencyRelation::Requires,
            polarity: DependencyPolarity::Positive,
            confidence: 0.85,
            activation_confidence: 0.92,
            activation_condition: "已准入".to_string(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "核心法则".to_string(),
        };
        let entry_level_edge = CompiledDependencyEdge {
            source_book: "SharedCore".to_string(),
            source_uid: 1,
            source_unit_id: String::new(),
            target_book: "SharedCore".to_string(),
            target_uid: 201,
            target_unit_id: String::new(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Positive,
            confidence: 0.80,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "条目级边".to_string(),
        };
        flood_intra.push(admitted_edge.clone());
        flood_intra.push(entry_level_edge.clone());

        replace_book_scoped_semantic_graph(
            &mut conn,
            "SharedCore",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(5),
                expected_scope_generation: Some(1),
                expected_book_graph_generation: Some(1),
                ..Default::default()
            },
            None,
            Some(&flood_intra),
            &cross_arknights,
            &view_arknights,
            None,
        )
        .expect("replace SharedCore intra with 20 unadmitted + 1 admitted + 1 entry-level edge");

        // Empty `Some(&[])` returns empty immediately.
        assert!(
            list_compiled_dependencies_for_sources_in_scope_conn(
                &conn,
                &[("SharedCore".to_string(), 1)],
                Some(&[]),
                &h_arknights,
                5,
            )
            .unwrap()
            .is_empty()
        );

        // Admitting ONLY `SharedCore#1#u00:admitted` returns `admitted_edge` + `entry_level_edge`
        // and ZERO edges from `u14` (nor from `u00:combat` in cross_arknights!), despite 20 edges @ 0.99!
        let filtered = list_compiled_dependencies_for_sources_in_scope_conn(
            &conn,
            &[("SharedCore".to_string(), 1)],
            Some(&[(
                "SharedCore".to_string(),
                1,
                "SharedCore#1#u00:admitted".to_string(),
            )]),
            &h_arknights,
            5,
        )
        .unwrap();
        // Both source units are live, but the high-confidence noise targets are off-slate.
        // The guard must see the conditional edge and the entry-wide edge before LIMIT.
        let endpoint = |uid, suffix: &str| {
            (
                "SharedCore".to_owned(),
                uid,
                format!("SharedCore#{uid}#{suffix}"),
            )
        };
        let guard = super::list_candidate_dependencies_in_scope_conn(
            &conn,
            &[endpoint(1, "u00:admitted"), endpoint(1, "u14:noise")],
            &[endpoint(200, "u00:target"), endpoint(201, "u01:other")],
            &h_arknights,
            3,
        )
        .unwrap();
        assert_eq!(guard.len(), 2);
        assert!(guard.contains(&admitted_edge) && guard.contains(&entry_level_edge));
        assert!(
            super::list_candidate_dependencies_in_scope_conn(
                &conn,
                &[endpoint(1, "u00:admitted")],
                &[endpoint(200, "u01:other")],
                &h_arknights,
                3,
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(filtered, vec![admitted_edge, entry_level_edge]);
        assert!(
            filtered
                .iter()
                .all(|e| e.source_unit_id != "SharedCore#1#u14:noise")
        );

        // EXPLAIN QUERY PLAN proves both scoped source queries use v15 indexes without table scans.
        let unit_placeholders = sql_numbered_placeholders(3, 2);
        let explain_unit_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_dependencies_for_source_units_sql(&unit_placeholders, Some(5), 6)
        );
        let unit_plans: Vec<String> = {
            let mut stmt = conn
                .prepare(&explain_unit_sql)
                .expect("prepare unit scope explain");
            stmt.query_map(
                params![
                    "SharedCore",
                    1_i64,
                    "",
                    "SharedCore#1#u00:admitted",
                    &h_arknights,
                    5_i64
                ],
                |r| r.get::<_, String>(3),
            )
            .expect("query unit scope explain")
            .map(|r| r.expect("read unit scope explain"))
            .collect()
        };
        assert!(
            unit_plans
                .iter()
                .any(|d| d.contains("idx_world_ir_dependencies_source_unit_scope")),
            "expected idx_world_ir_dependencies_source_unit_scope, got {unit_plans:?}"
        );
        assert!(
            !unit_plans
                .iter()
                .any(|d| d.starts_with("SCAN world_ir_dependencies")),
            "must not full-scan world_ir_dependencies, got {unit_plans:?}"
        );

        let uid_placeholders = sql_numbered_placeholders(2, 1);
        let explain_scope_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_dependencies_for_sources_in_scope_sql(&uid_placeholders, 3, 4)
        );
        let scope_plans: Vec<String> = {
            let mut stmt = conn
                .prepare(&explain_scope_sql)
                .expect("prepare scope explain");
            stmt.query_map(params!["SharedCore", 1_i64, &h_arknights, 5_i64], |r| {
                r.get::<_, String>(3)
            })
            .expect("query scope explain")
            .map(|r| r.expect("read scope explain"))
            .collect()
        };
        assert!(
            scope_plans
                .iter()
                .any(|d| d.contains("idx_world_ir_dependencies_source_unit_scope")),
            "expected idx_world_ir_dependencies_source_unit_scope, got {scope_plans:?}"
        );
        assert!(
            !scope_plans
                .iter()
                .any(|d| d.starts_with("SCAN world_ir_dependencies")),
            "must not full-scan world_ir_dependencies, got {scope_plans:?}"
        );
    }

    #[test]
    fn codex_r1_p1_01_gen0_scoped_publish_rejects_stale_sibling_revision_in_tx() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v15 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 3);
        seed_world_book(&conn, "BookB", 10);

        // Concurrent update bumps BookB from rev 10 -> 11 BEFORE BookA publishes brand-new gen=0 scope [A, B].
        conn.execute(
            "UPDATE world_books SET revision = 11 WHERE name = 'BookB'",
            [],
        )
        .expect("bump BookB revision from 10 to 11");

        let scope_ab = vec!["BookA".to_string(), "BookB".to_string()];
        let h_ab = compute_scope_hash(&scope_ab);
        let now_ms = now_epoch_ms() + 10_000;
        let view_ab = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_ab.clone(),
            book_revision: 3,
            graph_generation: 0,
            graph_fingerprint: "fp-ab-stale-b10".to_string(),
            scope_books: scope_ab.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: now_ms,
            last_used_at_ms: now_ms,
        };
        let gs_ab = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: 3,
            graph_generation: 0,
            graph_fingerprint: "fp-ab-stale-b10".to_string(),
            scope_books: scope_ab,
            vector_linked_model_profile: String::new(),
            completed_at_ms: now_ms,
        };
        let cross_edge = CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00".to_string(),
            target_book: "BookB".to_string(),
            target_uid: 2,
            target_unit_id: "BookB#2#u00".to_string(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Positive,
            confidence: 0.90,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "BookB".to_string(),
        };

        let conflict = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(3),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(0),
                expected_sibling_revisions: vec![("BookB".to_string(), Some(10))],
                ..Default::default()
            },
            None,
            None,
            std::slice::from_ref(&cross_edge),
            &view_ab,
            Some(&gs_ab),
        )
        .expect_err("stale sibling BookB rev 10 vs live 11 must conflict inside write tx");
        assert!(matches!(conflict, DomainError::Conflict(_)));

        // Zero rows written to scope views, dependencies, or book graph state.
        let view_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM world_ir_book_scope_views", [], |r| {
                r.get(0)
            })
            .expect("count scope views");
        let dep_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM world_ir_dependencies", [], |r| {
                r.get(0)
            })
            .expect("count dependencies");
        let gs_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM world_ir_book_graph_state", [], |r| {
                r.get(0)
            })
            .expect("count graph state");
        assert_eq!(view_count, 0);
        assert_eq!(dep_count, 0);
        assert_eq!(gs_count, 0);

        // Absent sibling expected vs present sibling also conflicts cleanly.
        let created_conflict = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(3),
                expected_scope_generation: Some(0),
                expected_sibling_revisions: vec![("BookB".to_string(), None)],
                ..Default::default()
            },
            None,
            None,
            std::slice::from_ref(&cross_edge),
            &view_ab,
            None,
        )
        .expect_err("sibling absent expectation vs live rev 11 must conflict");
        assert!(matches!(created_conflict, DomainError::Conflict(_)));

        // Matching live sibling revision succeeds atomically.
        let gen1 = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(3),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(0),
                expected_sibling_revisions: vec![("BookB".to_string(), Some(11))],
                ..Default::default()
            },
            None,
            None,
            &[cross_edge],
            &view_ab,
            Some(&gs_ab),
        )
        .expect("matching live sibling revision must succeed");
        assert_eq!(gen1, 1);
    }

    #[test]
    fn codex_r1_p1_02_stale_background_active_scope_pointer_rejected_after_contraction() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v15 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 1);
        seed_world_book(&conn, "BookB", 1);
        seed_world_book(&conn, "BookC", 1);

        let scope_abc = vec![
            "BookA".to_string(),
            "BookB".to_string(),
            "BookC".to_string(),
        ];
        let scope_ab = vec!["BookA".to_string(), "BookB".to_string()];
        let h_abc = compute_scope_hash(&scope_abc);
        let h_ab = compute_scope_hash(&scope_ab);
        let base_ms = now_epoch_ms() + 10_000;

        let view_abc = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_abc.clone(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-abc-1".to_string(),
            scope_books: scope_abc.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms,
            last_used_at_ms: base_ms,
        };
        let gs_abc = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-abc-1".to_string(),
            scope_books: scope_abc.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms,
        };

        // 1. Seed initial active scope [A, B, C] (book_graph_generation 0 -> 1).
        let gen_abc_1 = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(1),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(0),
                expected_active_scope_books: Some(Vec::new()),
                ..Default::default()
            },
            None,
            None,
            &[],
            &view_abc,
            Some(&gs_abc),
        )
        .expect("seed active scope [A, B, C]");
        assert_eq!(gen_abc_1, 1);

        // 2. Foreground contracts active scope [A, B, C] -> [A, B] (book_graph_generation 1 -> 2).
        let view_ab = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_ab.clone(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-ab-contracted".to_string(),
            scope_books: scope_ab.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms + 1_000,
            last_used_at_ms: base_ms + 1_000,
        };
        let gs_ab = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-ab-contracted".to_string(),
            scope_books: scope_ab.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms + 1_000,
        };
        replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(1),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(1),
                expected_active_scope_books: Some(scope_abc.clone()),
                ..Default::default()
            },
            None,
            None,
            &[],
            &view_ab,
            Some(&gs_ab),
        )
        .expect("foreground contraction [A, B, C] -> [A, B]");

        // 3a. Stale background [A, B, C] writer with old book_graph_generation=1 is rejected.
        let err_stale_gen = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(1),
                expected_scope_generation: Some(gen_abc_1),
                expected_book_graph_generation: Some(1),
                expected_active_scope_books: Some(scope_abc.clone()),
                ..Default::default()
            },
            None,
            None,
            &[],
            &CompiledBookScopeView {
                graph_fingerprint: "fp-abc-stale-bg".to_string(),
                ..view_abc.clone()
            },
            Some(&CompiledBookGraphState {
                graph_fingerprint: "fp-abc-stale-bg".to_string(),
                ..gs_abc.clone()
            }),
        )
        .expect_err("stale background writer with old book_graph_generation must conflict");
        assert!(matches!(err_stale_gen, DomainError::Conflict(_)));

        // 3b. Even with current book_graph_generation=2, stale expected_active_scope_books=[A, B, C]
        // is rejected inside the same transaction so active pointer cannot revert!
        let err_stale_scope = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(1),
                expected_scope_generation: Some(gen_abc_1),
                expected_book_graph_generation: Some(2),
                expected_active_scope_books: Some(scope_abc.clone()),
                ..Default::default()
            },
            None,
            None,
            &[],
            &CompiledBookScopeView {
                graph_fingerprint: "fp-abc-stale-ptr".to_string(),
                ..view_abc.clone()
            },
            Some(&CompiledBookGraphState {
                graph_fingerprint: "fp-abc-stale-ptr".to_string(),
                ..gs_abc
            }),
        )
        .expect_err("stale expected_active_scope_books must conflict");
        assert!(matches!(err_stale_scope, DomainError::Conflict(_)));

        // Active pointer remains strictly [A, B] at graph_generation == 2!
        let active_state = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(active_state.len(), 1);
        assert_eq!(active_state[0].scope_books, scope_ab);
        assert_eq!(active_state[0].graph_generation, 2);
        assert_eq!(active_state[0].graph_fingerprint, "fp-ab-contracted");

        // 4. Pure cross-book scope view update (aliases=None, intra=None, book_graph_state=None)
        // succeeds for [A, B, C] WITHOUT touching the active pointer [A, B] or book_graph_generation.
        let gen_abc_2 = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(1),
                expected_scope_generation: Some(gen_abc_1),
                ..Default::default()
            },
            None,
            None,
            &[],
            &CompiledBookScopeView {
                graph_fingerprint: "fp-abc-pure-view".to_string(),
                ..view_abc
            },
            None,
        )
        .expect("pure cross-book view update must not touch shared book_graph_state");
        assert!(gen_abc_2 > gen_abc_1);
        let active_after_pure = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(active_after_pure[0].scope_books, scope_ab);
        assert_eq!(active_after_pure[0].graph_generation, 2);
    }

    #[test]
    fn codex_r1_p1_02_concurrent_different_scopes_mutating_shared_intra_graph_rejected_by_book_cas()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v15 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 2);
        seed_world_book(&conn, "BookX", 1);
        seed_world_book(&conn, "BookY", 1);

        let scope_base = vec!["BookA".to_string()];
        let scope_x = vec!["BookA".to_string(), "BookX".to_string()];
        let scope_y = vec!["BookA".to_string(), "BookY".to_string()];
        let h_base = compute_scope_hash(&scope_base);
        let h_x = compute_scope_hash(&scope_x);
        let h_y = compute_scope_hash(&scope_y);
        let base_ms = now_epoch_ms() + 10_000;

        // Seed initial book graph state at graph_generation == 1.
        replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(2),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(0),
                ..Default::default()
            },
            None,
            None,
            &[],
            &CompiledBookScopeView {
                book_name: "BookA".to_string(),
                scope_hash: h_base,
                book_revision: 2,
                graph_generation: 0,
                graph_fingerprint: "fp-base".to_string(),
                scope_books: scope_base.clone(),
                vector_linked_model_profile: String::new(),
                completed_at_ms: base_ms,
                last_used_at_ms: base_ms,
            },
            Some(&CompiledBookGraphState {
                book_name: "BookA".to_string(),
                book_revision: 2,
                graph_generation: 0,
                graph_fingerprint: "fp-base".to_string(),
                scope_books: scope_base.clone(),
                vector_linked_model_profile: String::new(),
                completed_at_ms: base_ms,
            }),
        )
        .expect("seed book_graph_generation = 1");

        let intra_from_x = vec![CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 2,
            target_unit_id: "BookA#2#u00".to_string(),
            relation: DependencyRelation::Requires,
            polarity: DependencyPolarity::Positive,
            confidence: 0.95,
            activation_confidence: 0.95,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "from-scope-x".to_string(),
        }];
        let intra_from_y = vec![CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 99,
            target_unit_id: "BookA#99#u00".to_string(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Positive,
            confidence: 0.70,
            activation_confidence: 0.70,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "from-scope-y-stale".to_string(),
        }];

        let view_x = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_x.clone(),
            book_revision: 2,
            graph_generation: 0,
            graph_fingerprint: "fp-scope-x".to_string(),
            scope_books: scope_x,
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms + 1_000,
            last_used_at_ms: base_ms + 1_000,
        };
        let view_y = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_y.clone(),
            book_revision: 2,
            graph_generation: 0,
            graph_fingerprint: "fp-scope-y".to_string(),
            scope_books: scope_y,
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms + 2_000,
            last_used_at_ms: base_ms + 2_000,
        };

        // Fail-safe: mutating shared intra_dependencies without expected_book_graph_generation returns InvalidData.
        let missing_cas_err = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(2),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: None,
                ..Default::default()
            },
            None,
            Some(&intra_from_x),
            &[],
            &view_x,
            None,
        )
        .expect_err("omitting expected_book_graph_generation on shared mutation must fail");
        assert!(matches!(missing_cas_err, DomainError::InvalidData(_)));

        // Scope X publishes shared intra_dependencies (with book_graph_state = None) using book_graph_generation = 1.
        replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(2),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(1),
                ..Default::default()
            },
            None,
            Some(&intra_from_x),
            &[],
            &view_x,
            None,
        )
        .expect("Scope X shared intra publish must succeed and bump book_graph_generation to 2");

        let state_after_x = list_book_graph_states_conn(&conn, &["BookA".to_string()]).unwrap();
        assert_eq!(state_after_x[0].graph_generation, 2);
        assert_eq!(state_after_x[0].scope_books, scope_base);
        assert_eq!(state_after_x[0].graph_fingerprint, "fp-base");

        // Concurrent Scope Y holding stale expected_book_graph_generation = 1 attempts to write intra_dependencies
        // (even on a completely different scope_hash and with book_graph_state = None) -> Conflict!
        let conflict_y = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(2),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(1),
                ..Default::default()
            },
            None,
            Some(&intra_from_y),
            &[],
            &view_y,
            None,
        )
        .expect_err("Scope Y with stale book_graph_generation=1 must conflict");
        assert!(matches!(conflict_y, DomainError::Conflict(_)));

        // Scope X's shared intra-book edges remain intact and Scope Y wrote zero scope view rows.
        assert_eq!(
            list_compiled_dependencies_in_scope_conn(&conn, &["BookA".to_string()], "").unwrap(),
            intra_from_x
        );
        assert!(
            list_book_scope_views_conn(&conn, &["BookA".to_string()], &h_y)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn codex_r1_p1_03_lru_evicted_and_recreated_scope_gets_higher_monotonic_generation_no_aba() {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v15 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookA", 4);
        seed_world_book(&conn, "BookX", 1);

        let scope_x = vec!["BookA".to_string(), "BookX".to_string()];
        let h_x = compute_scope_hash(&scope_x);
        let base_ms = now_epoch_ms() + 100_000;

        let make_cross = |target: &str, uid: i64, mention: &str| CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00".to_string(),
            target_book: target.to_string(),
            target_uid: uid,
            target_unit_id: format!("{target}#{uid}#u00"),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Positive,
            confidence: 0.88,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: mention.to_string(),
        };

        // 1. Publish Scope X -> gen_1 == 1.
        let view_x_v1 = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_x.clone(),
            book_revision: 4,
            graph_generation: 0,
            graph_fingerprint: "fp-x-v1".to_string(),
            scope_books: scope_x.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms,
            last_used_at_ms: base_ms + 1_000,
        };
        let gen_1 = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(4),
                expected_scope_generation: Some(0),
                ..Default::default()
            },
            None,
            None,
            &[make_cross("BookX", 10, "x-v1")],
            &view_x_v1,
            None,
        )
        .expect("publish Scope X v1");
        assert_eq!(gen_1, 1);

        // 2. Publish 8 other scopes (S1..S8) with newer timestamps -> Scope X is LRU-evicted.
        for idx in 1..=MAX_CACHED_SCOPE_VIEWS_PER_BOOK {
            let sib = format!("ScopeBook{idx}");
            let s_books = vec!["BookA".to_string(), sib.clone()];
            let s_hash = compute_scope_hash(&s_books);
            let s_view = CompiledBookScopeView {
                book_name: "BookA".to_string(),
                scope_hash: s_hash,
                book_revision: 4,
                graph_generation: 0,
                graph_fingerprint: format!("fp-s-{idx}"),
                scope_books: s_books,
                vector_linked_model_profile: String::new(),
                completed_at_ms: base_ms + (idx as i64 + 1) * 1_000,
                last_used_at_ms: base_ms + (idx as i64 + 1) * 1_000,
            };
            replace_book_scoped_semantic_graph(
                &mut conn,
                "BookA",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(4),
                    expected_scope_generation: Some(0),
                    ..Default::default()
                },
                None,
                None,
                &[make_cross(&sib, idx as i64, &format!("s-{idx}"))],
                &s_view,
                None,
            )
            .expect("publish S1..S8 scope");
        }

        assert!(
            list_book_scope_views_conn(&conn, &["BookA".to_string()], &h_x)
                .unwrap()
                .is_empty(),
            "Scope X must be LRU-evicted after publishing S1..S8"
        );

        // 3. Recreate Scope X -> MUST receive monotonic gen_recreated >= 10 (NEVER 1 again!).
        let recreated_edge = make_cross("BookX", 20, "x-recreated");
        let view_x_recreated = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_x.clone(),
            book_revision: 4,
            graph_generation: 0,
            graph_fingerprint: "fp-x-recreated".to_string(),
            scope_books: scope_x,
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms + 50_000,
            last_used_at_ms: base_ms + 50_000,
        };
        let gen_recreated = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(4),
                expected_scope_generation: Some(0),
                ..Default::default()
            },
            None,
            None,
            std::slice::from_ref(&recreated_edge),
            &view_x_recreated,
            None,
        )
        .expect("recreate evicted Scope X");
        assert!(
            gen_recreated >= 10 && gen_recreated > gen_1,
            "recreated Scope X generation must be >= 10 and > gen_1 ({gen_1}), got {gen_recreated}"
        );

        // 4. Stale writer from before eviction holding expected_scope_generation = Some(gen_1)
        // MUST fail with Conflict and NEVER overwrite recreated Scope X (zero ABA!).
        let stale_aba = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(4),
                expected_scope_generation: Some(gen_1),
                ..Default::default()
            },
            None,
            None,
            &[make_cross("BookX", 999, "stale-aba-overwrite")],
            &CompiledBookScopeView {
                graph_fingerprint: "fp-stale-aba".to_string(),
                ..view_x_recreated
            },
            None,
        )
        .expect_err("stale writer with pre-eviction gen_1 must conflict on recreated Scope X");
        assert!(matches!(stale_aba, DomainError::Conflict(_)));

        let surviving_views =
            list_book_scope_views_conn(&conn, &["BookA".to_string()], &h_x).unwrap();
        assert_eq!(surviving_views.len(), 1);
        assert_eq!(surviving_views[0].graph_generation, gen_recreated);
        assert_eq!(surviving_views[0].graph_fingerprint, "fp-x-recreated");
        assert_eq!(
            list_compiled_dependencies_in_scope_conn(&conn, &["BookA".to_string()], &h_x).unwrap(),
            vec![recreated_edge]
        );
    }

    #[test]
    fn prune_and_delete_unrelated_character_book_preserves_active_global_book_graph_state_and_read_only_book_gen_cas()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init v15 db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        let now = 1_700_000_900_000_i64;
        for (book, rev) in [("BookA", 1_i64), ("BookB", 1_i64), ("BookC", 1_i64)] {
            seed_world_book(&conn, book, rev);
        }

        let scope_ab = vec!["BookA".to_string(), "BookB".to_string()];
        let h_ab = compute_scope_hash(&scope_ab);
        let scope_ac = vec!["BookA".to_string(), "BookC".to_string()];
        let h_ac = compute_scope_hash(&scope_ac);

        let make_cross = |target_book: &str, target_uid: i64| CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00:core".to_string(),
            target_book: target_book.to_string(),
            target_uid,
            target_unit_id: String::new(),
            relation: DependencyRelation::Triggers,
            polarity: DependencyPolarity::Positive,
            confidence: 0.96,
            activation_confidence: 0.96,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: target_book.to_string(),
        };

        // 1. Publish Scope [A, C] first, then switch active scope to [A, B] under M1.
        let view_ac = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_ac.clone(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-ac".to_string(),
            scope_books: scope_ac.clone(),
            vector_linked_model_profile: "M1".to_string(),
            completed_at_ms: now,
            last_used_at_ms: now,
        };
        let state_ac = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-ac".to_string(),
            scope_books: scope_ac.clone(),
            vector_linked_model_profile: "M1".to_string(),
            completed_at_ms: now,
        };
        replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(1),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(0),
                ..Default::default()
            },
            None,
            Some(&[]),
            &[make_cross("BookC", 201)],
            &view_ac,
            Some(&state_ac),
        )
        .expect("publish [A, C]");

        let view_ab = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_ab.clone(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-ab".to_string(),
            scope_books: scope_ab.clone(),
            vector_linked_model_profile: "M1".to_string(),
            completed_at_ms: now + 1000,
            last_used_at_ms: now + 1000,
        };
        let state_ab = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: 1,
            graph_generation: 0,
            graph_fingerprint: "fp-ab".to_string(),
            scope_books: scope_ab.clone(),
            vector_linked_model_profile: "M1".to_string(),
            completed_at_ms: now + 1000,
        };
        replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(1),
                expected_scope_generation: Some(0),
                expected_book_graph_generation: Some(1),
                ..Default::default()
            },
            None,
            None,
            &[make_cross("BookB", 101)],
            &view_ab,
            Some(&state_ab),
        )
        .expect("switch active to [A, B]");

        // 2. Scope-only publish with stale `expected_book_graph_generation = Some(1)` (actual = 2)
        //    MUST fail atomically with Conflict even when `aliases/intra/book_graph_state` are None!
        let stale_ro_cas = replace_book_scoped_semantic_graph(
            &mut conn,
            "BookA",
            &ScopedSemanticGraphCas {
                expected_book_revision: Some(1),
                expected_scope_generation: Some(1),
                expected_book_graph_generation: Some(1),
                ..Default::default()
            },
            None,
            None,
            &[make_cross("BookC", 201)],
            &view_ac,
            None,
        )
        .expect_err("scope-only write with stale expected_book_graph_generation must conflict");
        assert!(matches!(stale_ro_cas, DomainError::Conflict(_)));

        // 3. Prune BookC's old uid=201 -> MUST invalidate (BookA, H_ac) WITHOUT wiping BookA's
        //    active [A, B] `world_ir_book_graph_state` or its M1 profile!
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("begin prune tx");
        prune_stale_book_ir_in_tx(&tx, "BookC", &[(202, "sha-new".to_string())])
            .expect("prune BookC#201");
        tx.commit().expect("commit prune tx");

        let active_state = list_book_graph_states_conn(&conn, &["BookA".to_string()])
            .unwrap()
            .into_iter()
            .next()
            .expect("BookA active state survives");
        assert!(active_state.is_complete());
        assert_eq!(active_state.scope_books, scope_ab);
        assert_eq!(active_state.vector_linked_model_profile, "M1");

        let ac_view_after_prune = list_book_scope_views_conn(&conn, &["BookA".to_string()], &h_ac)
            .unwrap()
            .into_iter()
            .next()
            .expect("[A, C] view exists");
        assert!(
            !ac_view_after_prune.is_complete(),
            "[A, C] view must be invalidated when BookC#201 is pruned"
        );

        // 4. Delete BookC entirely -> BookA's active [A, B] `world_ir_book_graph_state` STILL stays
        //    100% intact under M1!
        let tx2 = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("begin delete tx");
        delete_book_ir_in_tx(&tx2, "BookC").expect("delete BookC IR");
        tx2.commit().expect("commit delete tx");

        let active_state_after_delete = list_book_graph_states_conn(&conn, &["BookA".to_string()])
            .unwrap()
            .into_iter()
            .next()
            .expect("BookA active state survives BookC deletion");
        assert!(active_state_after_delete.is_complete());
        assert_eq!(active_state_after_delete.scope_books, scope_ab);
        assert_eq!(active_state_after_delete.vector_linked_model_profile, "M1");
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_world_entry(
        conn: &Connection,
        book_name: &str,
        uid: i64,
        comment: &str,
        keys_text: &str,
        content: &str,
        content_sha256: &str,
        disabled: bool,
    ) {
        conn.execute(
            "INSERT INTO world_entries (
                book_name, entry_key, uid, comment, keys_text, content,
                content_sha256, disabled, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1000)",
            params![
                book_name,
                uid.to_string(),
                uid,
                comment,
                keys_text,
                content,
                content_sha256,
                i64::from(disabled),
            ],
        )
        .expect("seed world_entries row");
    }

    #[test]
    fn search_source_units_fts_aggregates_multi_clue_rare_terms_filters_unsafe_and_augments_missing_evidence()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        drop(SqliteLibrary::open(temp.path()).expect("init db"));
        let mut conn = Connection::open(library_db_path(temp.path())).expect("open sqlite");

        seed_world_book(&conn, "BookMain", 1);
        seed_world_book(&conn, "BookOther", 1);

        // UID 10: multi-unit entry with 3 distinct clue units + 1 unrelated unit.
        let s10_0 = "白玉灯笼挂在长廊北侧，并刻有绯红纹章。";
        let s10_1 = "后厨常备冰镇酸梅汤与手打椒盐饼，学徒赞不绝口。";
        let s10_2 = "城邦守卫按三班轮值巡检城门。";
        let s10_3 = "平日偏爱临摹碑帖与修剪盆景。";
        let content_10 = format!("{s10_0}\n{s10_1}\n{s10_2}\n{s10_3}");
        let off_10_1 = s10_0.len() + 1;
        let off_10_2 = off_10_1 + s10_1.len() + 1;
        let off_10_3 = off_10_2 + s10_2.len() + 1;
        seed_world_entry(
            &conn,
            "BookMain",
            10,
            "档案甲",
            "",
            &content_10,
            "sha-10",
            false,
        );

        // UID 20: long static entry with rare clue "墨溪渡" + nearby detail "朱砂爆竹" dropped from summary.
        let prefix_20 = "序章：旧城巡夜记录。".repeat(12);
        let clue_20 = "在墨溪渡画卷深处，众人借助朱砂爆竹破开了迷雾幻境，成功脱身。";
        let suffix_20 = "附注：后续归档无异常。".repeat(12);
        let content_20 = format!("{prefix_20}{clue_20}{suffix_20}");
        seed_world_entry(
            &conn,
            "BookMain",
            20,
            "旧城纪要",
            "",
            &content_20,
            "sha-20",
            false,
        );

        // UID 30 & 31: common-clue entries sharing "城邦守卫".
        let content_30 = "城邦守卫巡逻，城邦守卫值班，城邦守卫换岗。";
        let content_31 = "城邦守卫负责夜间宵禁登记。";
        seed_world_entry(
            &conn,
            "BookMain",
            30,
            "值守录",
            "",
            content_30,
            "sha-30",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            31,
            "宵禁录",
            "",
            content_31,
            "sha-31",
            false,
        );

        // Excluded entries (all match "墨溪渡" in FTS or metadata to verify every gate).
        let excl_content = "墨溪渡旧桥碑文记录。";
        seed_world_entry(
            &conn,
            "BookMain",
            40,
            "禁用条目",
            "",
            excl_content,
            "sha-40",
            true,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            41,
            "漂移条目",
            "",
            excl_content,
            "sha-41-new",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            42,
            "后台条目",
            "",
            excl_content,
            "sha-42",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            43,
            "系统条目",
            "",
            excl_content,
            "sha-43",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            44,
            "门控条目",
            "",
            excl_content,
            "sha-44",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            45,
            "动态条目",
            "",
            excl_content,
            "sha-45",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            46,
            "可执行条目",
            "",
            excl_content,
            "sha-46",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            47,
            "资产条目",
            "",
            excl_content,
            "sha-47",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            48,
            "兄弟动态条目",
            "",
            excl_content,
            "sha-48",
            false,
        );
        let ejs_content = "前情：<% if (getvar('flag')) { %>墨溪渡密道<% } %>";
        seed_world_entry(
            &conn,
            "BookMain",
            49,
            "原始EJS",
            "",
            ejs_content,
            "sha-49",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            50,
            "墨溪渡注释",
            "墨溪渡关键词",
            "纯正文未提任何渡口。",
            "sha-50",
            false,
        );
        seed_world_entry(
            &conn,
            "BookMain",
            51,
            "坏Span",
            "",
            excl_content,
            "sha-51",
            false,
        );
        seed_world_entry(
            &conn,
            "BookOther",
            60,
            "他书条目",
            "",
            excl_content,
            "sha-60",
            false,
        );

        let make_span_unit = |book: &str,
                              uid: i64,
                              sha: &str,
                              suffix: &str,
                              title: &str,
                              compact_text: &str,
                              byte_start: usize,
                              byte_end: usize| {
            let mut u = make_unit(book, uid, sha, suffix, title, compact_text, "", &[]);
            u.byte_start = byte_start;
            u.byte_end = byte_end;
            u
        };

        let mut e42 = make_entry("BookMain", 42, "sha-42");
        e42.audience = EntryAudience::BackgroundUpdaterOnly;
        let mut e43 = make_entry("BookMain", 43, "sha-43");
        e43.audience = EntryAudience::SystemOnly;
        let mut e44 = make_entry("BookMain", 44, "sha-44");
        e44.guarded_external_predicate = Some("getvar('secret') == 1".to_string());
        let mut e45 = make_entry("BookMain", 45, "sha-45");
        e45.requires_runtime_eval = true;
        let mut e46 = make_entry("BookMain", 46, "sha-46");
        e46.role_kind = EntrySemanticRole::Executable;
        let mut e47 = make_entry("BookMain", 47, "sha-47");
        e47.role_kind = EntrySemanticRole::AssetComponent;
        let mut u48_dyn = make_span_unit(
            "BookMain",
            48,
            "sha-48",
            "u01:dyn",
            "动态分支",
            "动态片断",
            0,
            excl_content.len(),
        );
        u48_dyn.requires_runtime_eval = true;

        let bundles = vec![
            CompiledEntryBundle {
                entry: make_entry("BookMain", 10, "sha-10"),
                units: vec![
                    make_span_unit(
                        "BookMain",
                        10,
                        "sha-10",
                        "u00:deco",
                        "北廊灯饰",
                        "北廊灯饰，白玉灯笼配绯红纹章",
                        0,
                        s10_0.len(),
                    ),
                    make_span_unit(
                        "BookMain",
                        10,
                        "sha-10",
                        "u01:kitchen",
                        "后厨记录",
                        "后厨日常点心记录",
                        off_10_1,
                        off_10_1 + s10_1.len(),
                    ),
                    make_span_unit(
                        "BookMain",
                        10,
                        "sha-10",
                        "u02:guard",
                        "城门轮值",
                        "城邦守卫轮值说明",
                        off_10_2,
                        off_10_2 + s10_2.len(),
                    ),
                    make_span_unit(
                        "BookMain",
                        10,
                        "sha-10",
                        "u03:hobby",
                        "日常爱好",
                        "临摹碑帖与修剪盆景",
                        off_10_3,
                        off_10_3 + s10_3.len(),
                    ),
                ],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 20, "sha-20"),
                units: vec![make_span_unit(
                    "BookMain",
                    20,
                    "sha-20",
                    "u00:story",
                    "旧城巡夜",
                    "旧城巡夜事件归档摘要。",
                    0,
                    content_20.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 30, "sha-30"),
                units: vec![make_span_unit(
                    "BookMain",
                    30,
                    "sha-30",
                    "u00:duty",
                    "值守录",
                    "城邦守卫值守摘要",
                    0,
                    content_30.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 31, "sha-31"),
                units: vec![make_span_unit(
                    "BookMain",
                    31,
                    "sha-31",
                    "u00:curfew",
                    "宵禁录",
                    "城邦守卫宵禁摘要",
                    0,
                    content_31.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 40, "sha-40"),
                units: vec![make_span_unit(
                    "BookMain",
                    40,
                    "sha-40",
                    "u00",
                    "禁用",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 41, "sha-41-old"),
                units: vec![make_span_unit(
                    "BookMain",
                    41,
                    "sha-41-old",
                    "u00",
                    "漂移",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: e42,
                units: vec![make_span_unit(
                    "BookMain",
                    42,
                    "sha-42",
                    "u00",
                    "后台",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: e43,
                units: vec![make_span_unit(
                    "BookMain",
                    43,
                    "sha-43",
                    "u00",
                    "系统",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: e44,
                units: vec![make_span_unit(
                    "BookMain",
                    44,
                    "sha-44",
                    "u00",
                    "门控",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: e45,
                units: vec![make_span_unit(
                    "BookMain",
                    45,
                    "sha-45",
                    "u00",
                    "动态",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: e46,
                units: vec![make_span_unit(
                    "BookMain",
                    46,
                    "sha-46",
                    "u00",
                    "可执行",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: e47,
                units: vec![make_span_unit(
                    "BookMain",
                    47,
                    "sha-47",
                    "u00",
                    "资产",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 48, "sha-48"),
                units: vec![
                    make_span_unit(
                        "BookMain",
                        48,
                        "sha-48",
                        "u00:static",
                        "静态片断",
                        "摘要",
                        0,
                        excl_content.len(),
                    ),
                    u48_dyn,
                ],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 49, "sha-49"),
                units: vec![make_span_unit(
                    "BookMain",
                    49,
                    "sha-49",
                    "u00:ejs",
                    "EJS条目",
                    "摘要",
                    0,
                    ejs_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 50, "sha-50"),
                units: vec![make_span_unit(
                    "BookMain",
                    50,
                    "sha-50",
                    "u00:meta",
                    "元数据",
                    "纯正文未提任何渡口。",
                    0,
                    "纯正文未提任何渡口。".len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookMain", 51, "sha-51"),
                units: vec![make_span_unit(
                    "BookMain",
                    51,
                    "sha-51",
                    "u00:badspan",
                    "坏Span",
                    "摘要",
                    1,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry("BookOther", 60, "sha-60"),
                units: vec![make_span_unit(
                    "BookOther",
                    60,
                    "sha-60",
                    "u00",
                    "他书",
                    "摘要",
                    0,
                    excl_content.len(),
                )],
                triples: Vec::new(),
            },
        ];

        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("begin tx");
        upsert_compiled_book_bundles_in_tx(&tx, &bundles, None).expect("upsert bundles");
        tx.commit().expect("commit bundles");

        let scoped = vec!["BookMain".to_string()];

        // 1. Sub-3-char terms never trigger a full scan and return empty.
        let short_only = search_source_units_fts_conn(
            &conn,
            &["短词".to_string(), "x".to_string(), "  ".to_string()],
            &scoped,
            5,
        )
        .expect("short-only query");
        assert!(short_only.is_empty());

        // 2. Main multi-clue + rare-term + diversity + snippet augmentation query.
        let terms: Vec<String> = [
            "白玉灯笼",
            "白玉灯",
            "玉灯笼",
            "绯红纹章",
            "手打椒盐饼",
            "墨溪渡",
            "城邦守卫",
            "短词",
            "x",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let hits = search_source_units_fts_conn(&conn, &terms, &scoped, 4).expect("source fts");
        let ids: Vec<&str> = hits.iter().map(|h| h.unit.unit_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "BookMain#10#u00:deco",
                "BookMain#10#u01:kitchen",
                "BookMain#20#u00:story",
                "BookMain#30#u00:duty",
            ],
            "expected multi-clue entry capped at 2 units, rare UID 20 before common UID 30, and all unsafe/out-of-scope entries excluded: {ids:?}"
        );

        // Rank bounds & monotonicity: strictly positive, max 1.0, top hit == 1.0.
        assert!((hits[0].rank - 1.0).abs() < 1e-6);
        for hit in &hits {
            assert!(
                hit.rank > 0.0 && hit.rank <= 1.0,
                "invalid rank: {}",
                hit.rank
            );
        }
        for pair in hits.windows(2) {
            assert!(pair[0].rank >= pair[1].rank);
        }

        // Unit whose compact_text already contains all matched clues stays unmodified.
        assert_eq!(hits[0].unit.compact_text, "北廊灯饰，白玉灯笼配绯红纹章");

        // Unit missing matched clue prepends concise excerpt while keeping compact_text & span.
        assert!(hits[1].unit.compact_text.starts_with("[原文摘录] "));
        assert!(hits[1].unit.compact_text.contains("手打椒盐饼"));
        assert!(hits[1].unit.compact_text.ends_with("后厨日常点心记录"));
        assert_eq!(hits[1].unit.byte_start, off_10_1);
        assert_eq!(hits[1].unit.byte_end, off_10_1 + s10_1.len());

        // Long UID 20 prepends bounded excerpt window capturing both "墨溪渡" and nearby "朱砂爆竹"
        // without dumping the whole entry or altering span/persisted compact_text.
        assert!(hits[2].unit.compact_text.starts_with("[原文摘录] "));
        assert!(hits[2].unit.compact_text.contains("墨溪渡"));
        assert!(hits[2].unit.compact_text.contains("朱砂爆竹"));
        assert!(
            hits[2]
                .unit
                .compact_text
                .ends_with("旧城巡夜事件归档摘要。")
        );
        assert!(hits[2].unit.compact_text.chars().count() < content_20.chars().count());
        assert_eq!(hits[2].unit.byte_start, 0);
        assert_eq!(hits[2].unit.byte_end, content_20.len());

        let persisted = get_compiled_unit_conn(&conn, "BookMain#20#u00:story")
            .expect("read persisted unit")
            .expect("persisted unit exists");
        assert_eq!(persisted.compact_text, "旧城巡夜事件归档摘要。");

        // 3. Over-64 terms and FTS5 metacharacters are capped and safely quoted.
        let mut many_terms = vec!["墨溪渡".to_string(), "foo\"bar:baz(1)".to_string()];
        for idx in 0..70 {
            many_terms.push(format!("占位词条{idx:03}"));
        }
        let capped_hits =
            search_source_units_fts_conn(&conn, &many_terms, &scoped, 4).expect("capped terms");
        assert_eq!(capped_hits.len(), 1);
        assert_eq!(capped_hits[0].unit.unit_id, "BookMain#20#u00:story");
    }
}
