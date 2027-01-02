use std::collections::HashSet;

use sha2::{Digest as _, Sha256};
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Transaction, params};
use tt_adapter_storage_core::sqlite::world_compiler_sql::delete_book_ir_in_tx;
use tt_adapter_storage_core::sqlite::world_info_sql::rebuild_book_world_edges_in_tx;
use tt_adapter_storage_core::sqlite::{
    WORLD_BOOKS_REVISION_WATERMARK_KEY, exec, map_sqlite_error, next_monotonic_revision_in_tx,
    query_optional, raise_revision_watermark_in_tx,
};
use tt_domain::errors::DomainError;
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use super::envelope::{
    LumenRecordPayload, RECORD_SCHEMA_VERSION, WorldEntryRecord, WorldIrBookGraphStateRecord,
    WorldIrBookManifestRecord, WorldIrBookScopeViewRecord, WorldIrDependencyRecord,
    WorldIrEntityAliasRecord, WorldIrEntryRecord, WorldIrTripleRecord, WorldIrUnitRecord,
    encode_record, validate_json_str,
};
use super::key_codec::encode_record_path;
use super::meta_cache::{DOMAIN_WORLD_BOOK, ProjectionScanCache};
use super::non_negative_ms;
use super::targets::{PREFIX_WORLD_BOOKS, PREFIX_WORLD_COMPILER_IR};

fn build_world_book_record(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let Some((name, display_name, book_meta_raw, entry_key_order_json, updated_at_ms)) =
        query_optional(
            conn,
            "SELECT name, display_name, book_meta_raw, entry_key_order_json, updated_at_ms
             FROM world_books
             WHERE name = ?1",
            [book_name],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
            "Read world_books row for LREC projection",
        )?
    else {
        return Ok(None);
    };

    let mut stmt = conn
        .prepare(
            "SELECT entry_key, uid, display_order, comment, content, content_sha256,
                    token_count, l0_line, l1_card, l1_source, l1_content_sha256,
                    disabled, constant, vectorized, selective, selective_logic,
                    keys_json, keys_text, secondary_keys_json, position, depth, role,
                    outlet_name, probability, use_probability, ignore_budget,
                    scan_depth, case_sensitive, match_whole_words,
                    exclude_recursion, prevent_recursion, delay_until_recursion,
                    sticky, cooldown, delay, inclusion_group, group_override,
                    group_weight, use_group_scoring, triggers_json,
                    character_filter_json, decorators_json, match_sources_mask,
                    extra_raw_json, updated_at_ms
             FROM world_entries
             WHERE book_name = ?1
             ORDER BY entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare read world_entries for LREC projection", e))?;
    let entries: Vec<WorldEntryRecord> = stmt
        .query_map([&name], |r| {
            Ok(WorldEntryRecord {
                entry_key: r.get(0)?,
                uid: r.get(1)?,
                display_order: r.get(2)?,
                comment: r.get(3)?,
                content: r.get(4)?,
                content_sha256: r.get(5)?,
                token_count: r.get(6)?,
                l0_line: r.get(7)?,
                l1_card: r.get(8)?,
                l1_source: r.get(9)?,
                l1_content_sha256: r.get(10)?,
                disabled: r.get(11)?,
                constant: r.get(12)?,
                vectorized: r.get(13)?,
                selective: r.get(14)?,
                selective_logic: r.get(15)?,
                keys_json: r.get(16)?,
                keys_text: r.get(17)?,
                secondary_keys_json: r.get(18)?,
                position: r.get(19)?,
                depth: r.get(20)?,
                role: r.get(21)?,
                outlet_name: r.get(22)?,
                probability: r.get(23)?,
                use_probability: r.get(24)?,
                ignore_budget: r.get(25)?,
                scan_depth: r.get(26)?,
                case_sensitive: r.get(27)?,
                match_whole_words: r.get(28)?,
                exclude_recursion: r.get(29)?,
                prevent_recursion: r.get(30)?,
                delay_until_recursion: r.get(31)?,
                sticky: r.get(32)?,
                cooldown: r.get(33)?,
                delay: r.get(34)?,
                inclusion_group: r.get(35)?,
                group_override: r.get(36)?,
                group_weight: r.get(37)?,
                use_group_scoring: r.get(38)?,
                triggers_json: r.get(39)?,
                character_filter_json: r.get(40)?,
                decorators_json: r.get(41)?,
                match_sources_mask: r.get(42)?,
                extra_raw_json: r.get(43)?,
                updated_at_ms: r.get(44)?,
            })
        })
        .map_err(|e| map_sqlite_error("Query world_entries for LREC projection", e))?
        .collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read world_entries row for LREC projection", e))?;

    let modified_ms = non_negative_ms(updated_at_ms);
    let payload = LumenRecordPayload::WorldBook {
        schema_version: RECORD_SCHEMA_VERSION,
        name,
        display_name,
        book_meta_raw,
        entry_key_order_json,
        updated_at_ms,
        entries,
    };
    let bytes = encode_record(&payload)?;
    Ok(Some((bytes, modified_ms)))
}

pub(super) fn project_world_books(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare("SELECT name FROM world_books ORDER BY name ASC")
        .map_err(|e| map_sqlite_error("Prepare project world_books names", e))?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|e| map_sqlite_error("Query project world_books names", e))?
        .collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read project world_book name", e))?;

    for name in names {
        if name.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_WORLD_BOOKS, &[&name]);
        if !include_path(&rel_path) {
            continue;
        }
        let Some((bytes, modified_ms)) = build_world_book_record(conn, &name)? else {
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

pub(super) fn scan_world_books_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    // Uses covering index `idx_world_books_sync_meta` so warm scans NEVER touch `world_entries`
    // or overflow JSON pages. SQLite triggers on both `world_books` and `world_entries` purge
    // `sync_projection_meta_cache` immediately on any insert/update/delete.
    let mut book_stmt = conn
        .prepare(
            "SELECT name, revision, entry_count, updated_at_ms
             FROM world_books
             ORDER BY name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan world_books metadata", e))?;
    let book_rows = book_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan world_books metadata", e))?;

    for row in book_rows {
        let (name, revision, entry_count, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan world_books metadata row", e))?;
        if name.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_WORLD_BOOKS, &[&name]);
        if !include_path(&rel_path) {
            continue;
        }
        let fingerprint = format!("lrec:v1:wb:{name}:{revision}:{entry_count}:{updated_at_ms}");
        let modified_ms = non_negative_ms(updated_at_ms);
        let size_bytes = if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
            hit.projected_size
        } else {
            let Some((bytes, computed_ms)) = build_world_book_record(conn, &name)? else {
                continue;
            };
            let len = bytes.len() as u64;
            cache.record_computed_with_handoff(
                rel_path.clone(),
                DOMAIN_WORLD_BOOK,
                name,
                fingerprint,
                bytes,
                computed_ms,
            );
            len
        };
        entries_out.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

pub(super) fn read_world_book_file(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    if book_name.is_empty() {
        return Ok(None);
    }
    let Some((bytes, modified_ms)) = build_world_book_record(conn, book_name)? else {
        return Ok(None);
    };
    Ok(Some(SyncProjectedFile {
        relative_path: encode_record_path(PREFIX_WORLD_BOOKS, &[book_name]),
        bytes,
        modified_ms,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_world_book_upsert_in_tx(
    tx: &Transaction<'_>,
    target_book_name: &str,
    name: String,
    display_name: String,
    book_meta_raw: String,
    entry_key_order_json: String,
    payload_updated_at_ms: i64,
    entries: Vec<WorldEntryRecord>,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if name != target_book_name {
        return Err(DomainError::InvalidData(format!(
            "WorldBook sync payload key mismatch: path expects '{target_book_name}', payload has '{name}'"
        )));
    }
    if name.is_empty() {
        return Err(DomainError::InvalidData(
            "WorldBook sync payload has empty book name".to_owned(),
        ));
    }
    validate_json_str("world_book.book_meta_raw", &book_meta_raw)?;
    validate_json_str("world_book.entry_key_order_json", &entry_key_order_json)?;

    let mut seen_entry_keys = HashSet::<&str>::with_capacity(entries.len());
    for entry in &entries {
        if !seen_entry_keys.insert(entry.entry_key.as_str()) {
            return Err(DomainError::InvalidData(format!(
                "Duplicate world entry_key '{}' in WorldBook '{name}'",
                entry.entry_key
            )));
        }
        if !matches!(entry.l1_source.as_str(), "auto" | "manual" | "llm") {
            return Err(DomainError::InvalidData(format!(
                "Invalid l1_source '{}' in WorldBook '{name}' entry '{}'",
                entry.l1_source, entry.entry_key
            )));
        }
        validate_json_str("world_entry.keys_json", &entry.keys_json)?;
        validate_json_str(
            "world_entry.secondary_keys_json",
            &entry.secondary_keys_json,
        )?;
        validate_json_str("world_entry.triggers_json", &entry.triggers_json)?;
        if let Some(ref filter) = entry.character_filter_json {
            validate_json_str("world_entry.character_filter_json", filter)?;
        }
        validate_json_str("world_entry.decorators_json", &entry.decorators_json)?;
        validate_json_str("world_entry.extra_raw_json", &entry.extra_raw_json)?;
    }

    let effective_updated_at_ms = if payload_updated_at_ms > 0 {
        payload_updated_at_ms
    } else {
        mtime_ms
    };
    let existing_revision: Option<i64> = query_optional(
        tx,
        "SELECT revision FROM world_books WHERE name = ?1",
        [&name],
        |r| r.get(0),
        "Read existing world_book revision for LREC sync upsert",
    )?;
    let next_revision = next_monotonic_revision_in_tx(
        tx,
        WORLD_BOOKS_REVISION_WATERMARK_KEY,
        existing_revision.unwrap_or(0),
    )?;

    exec(
        tx,
        "INSERT INTO world_books (
            name, display_name, book_meta_raw, entry_key_order_json,
            entry_count, revision, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(name) DO UPDATE SET
            display_name = excluded.display_name,
            book_meta_raw = excluded.book_meta_raw,
            entry_key_order_json = excluded.entry_key_order_json,
            entry_count = excluded.entry_count,
            revision = excluded.revision,
            updated_at_ms = excluded.updated_at_ms",
        params![
            name,
            display_name,
            book_meta_raw,
            entry_key_order_json,
            entries.len() as i64,
            next_revision,
            effective_updated_at_ms,
        ],
        "Upsert LREC sync world_book",
    )?;

    exec(
        tx,
        "DELETE FROM world_entries WHERE book_name = ?1",
        [&name],
        "Clear world_entries before LREC sync replace",
    )?;

    let mut insert_stmt = tx
        .prepare_cached(
            "INSERT INTO world_entries (
                book_name, entry_key, uid, display_order, comment, content, content_sha256,
                token_count, l0_line, l1_card, l1_source, l1_content_sha256,
                disabled, constant, vectorized, selective, selective_logic,
                keys_json, keys_text, secondary_keys_json, position, depth, role,
                outlet_name, probability, use_probability, ignore_budget,
                scan_depth, case_sensitive, match_whole_words,
                exclude_recursion, prevent_recursion, delay_until_recursion,
                sticky, cooldown, delay, inclusion_group, group_override,
                group_weight, use_group_scoring, triggers_json,
                character_filter_json, decorators_json, match_sources_mask,
                extra_raw_json, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23,
                ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33,
                ?34, ?35, ?36, ?37, ?38, ?39, ?40, ?41, ?42, ?43, ?44,
                ?45, ?46
             )",
        )
        .map_err(|e| map_sqlite_error("Prepare insert LREC sync world_entries", e))?;

    for entry in entries {
        let entry_mtime = if entry.updated_at_ms > 0 {
            entry.updated_at_ms
        } else {
            effective_updated_at_ms
        };
        insert_stmt
            .execute(params![
                name,
                entry.entry_key,
                entry.uid,
                entry.display_order,
                entry.comment,
                entry.content,
                entry.content_sha256,
                entry.token_count,
                entry.l0_line,
                entry.l1_card,
                entry.l1_source,
                entry.l1_content_sha256,
                entry.disabled,
                entry.constant,
                entry.vectorized,
                entry.selective,
                entry.selective_logic,
                entry.keys_json,
                entry.keys_text,
                entry.secondary_keys_json,
                entry.position,
                entry.depth,
                entry.role,
                entry.outlet_name,
                entry.probability,
                entry.use_probability,
                entry.ignore_budget,
                entry.scan_depth,
                entry.case_sensitive,
                entry.match_whole_words,
                entry.exclude_recursion,
                entry.prevent_recursion,
                entry.delay_until_recursion,
                entry.sticky,
                entry.cooldown,
                entry.delay,
                entry.inclusion_group,
                entry.group_override,
                entry.group_weight,
                entry.use_group_scoring,
                entry.triggers_json,
                entry.character_filter_json,
                entry.decorators_json,
                entry.match_sources_mask,
                entry.extra_raw_json,
                entry_mtime,
            ])
            .map_err(|e| map_sqlite_error("Insert LREC sync world_entry", e))?;
    }
    drop(insert_stmt);

    let _ = rebuild_book_world_edges_in_tx(tx, &name, effective_updated_at_ms)?;
    Ok(())
}

pub(super) fn apply_world_book_delete_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
) -> Result<(), DomainError> {
    if let Some(existing_revision) = query_optional(
        tx,
        "SELECT revision FROM world_books WHERE name = ?1",
        [book_name],
        |row| row.get::<_, i64>(0),
        "Read LREC sync world_book revision before delete",
    )? {
        raise_revision_watermark_in_tx(tx, WORLD_BOOKS_REVISION_WATERMARK_KEY, existing_revision)?;
    }
    exec(
        tx,
        "DELETE FROM world_books WHERE name = ?1",
        [book_name],
        "Delete LREC sync world_book",
    )?;
    delete_book_ir_in_tx(tx, book_name)?;
    Ok(())
}

// =========================================================================
// World Compiler IR (`_lumen/records/world_compiler_ir`) — 8 persisted tables
// =========================================================================

fn hash_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hash_str(hasher, v);
        }
        None => hasher.update([0u8]),
    }
}

fn hash_i64(hasher: &mut Sha256, value: i64) {
    hasher.update(value.to_le_bytes());
}

fn hash_opt_i64(hasher: &mut Sha256, value: Option<i64>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hash_i64(hasher, v);
        }
        None => hasher.update([0u8]),
    }
}

/// Computes a deterministic SHA-256 content fingerprint of a `world_books` row + all of its
/// ordered `world_entries` rows (excluding device-local `revision` and `updated_at_ms`),
/// returning `Some((local_book_revision, sha256_hex))` if the book exists.
pub(super) fn compute_world_book_content_fingerprint_in_conn(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<(i64, String)>, DomainError> {
    let Some((revision, display_name, book_meta_raw, entry_key_order_json)) = query_optional(
        conn,
        "SELECT revision, display_name, book_meta_raw, entry_key_order_json
         FROM world_books
         WHERE name = ?1",
        [book_name],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
        "Read world_books row for content fingerprint",
    )?
    else {
        return Ok(None);
    };

    let mut hasher = Sha256::new();
    hasher.update(b"lrec:world_book_fp:v1\0");
    hash_str(&mut hasher, book_name);
    hash_str(&mut hasher, &display_name);
    hash_str(&mut hasher, &book_meta_raw);
    hash_str(&mut hasher, &entry_key_order_json);

    let mut stmt = conn
        .prepare(
            "SELECT entry_key, uid, display_order, comment, content, content_sha256,
                    token_count, l0_line, l1_card, l1_source, l1_content_sha256,
                    disabled, constant, vectorized, selective, selective_logic,
                    keys_json, keys_text, secondary_keys_json, position, depth, role,
                    outlet_name, probability, use_probability, ignore_budget,
                    scan_depth, case_sensitive, match_whole_words,
                    exclude_recursion, prevent_recursion, delay_until_recursion,
                    sticky, cooldown, delay, inclusion_group, group_override,
                    group_weight, use_group_scoring, triggers_json,
                    character_filter_json, decorators_json, match_sources_mask,
                    extra_raw_json
             FROM world_entries
             WHERE book_name = ?1
             ORDER BY entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare world_entries content fingerprint", e))?;
    let mut rows = stmt
        .query([book_name])
        .map_err(|e| map_sqlite_error("Query world_entries content fingerprint", e))?;

    let mut entry_count = 0u64;
    while let Some(r) = rows
        .next()
        .map_err(|e| map_sqlite_error("Read world_entries row for content fingerprint", e))?
    {
        entry_count += 1;
        hash_str(
            &mut hasher,
            &r.get::<_, String>(0)
                .map_err(|e| map_sqlite_error("Read world_entry.entry_key", e))?,
        );
        hash_i64(
            &mut hasher,
            r.get::<_, i64>(1)
                .map_err(|e| map_sqlite_error("Read world_entry.uid", e))?,
        );
        hash_i64(
            &mut hasher,
            r.get::<_, i64>(2)
                .map_err(|e| map_sqlite_error("Read world_entry.display_order", e))?,
        );
        for col in [3usize, 4, 5, 7, 8, 9, 10, 16, 17, 18, 22, 35, 39, 41, 43] {
            hash_str(
                &mut hasher,
                &r.get::<_, String>(col)
                    .map_err(|e| map_sqlite_error("Read world_entry text column", e))?,
            );
        }
        for col in [
            6usize, 11, 12, 13, 14, 15, 19, 20, 21, 23, 24, 25, 29, 30, 31, 36, 37, 42,
        ] {
            hash_i64(
                &mut hasher,
                r.get::<_, i64>(col)
                    .map_err(|e| map_sqlite_error("Read world_entry int column", e))?,
            );
        }
        for col in [26usize, 27, 28, 32, 33, 34, 38] {
            hash_opt_i64(
                &mut hasher,
                r.get::<_, Option<i64>>(col)
                    .map_err(|e| map_sqlite_error("Read world_entry optional int column", e))?,
            );
        }
        let char_filter: Option<String> = r
            .get(40)
            .map_err(|e| map_sqlite_error("Read world_entry.character_filter_json", e))?;
        hash_opt_str(&mut hasher, char_filter.as_deref());
    }
    hasher.update(entry_count.to_le_bytes());

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(Some((revision, hex)))
}

/// Deletes ONLY IR rows owned by `book_name` across all 8 persisted IR tables — NEVER deletes
/// inbound `world_ir_dependencies` rows owned by other books (`target_book = ?1`) and NEVER
/// invalidates untouched sibling books' graph states!
pub(super) fn delete_book_ir_owned_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
) -> Result<(), DomainError> {
    if book_name.is_empty() {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM world_ir_dependencies WHERE source_book = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Delete owned world_ir_dependencies", e))?;
    tx.execute(
        "DELETE FROM world_ir_entity_aliases WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Delete owned world_ir_entity_aliases", e))?;
    tx.execute(
        "DELETE FROM world_ir_triples WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Delete owned world_ir_triples", e))?;
    tx.execute(
        "DELETE FROM world_ir_units WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Delete owned world_ir_units", e))?;
    tx.execute(
        "DELETE FROM world_ir_entries WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Delete owned world_ir_entries", e))?;
    tx.execute(
        "DELETE FROM world_ir_book_manifests WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Delete owned world_ir_book_manifests", e))?;
    tx.execute(
        "DELETE FROM world_ir_book_graph_state WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Delete owned world_ir_book_graph_state", e))?;
    tx.execute(
        "DELETE FROM world_ir_book_scope_views WHERE book_name = ?1",
        [book_name],
    )
    .map_err(|e| map_sqlite_error("Delete owned world_ir_book_scope_views", e))?;
    Ok(())
}

fn list_compiled_ir_book_names(conn: &Connection) -> Result<Vec<String>, DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT book_name FROM world_ir_book_manifests
             UNION
             SELECT DISTINCT book_name FROM world_ir_entries
             ORDER BY book_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare list world_compiler_ir books", e))?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| map_sqlite_error("Query list world_compiler_ir books", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| map_sqlite_error("Read list world_compiler_ir book", e))?;
    Ok(names)
}

fn build_world_compiler_ir_record(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let Some((current_book_revision, current_content_sha256)) =
        compute_world_book_content_fingerprint_in_conn(conn, book_name)?
    else {
        // Never emit orphan IR when the parent world_book no longer exists.
        return Ok(None);
    };

    let manifest: Option<WorldIrBookManifestRecord> = query_optional(
        conn,
        "SELECT book_revision, book_role, domain_summary, skill_slots_json,
                entity_count, compiled_entry_count, updated_at_ms
         FROM world_ir_book_manifests
         WHERE book_name = ?1",
        [book_name],
        |r| {
            Ok(WorldIrBookManifestRecord {
                book_revision: r.get(0)?,
                book_role: r.get(1)?,
                domain_summary: r.get(2)?,
                skill_slots_json: r.get(3)?,
                entity_count: r.get(4)?,
                compiled_entry_count: r.get(5)?,
                updated_at_ms: r.get(6)?,
            })
        },
        "Read world_ir_book_manifests for LREC projection",
    )?;

    let entries: Vec<WorldIrEntryRecord> = {
        let mut stmt = conn
            .prepare(
                "SELECT uid, content_sha256, input_fingerprint, ir_version, role_kind,
                        audience, compiler_mode, core_card, disambiguation_hints_json,
                        guarded_external_predicate, requires_runtime_eval, compiled_at_ms
                 FROM world_ir_entries
                 WHERE book_name = ?1
                 ORDER BY uid ASC",
            )
            .map_err(|e| map_sqlite_error("Prepare read world_ir_entries", e))?;
        let rows = stmt
            .query_map([book_name], |r| {
                Ok(WorldIrEntryRecord {
                    uid: r.get(0)?,
                    content_sha256: r.get(1)?,
                    input_fingerprint: r.get(2)?,
                    ir_version: r.get(3)?,
                    role_kind: r.get(4)?,
                    audience: r.get(5)?,
                    compiler_mode: r.get(6)?,
                    core_card: r.get(7)?,
                    disambiguation_hints_json: r.get(8)?,
                    guarded_external_predicate: r.get(9)?,
                    requires_runtime_eval: r.get(10)?,
                    compiled_at_ms: r.get(11)?,
                })
            })
            .map_err(|e| map_sqlite_error("Query read world_ir_entries", e))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| map_sqlite_error("Read world_ir_entries row", e))?
    };

    if manifest.is_none() && entries.is_empty() {
        return Ok(None);
    }

    let units: Vec<WorldIrUnitRecord> = {
        let mut stmt = conn
            .prepare(
                "SELECT unit_id, uid, content_sha256, unit_kind, facet, domain_slot,
                        exclusive_group, title, compact_text, activation_condition,
                        termination_condition, trigger_intents_json, trigger_intents_text,
                        byte_start, byte_end, token_count, requires_runtime_eval
                 FROM world_ir_units
                 WHERE book_name = ?1
                 ORDER BY unit_id ASC",
            )
            .map_err(|e| map_sqlite_error("Prepare read world_ir_units", e))?;
        let rows = stmt
            .query_map([book_name], |r| {
                Ok(WorldIrUnitRecord {
                    unit_id: r.get(0)?,
                    uid: r.get(1)?,
                    content_sha256: r.get(2)?,
                    unit_kind: r.get(3)?,
                    facet: r.get(4)?,
                    domain_slot: r.get(5)?,
                    exclusive_group: r.get(6)?,
                    title: r.get(7)?,
                    compact_text: r.get(8)?,
                    activation_condition: r.get(9)?,
                    termination_condition: r.get(10)?,
                    trigger_intents_json: r.get(11)?,
                    trigger_intents_text: r.get(12)?,
                    byte_start: r.get(13)?,
                    byte_end: r.get(14)?,
                    token_count: r.get(15)?,
                    requires_runtime_eval: r.get(16)?,
                })
            })
            .map_err(|e| map_sqlite_error("Query read world_ir_units", e))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| map_sqlite_error("Read world_ir_units row", e))?
    };

    let triples: Vec<WorldIrTripleRecord> = {
        let mut stmt = conn
            .prepare(
                "SELECT uid, subject, predicate, object, view_kind, unit_id, weight
                 FROM world_ir_triples
                 WHERE book_name = ?1
                 ORDER BY uid ASC, subject ASC, predicate ASC, object ASC, view_kind ASC, unit_id ASC, weight ASC",
            )
            .map_err(|e| map_sqlite_error("Prepare read world_ir_triples", e))?;
        let rows = stmt
            .query_map([book_name], |r| {
                Ok(WorldIrTripleRecord {
                    uid: r.get(0)?,
                    subject: r.get(1)?,
                    predicate: r.get(2)?,
                    object: r.get(3)?,
                    view_kind: r.get(4)?,
                    unit_id: r.get(5)?,
                    weight: r.get(6)?,
                })
            })
            .map_err(|e| map_sqlite_error("Query read world_ir_triples", e))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| map_sqlite_error("Read world_ir_triples row", e))?
    };

    let entity_aliases: Vec<WorldIrEntityAliasRecord> = {
        let mut stmt = conn
            .prepare(
                "SELECT uid, unit_id, canonical_name, alias_raw, alias_norm, alias_source
                 FROM world_ir_entity_aliases
                 WHERE book_name = ?1
                 ORDER BY uid ASC, unit_id ASC, alias_norm ASC",
            )
            .map_err(|e| map_sqlite_error("Prepare read world_ir_entity_aliases", e))?;
        let rows = stmt
            .query_map([book_name], |r| {
                Ok(WorldIrEntityAliasRecord {
                    uid: r.get(0)?,
                    unit_id: r.get(1)?,
                    canonical_name: r.get(2)?,
                    alias_raw: r.get(3)?,
                    alias_norm: r.get(4)?,
                    alias_source: r.get(5)?,
                })
            })
            .map_err(|e| map_sqlite_error("Query read world_ir_entity_aliases", e))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| map_sqlite_error("Read world_ir_entity_aliases row", e))?
    };

    let dependencies: Vec<WorldIrDependencyRecord> = {
        let mut stmt = conn
            .prepare(
                "SELECT source_book, source_uid, source_unit_id, target_book, target_uid,
                        target_unit_id, scope_hash, relation, polarity, confidence,
                        activation_confidence, activation_condition, resolution_source, matched_mention
                 FROM world_ir_dependencies
                 WHERE source_book = ?1
                 ORDER BY source_uid ASC, source_unit_id ASC, target_book ASC, target_uid ASC,
                          target_unit_id ASC, scope_hash ASC, relation ASC, polarity ASC,
                          matched_mention ASC",
            )
            .map_err(|e| map_sqlite_error("Prepare read world_ir_dependencies", e))?;
        let rows = stmt
            .query_map([book_name], |r| {
                Ok(WorldIrDependencyRecord {
                    source_book: r.get(0)?,
                    source_uid: r.get(1)?,
                    source_unit_id: r.get(2)?,
                    target_book: r.get(3)?,
                    target_uid: r.get(4)?,
                    target_unit_id: r.get(5)?,
                    scope_hash: r.get(6)?,
                    relation: r.get(7)?,
                    polarity: r.get(8)?,
                    confidence: r.get(9)?,
                    activation_confidence: r.get(10)?,
                    activation_condition: r.get(11)?,
                    resolution_source: r.get(12)?,
                    matched_mention: r.get(13)?,
                })
            })
            .map_err(|e| map_sqlite_error("Query read world_ir_dependencies", e))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| map_sqlite_error("Read world_ir_dependencies row", e))?
    };

    let graph_state: Option<WorldIrBookGraphStateRecord> = query_optional(
        conn,
        "SELECT book_revision, graph_generation, graph_fingerprint, scope_books_json,
                vector_linked_model_profile, completed_at_ms, scope_generation_seq
         FROM world_ir_book_graph_state
         WHERE book_name = ?1",
        [book_name],
        |r| {
            Ok(WorldIrBookGraphStateRecord {
                book_revision: r.get(0)?,
                graph_generation: r.get(1)?,
                graph_fingerprint: r.get(2)?,
                scope_books_json: r.get(3)?,
                vector_linked_model_profile: r.get(4)?,
                completed_at_ms: r.get(5)?,
                scope_generation_seq: r.get(6)?,
            })
        },
        "Read world_ir_book_graph_state for LREC projection",
    )?;

    let scope_views: Vec<WorldIrBookScopeViewRecord> = {
        let mut stmt = conn
            .prepare(
                "SELECT scope_hash, book_revision, graph_generation, graph_fingerprint,
                        scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
                 FROM world_ir_book_scope_views
                 WHERE book_name = ?1
                 ORDER BY scope_hash ASC",
            )
            .map_err(|e| map_sqlite_error("Prepare read world_ir_book_scope_views", e))?;
        let rows = stmt
            .query_map([book_name], |r| {
                Ok(WorldIrBookScopeViewRecord {
                    scope_hash: r.get(0)?,
                    book_revision: r.get(1)?,
                    graph_generation: r.get(2)?,
                    graph_fingerprint: r.get(3)?,
                    scope_books_json: r.get(4)?,
                    vector_linked_model_profile: r.get(5)?,
                    completed_at_ms: r.get(6)?,
                    last_used_at_ms: r.get(7)?,
                })
            })
            .map_err(|e| map_sqlite_error("Query read world_ir_book_scope_views", e))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| map_sqlite_error("Read world_ir_book_scope_views row", e))?
    };

    let is_fresh = manifest
        .as_ref()
        .is_some_and(|m| m.book_revision == current_book_revision);
    let (book_content_sha256, graph_state, scope_views) = if is_fresh {
        let fresh_graph_state = graph_state.filter(|g| g.book_revision == current_book_revision);
        let fresh_scope_views = scope_views
            .into_iter()
            .filter(|sv| sv.book_revision == current_book_revision)
            .collect();
        (
            Some(current_content_sha256),
            fresh_graph_state,
            fresh_scope_views,
        )
    } else {
        // Keep emitting the record with `book_content_sha256 = None` so Mirror sync never
        // misinterprets temporarily stale IR on source as an explicit deletion of target's
        // valid IR, while inbound apply refuses to rebind unverified IR onto a fresh revision.
        (None, graph_state, scope_views)
    };

    let mut max_ts = manifest.as_ref().map(|m| m.updated_at_ms).unwrap_or(0);
    for entry in &entries {
        max_ts = max_ts.max(entry.compiled_at_ms);
    }
    if let Some(ref gs) = graph_state {
        max_ts = max_ts.max(gs.completed_at_ms);
    }
    for sv in &scope_views {
        max_ts = max_ts.max(sv.completed_at_ms).max(sv.last_used_at_ms);
    }

    let payload = LumenRecordPayload::WorldCompilerIr {
        schema_version: RECORD_SCHEMA_VERSION,
        book_name: book_name.to_owned(),
        book_content_sha256,
        manifest,
        entries,
        units,
        triples,
        entity_aliases,
        dependencies,
        graph_state,
        scope_views,
    };
    let bytes = encode_record(&payload)?;
    Ok(Some((bytes, non_negative_ms(max_ts))))
}

pub(super) fn project_world_compiler_ir(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    for book_name in list_compiled_ir_book_names(conn)? {
        if book_name.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_WORLD_COMPILER_IR, &[&book_name]);
        if !include_path(&rel_path) {
            continue;
        }
        let Some((bytes, modified_ms)) = build_world_compiler_ir_record(conn, &book_name)? else {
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

pub(super) fn scan_world_compiler_ir_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    for book_name in list_compiled_ir_book_names(conn)? {
        if book_name.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_WORLD_COMPILER_IR, &[&book_name]);
        if !include_path(&rel_path) {
            continue;
        }
        let Some((bytes, modified_ms)) = build_world_compiler_ir_record(conn, &book_name)? else {
            continue;
        };
        let size_bytes = bytes.len() as u64;
        cache.record_handoff_only(rel_path.clone(), bytes, modified_ms);
        entries_out.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

pub(super) fn read_world_compiler_ir_file(
    conn: &Connection,
    book_name: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    if book_name.is_empty() {
        return Ok(None);
    }
    let Some((bytes, modified_ms)) = build_world_compiler_ir_record(conn, book_name)? else {
        return Ok(None);
    };
    Ok(Some(SyncProjectedFile {
        relative_path: encode_record_path(PREFIX_WORLD_COMPILER_IR, &[book_name]),
        bytes,
        modified_ms,
    }))
}

#[allow(clippy::too_many_arguments)]
fn replace_book_ir_owned_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    local_book_revision: i64,
    manifest: Option<WorldIrBookManifestRecord>,
    entries: Vec<WorldIrEntryRecord>,
    units: Vec<WorldIrUnitRecord>,
    triples: Vec<WorldIrTripleRecord>,
    entity_aliases: Vec<WorldIrEntityAliasRecord>,
    dependencies: Vec<WorldIrDependencyRecord>,
    graph_state: Option<WorldIrBookGraphStateRecord>,
    scope_views: Vec<WorldIrBookScopeViewRecord>,
) -> Result<(), DomainError> {
    delete_book_ir_owned_in_tx(tx, book_name)?;

    if let Some(m) = manifest {
        exec(
            tx,
            "INSERT INTO world_ir_book_manifests (
                book_name, book_revision, book_role, domain_summary,
                skill_slots_json, entity_count, compiled_entry_count, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                book_name,
                local_book_revision,
                m.book_role,
                m.domain_summary,
                m.skill_slots_json,
                m.entity_count,
                m.compiled_entry_count,
                m.updated_at_ms,
            ],
            "Insert LREC sync world_ir_book_manifests",
        )?;
    }

    if !entries.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO world_ir_entries (
                    book_name, uid, content_sha256, input_fingerprint, ir_version,
                    role_kind, audience, compiler_mode, core_card,
                    disambiguation_hints_json, guarded_external_predicate,
                    requires_runtime_eval, compiled_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert world_ir_entries", e))?;
        for e in entries {
            stmt.execute(params![
                book_name,
                e.uid,
                e.content_sha256,
                e.input_fingerprint,
                e.ir_version,
                e.role_kind,
                e.audience,
                e.compiler_mode,
                e.core_card,
                e.disambiguation_hints_json,
                e.guarded_external_predicate,
                e.requires_runtime_eval,
                e.compiled_at_ms,
            ])
            .map_err(|err| map_sqlite_error("Insert LREC sync world_ir_entries", err))?;
        }
    }

    if !units.is_empty() {
        // Inserting into `world_ir_units` triggers `trg_world_ir_units_ai` to auto-populate
        // `world_ir_units_fts`.
        let mut stmt = tx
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
            .map_err(|e| map_sqlite_error("Prepare insert world_ir_units", e))?;
        for u in units {
            stmt.execute(params![
                u.unit_id,
                book_name,
                u.uid,
                u.content_sha256,
                u.unit_kind,
                u.facet,
                u.domain_slot,
                u.exclusive_group,
                u.title,
                u.compact_text,
                u.activation_condition,
                u.termination_condition,
                u.trigger_intents_json,
                u.trigger_intents_text,
                u.byte_start,
                u.byte_end,
                u.token_count,
                u.requires_runtime_eval,
            ])
            .map_err(|err| map_sqlite_error("Insert LREC sync world_ir_units", err))?;
        }
    }

    if !triples.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO world_ir_triples (
                    book_name, uid, subject, predicate, object, view_kind, unit_id, weight
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert world_ir_triples", e))?;
        for t in triples {
            stmt.execute(params![
                book_name,
                t.uid,
                t.subject,
                t.predicate,
                t.object,
                t.view_kind,
                t.unit_id,
                t.weight,
            ])
            .map_err(|err| map_sqlite_error("Insert LREC sync world_ir_triples", err))?;
        }
    }

    if !entity_aliases.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO world_ir_entity_aliases (
                    book_name, uid, unit_id, canonical_name, alias_raw, alias_norm, alias_source
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert world_ir_entity_aliases", e))?;
        for a in entity_aliases {
            stmt.execute(params![
                book_name,
                a.uid,
                a.unit_id,
                a.canonical_name,
                a.alias_raw,
                a.alias_norm,
                a.alias_source,
            ])
            .map_err(|err| map_sqlite_error("Insert LREC sync world_ir_entity_aliases", err))?;
        }
    }

    if !dependencies.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO world_ir_dependencies (
                    source_book, source_uid, source_unit_id, target_book, target_uid,
                    target_unit_id, scope_hash, relation, polarity, confidence,
                    activation_confidence, activation_condition, resolution_source, matched_mention
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert world_ir_dependencies", e))?;
        for d in dependencies {
            stmt.execute(params![
                d.source_book,
                d.source_uid,
                d.source_unit_id,
                d.target_book,
                d.target_uid,
                d.target_unit_id,
                d.scope_hash,
                d.relation,
                d.polarity,
                d.confidence,
                d.activation_confidence,
                d.activation_condition,
                d.resolution_source,
                d.matched_mention,
            ])
            .map_err(|err| map_sqlite_error("Insert LREC sync world_ir_dependencies", err))?;
        }
    }

    if let Some(gs) = graph_state {
        exec(
            tx,
            "INSERT INTO world_ir_book_graph_state (
                book_name, book_revision, graph_generation, graph_fingerprint,
                scope_books_json, vector_linked_model_profile, completed_at_ms, scope_generation_seq
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                book_name,
                local_book_revision,
                gs.graph_generation,
                gs.graph_fingerprint,
                gs.scope_books_json,
                gs.vector_linked_model_profile,
                gs.completed_at_ms,
                gs.scope_generation_seq,
            ],
            "Insert LREC sync world_ir_book_graph_state",
        )?;
    }

    if !scope_views.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO world_ir_book_scope_views (
                    book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
                    scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert world_ir_book_scope_views", e))?;
        for sv in scope_views {
            stmt.execute(params![
                book_name,
                sv.scope_hash,
                local_book_revision,
                sv.graph_generation,
                sv.graph_fingerprint,
                sv.scope_books_json,
                sv.vector_linked_model_profile,
                sv.completed_at_ms,
                sv.last_used_at_ms,
            ])
            .map_err(|err| map_sqlite_error("Insert LREC sync world_ir_book_scope_views", err))?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_world_compiler_ir_upsert_in_tx(
    tx: &Transaction<'_>,
    target_book_name: &str,
    book_name: String,
    book_content_sha256: Option<String>,
    manifest: Option<WorldIrBookManifestRecord>,
    entries: Vec<WorldIrEntryRecord>,
    units: Vec<WorldIrUnitRecord>,
    triples: Vec<WorldIrTripleRecord>,
    entity_aliases: Vec<WorldIrEntityAliasRecord>,
    dependencies: Vec<WorldIrDependencyRecord>,
    graph_state: Option<WorldIrBookGraphStateRecord>,
    scope_views: Vec<WorldIrBookScopeViewRecord>,
) -> Result<(), DomainError> {
    if book_name != target_book_name {
        return Err(DomainError::InvalidData(format!(
            "WorldCompilerIr sync payload key mismatch: path expects '{target_book_name}', payload has '{book_name}'"
        )));
    }
    if book_name.is_empty() {
        return Err(DomainError::InvalidData(
            "WorldCompilerIr sync payload has empty book_name".to_owned(),
        ));
    }

    if let Some(ref m) = manifest {
        validate_json_str(
            "world_ir_book_manifests.skill_slots_json",
            &m.skill_slots_json,
        )?;
    }
    for entry in &entries {
        validate_json_str(
            "world_ir_entries.disambiguation_hints_json",
            &entry.disambiguation_hints_json,
        )?;
    }
    for unit in &units {
        validate_json_str(
            "world_ir_units.trigger_intents_json",
            &unit.trigger_intents_json,
        )?;
    }
    for dep in &dependencies {
        if dep.source_book != book_name {
            return Err(DomainError::InvalidData(format!(
                "WorldCompilerIr dependency source_book '{}' does not match book '{book_name}'",
                dep.source_book
            )));
        }
    }
    if let Some(ref gs) = graph_state {
        validate_json_str(
            "world_ir_book_graph_state.scope_books_json",
            &gs.scope_books_json,
        )?;
    }
    for sv in &scope_views {
        validate_json_str(
            "world_ir_book_scope_views.scope_books_json",
            &sv.scope_books_json,
        )?;
    }

    let Some(expected_sha) = book_content_sha256 else {
        tracing::warn!(
            book = %book_name,
            "Skipping stale unverified WorldCompilerIr sync record"
        );
        return Ok(());
    };

    let Some((local_revision, local_content_sha256)) =
        compute_world_book_content_fingerprint_in_conn(tx, &book_name)?
    else {
        tracing::warn!(
            book_name = %book_name,
            "Skipping incoming WorldCompilerIr record: parent world_book does not exist locally"
        );
        return Ok(());
    };

    if local_content_sha256 != expected_sha {
        tracing::warn!(
            book_name = %book_name,
            local_sha256 = %local_content_sha256,
            incoming_sha256 = %expected_sha,
            "Skipping incoming WorldCompilerIr record: book content fingerprint mismatch; preserving local IR"
        );
        return Ok(());
    }

    replace_book_ir_owned_in_tx(
        tx,
        &book_name,
        local_revision,
        manifest,
        entries,
        units,
        triples,
        entity_aliases,
        dependencies,
        graph_state,
        scope_views,
    )
}

pub(super) fn apply_world_compiler_ir_delete_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
) -> Result<(), DomainError> {
    delete_book_ir_owned_in_tx(tx, book_name)
}
