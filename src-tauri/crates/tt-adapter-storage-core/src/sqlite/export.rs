use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use rusqlite::OptionalExtension;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::{Personas, insert_personas};
use tt_domain::models::settings::repair::repair_prompt_manager_settings;
use tt_ports::data_archive::StructuredExportSink;

use crate::preset_file_naming::canonical_preset_file_stem;
use crate::repositories::{
    SqliteSettingsRepository, SyncPresetBucket, sync_preset_bucket_from_db_type,
    validate_preset_name,
};

use super::migration::sha256_hex;
use super::{SqliteLibrary, map_sqlite_error};

const MAX_ARCHIVE_FILENAME_BYTES: usize = 255;

fn truncate_utf8_prefix(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = 0usize;
    for (index, ch) in value.char_indices() {
        let next = index + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &value[..end]
}

fn allocate_preset_archive_path(
    dir: &str,
    ext: &str,
    name: &str,
    base_stem: Option<&str>,
    base_stem_collides: bool,
    used_lower_paths: &mut HashSet<String>,
) -> String {
    let try_claim = |stem: &str, used: &mut HashSet<String>| -> Option<String> {
        if stem.is_empty()
            || stem.len() + ext.len() > MAX_ARCHIVE_FILENAME_BYTES
            || canonical_preset_file_stem(stem).is_err()
        {
            return None;
        }
        let rel_path = format!("{dir}/{stem}{ext}");
        if used.insert(rel_path.to_lowercase()) {
            Some(rel_path)
        } else {
            None
        }
    };

    if let Some(stem) = base_stem {
        if (!base_stem_collides || stem == name)
            && let Some(path) = try_claim(stem, used_lower_paths)
        {
            return path;
        }

        let full_hash = sha256_hex(name.as_bytes());
        for prefix_len in [8usize, 16, full_hash.len()] {
            let hash_part = &full_hash[..prefix_len];
            let max_prefix =
                MAX_ARCHIVE_FILENAME_BYTES.saturating_sub(ext.len() + 2 + hash_part.len());
            let prefix = truncate_utf8_prefix(stem, max_prefix).trim_end_matches(['.', ' ']);
            let candidate = if prefix.is_empty() {
                format!("preset--{hash_part}")
            } else {
                format!("{prefix}--{hash_part}")
            };
            if let Some(path) = try_claim(&candidate, used_lower_paths) {
                return path;
            }
        }
        for suffix in 2u64.. {
            let tail = format!("--{full_hash}-{suffix}");
            let max_prefix = MAX_ARCHIVE_FILENAME_BYTES.saturating_sub(ext.len() + tail.len());
            let prefix = truncate_utf8_prefix(stem, max_prefix).trim_end_matches(['.', ' ']);
            let candidate = if prefix.is_empty() {
                format!("preset{tail}")
            } else {
                format!("{prefix}{tail}")
            };
            if let Some(path) = try_claim(&candidate, used_lower_paths) {
                return path;
            }
        }
    }

    let full_hash = sha256_hex(name.as_bytes());
    for prefix_len in [16usize, full_hash.len()] {
        let candidate = format!("preset--{}", &full_hash[..prefix_len]);
        if let Some(path) = try_claim(&candidate, used_lower_paths) {
            return path;
        }
    }
    for suffix in 2u64.. {
        let candidate = format!("preset--{full_hash}-{suffix}");
        if let Some(path) = try_claim(&candidate, used_lower_paths) {
            return path;
        }
    }
    unreachable!("unbounded suffix loop always terminates")
}

const SECTION_KEYS: [&str; 5] = ["appearance", "presets", "layout", "persona_state", "core"];
const CHAT_JSONL_CHUNK_BYTES: usize = 64 * 1024;

fn row_str<'a>(
    row: &'a rusqlite::Row<'_>,
    idx: usize,
    context: &str,
) -> Result<&'a str, DomainError> {
    row.get_ref(idx)
        .and_then(|val| val.as_str().map_err(rusqlite::Error::from))
        .map_err(|e| map_sqlite_error(context, e))
}

fn row_blob<'a>(
    row: &'a rusqlite::Row<'_>,
    idx: usize,
    context: &str,
) -> Result<&'a [u8], DomainError> {
    row.get_ref(idx)
        .and_then(|val| val.as_blob().map_err(rusqlite::Error::from))
        .map_err(|e| map_sqlite_error(context, e))
}

fn write_jsonl_line_buffered(
    writer: &mut dyn Write,
    chunk_buf: &mut Vec<u8>,
    line: &[u8],
) -> Result<(), DomainError> {
    let needed = line.len().saturating_add(1);
    if needed >= CHAT_JSONL_CHUNK_BYTES {
        if !chunk_buf.is_empty() {
            writer.write_all(chunk_buf).map_err(|error| {
                DomainError::InternalError(format!("Failed to write chat export chunk: {error}"))
            })?;
            chunk_buf.clear();
        }
        writer.write_all(line).map_err(|error| {
            DomainError::InternalError(format!("Failed to write chat export line: {error}"))
        })?;
        writer.write_all(b"\n").map_err(|error| {
            DomainError::InternalError(format!("Failed to write chat export newline: {error}"))
        })?;
        return Ok(());
    }
    if chunk_buf.len() + needed > CHAT_JSONL_CHUNK_BYTES {
        writer.write_all(chunk_buf).map_err(|error| {
            DomainError::InternalError(format!("Failed to write chat export chunk: {error}"))
        })?;
        chunk_buf.clear();
    }
    chunk_buf.extend_from_slice(line);
    chunk_buf.push(b'\n');
    Ok(())
}

/// Streams SillyTavern-compatible user backup files directly from `SqliteLibrary` into
/// `sink` via thin export codecs without buffering the full backup in memory or creating
/// temporary flat shadow files on disk.
///
/// Emitted entries are relative paths inside `default-user`:
/// - `settings.json` (merged from `settings_sections` + decoupled `global_variables_v1` + prompt-manager repair + personas)
/// - `tauritavern-settings.json` & `settings/dynamic-theme.json` (from `native_settings`)
/// - `chats/<owner_key>/<file_name>.jsonl` (streamed in bounded 64 KiB chunks)
/// - `chats/<owner_key>/.tauritavern/<owner_identity>/<namespace>/<entry_key>.json`
/// - `group chats/<file_name>.jsonl` (streamed in bounded 64 KiB chunks)
/// - `group chats/.tauritavern/<owner_identity>/<namespace>/<entry_key>.json`
/// - `backups/<chat_backup>.jsonl[.zst]` & `backups/settings_*.json` / `snapshots/*.json`
/// - `worlds/<name>.json`
/// - `groups/<id>.json`
/// - `themes/<name>.json`
/// - `QuickReplies/<name>.json`
/// - `movingUI/<name>.json`
/// - `<SyncPresetBucket::dir_name>/<canonical_stem>.json` (from `presets`)
/// - `secrets.json` (only when `include_secrets == true`)
pub fn export_user_structured_files(
    library: &SqliteLibrary,
    user_root: &Path,
    include_secrets: bool,
    read_personas: fn(&Path) -> Result<Personas, DomainError>,
    sink: &mut dyn StructuredExportSink,
) -> Result<(), DomainError> {
    sink.ensure_not_cancelled()?;
    let personas = read_personas(user_root)?;
    sink.ensure_not_cancelled()?;

    library.with_read(|conn| {
        let estimated_bytes: i64 = conn
            .query_row(
                "SELECT
                    (SELECT COALESCE(SUM(CASE WHEN byte_size > 0 THEN byte_size ELSE 0 END), 0) FROM chats) +
                    (SELECT COALESCE(SUM(CASE WHEN compressed_size > 0 THEN compressed_size ELSE 0 END), 0) FROM chat_backups)",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Estimate structured export bytes", e))?;
        sink.add_estimated_bytes(estimated_bytes.max(0) as u64);

        // 1. Merged SillyTavern `settings.json`
        sink.ensure_not_cancelled()?;
        let mut settings_doc = JsonDocument::default();
        let mut has_any_section = false;
        for section in SECTION_KEYS {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT raw_json FROM settings_sections WHERE section = ?1",
                    [section],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| map_sqlite_error("Export settings_section", e))?;
            if let Some(raw) = raw {
                has_any_section = true;
                let parsed = JsonDocument::parse(raw.as_bytes()).map_err(|e| {
                    DomainError::InvalidData(format!("Invalid settings section '{section}': {e}"))
                })?;
                settings_doc.merge(parsed).map_err(|e| {
                    DomainError::InvalidData(format!("Failed to merge settings '{section}': {e}"))
                })?;
            }
        }
        let authoritative_globals =
            SqliteSettingsRepository::read_authoritative_global_variables_on_conn(conn)?;
        if let Some((ref globals, _)) = authoritative_globals {
            SqliteSettingsRepository::merge_global_variables_into_doc(&mut settings_doc, globals)?;
        }
        if has_any_section || authoritative_globals.is_some() {
            repair_prompt_manager_settings(&mut settings_doc);
            insert_personas(&mut settings_doc, &personas)?;
            let bytes = settings_doc.to_pretty_vec();
            sink.write_entry("settings.json", &bytes)?;
        }

        // 1b. Native settings stored under `default-user/`
        for (key, rel_path) in [
            ("tauritavern", "tauritavern-settings.json"),
            ("dynamic_theme", "settings/dynamic-theme.json"),
        ] {
            sink.ensure_not_cancelled()?;
            let raw: Option<String> = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = ?1",
                    [key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| map_sqlite_error("Export native_settings", e))?;
            if let Some(raw) = raw {
                sink.write_entry(rel_path, raw.as_bytes())?;
            }
        }

        // 2. Character & group chats as standard `.jsonl`, streamed in bounded 64 KiB chunks.
        {
            let mut chat_stmt = conn
                .prepare("SELECT id, kind, owner_key, file_name, header_raw FROM chats ORDER BY kind ASC, owner_key ASC, file_name ASC")
                .map_err(|e| map_sqlite_error("Prepare export chats", e))?;
            let mut msg_stmt = conn
                .prepare("SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC")
                .map_err(|e| map_sqlite_error("Prepare export chat_messages", e))?;

            let mut chat_rows = chat_stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export chats", e))?;
            let mut chunk_buf = Vec::<u8>::with_capacity(CHAT_JSONL_CHUNK_BYTES);

            while let Some(row) = chat_rows
                .next()
                .map_err(|e| map_sqlite_error("Read export chat row", e))?
            {
                sink.ensure_not_cancelled()?;
                let chat_id: i64 = row
                    .get(0)
                    .map_err(|e| map_sqlite_error("Read export chat row", e))?;
                let kind: String = row
                    .get(1)
                    .map_err(|e| map_sqlite_error("Read export chat row", e))?;
                let owner_key: String = row
                    .get(2)
                    .map_err(|e| map_sqlite_error("Read export chat row", e))?;
                let file_name: String = row
                    .get(3)
                    .map_err(|e| map_sqlite_error("Read export chat row", e))?;
                let header_raw: String = row
                    .get(4)
                    .map_err(|e| map_sqlite_error("Read export chat row", e))?;

                let jsonl_name = if file_name.ends_with(".jsonl") {
                    file_name
                } else {
                    format!("{file_name}.jsonl")
                };
                let rel_path = if kind == "group" {
                    format!("group chats/{jsonl_name}")
                } else {
                    format!("chats/{owner_key}/{jsonl_name}")
                };

                sink.write_entry_with(&rel_path, &mut |writer| {
                    chunk_buf.clear();
                    write_jsonl_line_buffered(writer, &mut chunk_buf, header_raw.as_bytes())?;

                    let mut msgs = msg_stmt
                        .query([chat_id])
                        .map_err(|e| map_sqlite_error("Query export chat_messages", e))?;
                    while let Some(msg_row) = msgs
                        .next()
                        .map_err(|e| map_sqlite_error("Read export chat message", e))?
                    {
                        let raw = row_str(msg_row, 0, "Read export chat message")?;
                        write_jsonl_line_buffered(writer, &mut chunk_buf, raw.as_bytes())?;
                    }

                    if !chunk_buf.is_empty() {
                        writer.write_all(&chunk_buf).map_err(|error| {
                            DomainError::InternalError(format!(
                                "Failed to write chat export chunk: {error}"
                            ))
                        })?;
                        chunk_buf.clear();
                    }
                    Ok(())
                })?;
            }
        }

        // 2b. Per-chat `.tauritavern` extension KV (`chat_store_kv`)
        {
            let mut stmt = conn
                .prepare(
                    "SELECT scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json
                     FROM chat_store_kv
                     ORDER BY scope_kind ASC, owner_key ASC, owner_identity ASC, namespace ASC, entry_key ASC",
                )
                .map_err(|e| map_sqlite_error("Prepare export chat_store_kv", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export chat_store_kv", e))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export chat_store_kv", e))?
            {
                sink.ensure_not_cancelled()?;
                let scope_kind = row_str(row, 0, "Read export chat_store_kv")?;
                let owner_key = row_str(row, 1, "Read export chat_store_kv")?;
                let owner_identity = row_str(row, 2, "Read export chat_store_kv")?;
                let namespace = row_str(row, 3, "Read export chat_store_kv")?;
                let entry_key = row_str(row, 4, "Read export chat_store_kv")?;
                let raw = row_str(row, 5, "Read export chat_store_kv")?;
                let rel_path = if scope_kind == "group" {
                    format!("group chats/.tauritavern/{owner_identity}/{namespace}/{entry_key}.json")
                } else {
                    format!("chats/{owner_key}/.tauritavern/{owner_identity}/{namespace}/{entry_key}.json")
                };
                sink.write_entry(&rel_path, raw.as_bytes())?;
            }
        }

        // 2c. Chat backups (`default-user/backups/chat_*.jsonl[.zst]`)
        {
            let mut stmt = conn
                .prepare(
                    "SELECT file_name, format, payload
                     FROM chat_backups
                     ORDER BY file_name ASC",
                )
                .map_err(|e| map_sqlite_error("Prepare export chat_backups", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export chat_backups", e))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export chat_backup", e))?
            {
                sink.ensure_not_cancelled()?;
                let file_name = row_str(row, 0, "Read export chat_backup")?;
                let format = row_str(row, 1, "Read export chat_backup")?;
                let payload = row_blob(row, 2, "Read export chat_backup")?;
                let rel_path = if format == "zstd" && !file_name.ends_with(".zst") {
                    format!("backups/{file_name}.zst")
                } else {
                    format!("backups/{file_name}")
                };
                sink.write_entry(&rel_path, payload)?;
            }
        }

        // 2d. Settings snapshots (`default-user/backups/settings_*.json` or `snapshots/*.json`)
        {
            let mut stmt = conn
                .prepare(
                    "SELECT id, raw_json
                     FROM settings_snapshots
                     ORDER BY id ASC",
                )
                .map_err(|e| map_sqlite_error("Prepare export settings_snapshots", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export settings_snapshots", e))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export settings_snapshot", e))?
            {
                sink.ensure_not_cancelled()?;
                let id = row_str(row, 0, "Read export settings_snapshot")?;
                let raw = row_str(row, 1, "Read export settings_snapshot")?;
                let rel_path = if id.starts_with("settings_") && id.ends_with(".json") {
                    format!("backups/{id}")
                } else if id.ends_with(".json") {
                    format!("snapshots/{id}")
                } else {
                    format!("snapshots/{id}.json")
                };
                sink.write_entry(&rel_path, raw.as_bytes())?;
            }
        }

        // 3. World infos (`worlds/<name>.json`, losslessly reconstructed one book at a time from
        //    `world_books` + `world_entries` without loading all `book_meta_raw` blobs into memory
        //    or running the unused `SUM(token_count)` subquery)
        {
            sink.ensure_not_cancelled()?;
            let book_names: Vec<String> = {
                let mut stmt = conn
                    .prepare("SELECT name FROM world_books ORDER BY name ASC")
                    .map_err(|e| map_sqlite_error("Prepare export world_books names", e))?;
                let rows = stmt
                    .query_map([], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("Query export world_books names", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Read export world_book name", e))?
            };
            for book_name in book_names {
                sink.ensure_not_cancelled()?;
                let Some(raw) =
                    super::world_info_sql::read_world_book_raw_for_sync(conn, &book_name)?
                else {
                    continue;
                };
                let bytes = tt_domain::models::world_info::codec::serialize_world_book_raw_json(
                    &book_name,
                    &raw.book_meta_raw,
                    &raw.entry_key_order,
                    &raw.entries,
                )?;
                sink.write_entry(&format!("worlds/{book_name}.json"), &bytes)?;
            }
        }

        // 4. Groups (`groups/<id>.json`)
        {
            let mut stmt = conn
                .prepare("SELECT id, raw_json FROM groups ORDER BY id ASC")
                .map_err(|e| map_sqlite_error("Prepare export groups", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export groups", e))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export group", e))?
            {
                sink.ensure_not_cancelled()?;
                let id = row_str(row, 0, "Read export group")?;
                let raw = row_str(row, 1, "Read export group")?;
                sink.write_entry(&format!("groups/{id}.json"), raw.as_bytes())?;
            }
        }

        // 5. Themes (`themes/<name>.json`)
        {
            let mut stmt = conn
                .prepare("SELECT name, raw_json FROM themes ORDER BY name ASC")
                .map_err(|e| map_sqlite_error("Prepare export themes", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export themes", e))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export theme", e))?
            {
                sink.ensure_not_cancelled()?;
                let name = row_str(row, 0, "Read export theme")?;
                let raw = row_str(row, 1, "Read export theme")?;
                sink.write_entry(&format!("themes/{name}.json"), raw.as_bytes())?;
            }
        }

        // 6. Quick Replies (`QuickReplies/<name>.json`)
        {
            let mut stmt = conn
                .prepare("SELECT name, raw_json FROM quick_replies ORDER BY name ASC")
                .map_err(|e| map_sqlite_error("Prepare export quick_replies", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export quick_replies", e))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export quick_reply", e))?
            {
                sink.ensure_not_cancelled()?;
                let name = row_str(row, 0, "Read export quick_reply")?;
                let raw = row_str(row, 1, "Read export quick_reply")?;
                sink.write_entry(&format!("QuickReplies/{name}.json"), raw.as_bytes())?;
            }
        }

        // 6b. MovingUI presets (`movingUI/<name>.json`)
        {
            let mut stmt = conn
                .prepare("SELECT name, raw_json FROM moving_ui_presets ORDER BY name ASC")
                .map_err(|e| map_sqlite_error("Prepare export moving_ui_presets", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export moving_ui_presets", e))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export moving_ui_preset", e))?
            {
                sink.ensure_not_cancelled()?;
                let name = row_str(row, 0, "Read export moving_ui_preset")?;
                let raw = row_str(row, 1, "Read export moving_ui_preset")?;
                sink.write_entry(&format!("movingUI/{name}.json"), raw.as_bytes())?;
            }
        }

        // 7. Presets (`<SyncPresetBucket::dir_name>/<unique_stem>.json`)
        // Plan disambiguated archive paths using metadata only, then stream one payload at a time.
        {
            struct StagedExportPresetMeta {
                bucket: &'static SyncPresetBucket,
                raw_preset_type: String,
                name: String,
                base_stem: Option<String>,
            }

            let mut meta_stmt = conn
                .prepare(
                    "SELECT preset_type, name
                     FROM presets
                     ORDER BY preset_type ASC, name ASC",
                )
                .map_err(|e| map_sqlite_error("Prepare export presets", e))?;
            let mut rows = meta_stmt
                .query([])
                .map_err(|e| map_sqlite_error("Query export presets", e))?;

            let mut staged = Vec::<StagedExportPresetMeta>::new();
            let mut seen_logical_identities = HashSet::<(&'static str, String)>::new();
            while let Some(row) = rows
                .next()
                .map_err(|e| map_sqlite_error("Read export preset", e))?
            {
                sink.ensure_not_cancelled()?;
                let raw_preset_type: String = row
                    .get(0)
                    .map_err(|e| map_sqlite_error("Read export preset", e))?;
                let name: String = row
                    .get(1)
                    .map_err(|e| map_sqlite_error("Read export preset", e))?;
                let bucket = sync_preset_bucket_from_db_type(&raw_preset_type).ok_or_else(|| {
                    DomainError::InvalidData(format!(
                        "Cannot export preset '{name}' with unknown preset_type '{raw_preset_type}'"
                    ))
                })?;
                validate_preset_name(&name)?;
                if !seen_logical_identities.insert((bucket.dir_name, name.clone())) {
                    return Err(DomainError::InvalidData(format!(
                        "Cannot export duplicate logical preset identity '{}/{}' (raw preset_type '{raw_preset_type}')",
                        bucket.dir_name, name
                    )));
                }
                let base_stem = canonical_preset_file_stem(&name).ok();
                staged.push(StagedExportPresetMeta {
                    bucket,
                    raw_preset_type,
                    name,
                    base_stem,
                });
            }

            let mut base_stem_counts = HashMap::<(&'static str, String), usize>::new();
            for item in &staged {
                if let Some(stem) = &item.base_stem {
                    *base_stem_counts
                        .entry((item.bucket.dir_name, stem.to_lowercase()))
                        .or_insert(0) += 1;
                }
            }

            // Reserve exact-match canonical stems before sanitized/hashed fallbacks so a clean
            // preset like "AB" keeps "AB.json" while colliding variants like "A:B" get disambiguated.
            staged.sort_by(|a, b| {
                let a_non_exact = a.base_stem.as_deref() != Some(a.name.as_str());
                let b_non_exact = b.base_stem.as_deref() != Some(b.name.as_str());
                a.bucket
                    .dir_name
                    .cmp(b.bucket.dir_name)
                    .then_with(|| a_non_exact.cmp(&b_non_exact))
                    .then_with(|| a.name.cmp(&b.name))
            });

            let mut used_lower_paths = HashSet::<String>::new();
            let mut planned = Vec::<(String, String, String)>::with_capacity(staged.len());
            for item in staged {
                let dir = item.bucket.dir_name;
                let ext = item.bucket.extension();
                let base_stem_collides = item.base_stem.as_deref().is_some_and(|stem| {
                    base_stem_counts
                        .get(&(dir, stem.to_lowercase()))
                        .copied()
                        .unwrap_or(0)
                        > 1
                });
                let rel_path = allocate_preset_archive_path(
                    dir,
                    ext,
                    &item.name,
                    item.base_stem.as_deref(),
                    base_stem_collides,
                    &mut used_lower_paths,
                );
                planned.push((rel_path, item.raw_preset_type, item.name));
            }
            planned.sort_by(|a, b| a.0.cmp(&b.0));

            let mut body_stmt = conn
                .prepare("SELECT raw_json FROM presets WHERE preset_type = ?1 AND name = ?2")
                .map_err(|e| map_sqlite_error("Prepare export preset body", e))?;
            for (rel_path, raw_preset_type, name) in planned {
                sink.ensure_not_cancelled()?;
                let raw: String = body_stmt
                    .query_row([&raw_preset_type, &name], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("Read export preset body", e))?;
                let mut doc = JsonDocument::parse(raw.as_bytes()).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Invalid preset JSON for '{raw_preset_type}/{name}': {error}"
                    ))
                })?;
                let has_matching_name =
                    doc.get::<String>(&["name"]).ok().flatten().as_deref() == Some(name.as_str());
                if has_matching_name {
                    sink.write_entry(&rel_path, raw.as_bytes())?;
                } else {
                    doc.set("name", &serde_json::Value::from(name.as_str()));
                    let bytes = doc.to_pretty_vec();
                    sink.write_entry(&rel_path, &bytes)?;
                }
            }
        }

        // 8. Secrets (`secrets.json`, only if explicitly requested)
        if include_secrets {
            sink.ensure_not_cancelled()?;
            let raw: Option<String> = conn
                .query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| r.get(0))
                .optional()
                .map_err(|e| map_sqlite_error("Export secrets", e))?;
            if let Some(raw) = raw {
                sink.write_entry("secrets.json", raw.as_bytes())?;
            }
        }

        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::fs;
    use std::sync::Arc;

    use rusqlite::params;
    use tt_domain::errors::DomainError;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::persona::Personas;
    use tt_domain::models::preset::PresetType;
    use tt_ports::repositories::preset_repository::PresetRepository;

    use super::{CHAT_JSONL_CHUNK_BYTES, export_user_structured_files};
    use crate::repositories::SqlitePresetRepository;
    use crate::sqlite::{SqliteLibrary, map_sqlite_error};
    use tt_ports::data_archive::StructuredExportSink;

    #[derive(Default)]
    struct VecStructuredExportSink {
        entries: Vec<(String, Vec<u8>)>,
    }

    impl StructuredExportSink for VecStructuredExportSink {
        fn ensure_not_cancelled(&self) -> Result<(), DomainError> {
            Ok(())
        }

        fn write_entry_with(
            &mut self,
            rel_path: &str,
            write_body: &mut dyn FnMut(&mut dyn std::io::Write) -> Result<(), DomainError>,
        ) -> Result<(), DomainError> {
            let mut bytes = Vec::new();
            write_body(&mut bytes)?;
            self.entries.push((rel_path.to_owned(), bytes));
            Ok(())
        }
    }

    fn collect_user_structured_files(
        library: &SqliteLibrary,
        user_root: &std::path::Path,
        include_secrets: bool,
    ) -> Result<Vec<(String, Vec<u8>)>, DomainError> {
        let mut sink = VecStructuredExportSink::default();
        export_user_structured_files(
            library,
            user_root,
            include_secrets,
            empty_personas,
            &mut sink,
        )?;
        Ok(sink.entries)
    }

    fn empty_personas(_: &std::path::Path) -> Result<Personas, DomainError> {
        Ok(Personas::default())
    }

    #[tokio::test]
    async fn exports_sqlite_presets_losslessly_with_collision_disambiguation_and_round_trip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqlitePresetRepository::new(Arc::clone(&library));

        repo.save_preset(
            "Creative",
            &PresetType::OpenAI,
            JsonDocument::parse(br#"{"temperature":0.85}"#).unwrap(),
        )
        .await
        .unwrap();
        repo.save_preset(
            "【明月青秋】",
            &PresetType::OpenAI,
            JsonDocument::parse(br#"{"temperature":0.6}"#).unwrap(),
        )
        .await
        .unwrap();

        // Seed colliding sanitized stems ("AB", "A:B", "A?B"), unencodable names ("???", "CON"),
        // case-insensitive colliding names ("Alpha", "alpha"), retired Text Completion rows
        // ("instruct", "context"), legacy API id ("kobold"), and a row whose stored JSON is
        // missing/mismatching `"name"`.
        for (name, temp_val) in [
            ("AB", 0.1),
            ("A:B", 0.2),
            ("A?B", 0.3),
            ("???", 0.4),
            ("CON", 0.5),
            ("Alpha", 0.65),
            (" Alpha ", 0.68),
            ("alpha", 0.75),
        ] {
            repo.save_preset(
                name,
                &PresetType::OpenAI,
                JsonDocument::parse(format!(r#"{{"temperature":{temp_val}}}"#).as_bytes()).unwrap(),
            )
            .await
            .unwrap();
        }
        library
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES ('instruct', 'Alpaca', '{\"name\":\"Alpaca\",\"input_sequence\":\"### Instruction:\"}', 'iii', 1, 100),
                            ('context', 'StoryCtx', '{\"name\":\"StoryCtx\",\"story_string\":\"{{description}}\"}', 'ccc', 1, 100),
                            ('kobold', 'LegacyApiId', '{\"temp\":0.9}', 'aaa', 1, 100),
                            ('OpenAI Settings', 'BodyFixed', '{\"name\":\"Wrong\",\"temperature\":1.2}', 'bbb', 1, 100)",
                    params![],
                )
                .map_err(|e| map_sqlite_error("seed extra preset rows", e))?;
                Ok(())
            })
            .unwrap();

        let exported_vec = collect_user_structured_files(&library, temp.path(), false)
            .expect("export structured files");

        // Every exported path must be case-insensitively unique.
        let mut lower_paths = HashSet::new();
        for (rel_path, _) in &exported_vec {
            assert!(
                lower_paths.insert(rel_path.to_lowercase()),
                "duplicate case-insensitive archive path: {rel_path}"
            );
        }

        let exported: BTreeMap<String, Vec<u8>> = exported_vec.into_iter().collect();
        assert_eq!(exported.len(), 14);
        assert!(exported.contains_key("OpenAI Settings/Creative.json"));
        assert!(exported.contains_key("OpenAI Settings/【明月青秋】.json"));
        assert!(exported.contains_key("OpenAI Settings/AB.json"));
        assert!(exported.contains_key("instruct/Alpaca.json"));
        assert!(exported.contains_key("context/StoryCtx.json"));
        assert!(exported.contains_key("KoboldAI Settings/LegacyApiId.json"));

        // Verify legacy row without `"name"` and row with mismatched `"name"` both carry exact logical name.
        let legacy_kobold: serde_json::Value =
            serde_json::from_slice(&exported["KoboldAI Settings/LegacyApiId.json"]).unwrap();
        assert_eq!(legacy_kobold["name"], "LegacyApiId");
        assert_eq!(legacy_kobold["temp"], 0.9);

        let body_fixed: serde_json::Value =
            serde_json::from_slice(&exported["OpenAI Settings/BodyFixed.json"]).unwrap();
        assert_eq!(body_fixed["name"], "BodyFixed");
        assert_eq!(body_fixed["temperature"], 1.2);

        // Full end-to-end ArchiveOverlayImport round-trip into a brand-new SQLite database:
        // verifies exact row counts, exact distinct primary keys (including `"Alpha"` vs `" Alpha "`),
        // and exact restored JSON content across all exported preset types.
        let extract_dir = tempfile::tempdir().expect("extract dir");
        let staged_user_dir = extract_dir.path().join("default-user");
        for (rel_path, bytes) in &exported {
            let target = staged_user_dir.join(rel_path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, bytes).unwrap();
        }

        let restore_dir = tempfile::tempdir().expect("restore dir");
        let restored_library =
            SqliteLibrary::open(restore_dir.path()).expect("open restored sqlite");
        restored_library
            .with_tx(|tx| {
                let (_report, _migrated) = crate::sqlite::migration::migrate_core_flat_data_in_tx(
                    tx,
                    extract_dir.path(),
                    crate::sqlite::migration::MigrationMode::ArchiveOverlayImport,
                )?;
                Ok(())
            })
            .expect("ArchiveOverlayImport succeeds losslessly");

        let restored_rows: Vec<(String, String, String)> = restored_library
            .with_read(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT preset_type, name, raw_json FROM presets ORDER BY preset_type, name",
                    )
                    .map_err(|e| map_sqlite_error("prepare restored presets", e))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(|e| map_sqlite_error("query restored presets", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("collect restored presets", e))
            })
            .unwrap();
        assert_eq!(
            restored_rows.len(),
            exported.len(),
            "every exported preset must restore to a distinct SQLite row without overwrite"
        );

        let mut recovered_openai = BTreeMap::<String, f64>::new();
        for (preset_type, name, raw_json) in &restored_rows {
            if preset_type != "OpenAI Settings" {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(raw_json).unwrap();
            assert_eq!(value["name"], name.as_str());
            let temperature = value["temperature"].as_f64().unwrap();
            assert!(
                recovered_openai.insert(name.clone(), temperature).is_none(),
                "duplicate recovered logical preset name: {name}"
            );
        }

        let expected_names: BTreeSet<String> = [
            "Creative",
            "【明月青秋】",
            "AB",
            "A:B",
            "A?B",
            "???",
            "CON",
            "Alpha",
            " Alpha ",
            "alpha",
            "BodyFixed",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(
            recovered_openai.keys().cloned().collect::<BTreeSet<_>>(),
            expected_names
        );
        assert_eq!(recovered_openai["AB"], 0.1);
        assert_eq!(recovered_openai["A:B"], 0.2);
        assert_eq!(recovered_openai["A?B"], 0.3);
        assert_eq!(recovered_openai["???"], 0.4);
        assert_eq!(recovered_openai["CON"], 0.5);
        assert_eq!(recovered_openai["Alpha"], 0.65);
        assert_eq!(recovered_openai[" Alpha "], 0.68);
        assert_eq!(recovered_openai["alpha"], 0.75);

        let restored_by_key: BTreeMap<(String, String), serde_json::Value> = restored_rows
            .into_iter()
            .map(|(pt, name, raw)| ((pt, name), serde_json::from_str(&raw).unwrap()))
            .collect();
        assert_eq!(
            restored_by_key[&("KoboldAI Settings".to_string(), "LegacyApiId".to_string())]["temp"],
            0.9
        );
        assert_eq!(
            restored_by_key[&("instruct".to_string(), "Alpaca".to_string())]["input_sequence"],
            "### Instruction:"
        );
        assert_eq!(
            restored_by_key[&("context".to_string(), "StoryCtx".to_string())]["story_string"],
            "{{description}}"
        );
    }

    #[test]
    fn structured_export_rejects_duplicate_logical_identity_across_legacy_and_canonical_type_keys()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");
        library
            .with_write(|conn| {
                for (preset_type, temp_val) in [("kobold", 0.5), ("KoboldAI Settings", 0.9)] {
                    conn.execute(
                        "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                         VALUES (?1, 'Shared', ?2, 'deadbeef', 1, 100)",
                        params![
                            preset_type,
                            format!(r#"{{"name":"Shared","temp":{temp_val}}}"#)
                        ],
                    )
                    .map_err(|e| map_sqlite_error("seed colliding preset_type rows", e))?;
                }
                Ok(())
            })
            .unwrap();

        let err = collect_user_structured_files(&library, temp.path(), false)
            .expect_err("legacy api_id + canonical directory_name collision must fail fast");
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && err
                    .to_string()
                    .contains("duplicate logical preset identity"),
            "expected duplicate logical preset identity error, got: {err:?}"
        );
    }

    #[test]
    fn structured_export_fails_fast_on_invalid_preset_rows() {
        for (label, preset_type, name, raw_json) in [
            (
                "unknown_type",
                "unknown_type",
                "Ignored",
                r#"{"name":"Ignored"}"#,
            ),
            (
                "traversal_name",
                "OpenAI Settings",
                "../escape",
                r#"{"name":"../escape"}"#,
            ),
            ("corrupt_json", "OpenAI Settings", "Broken", "{not-json"),
            ("non_object_json", "OpenAI Settings", "ArrayDoc", "[1,2,3]"),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let library = SqliteLibrary::open(temp.path()).expect("open sqlite");
            library
                .with_write(|conn| {
                    conn.execute(
                        "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                         VALUES (?1, ?2, ?3, 'deadbeef', 1, 100)",
                        params![preset_type, name, raw_json],
                    )
                    .map_err(|e| map_sqlite_error("seed invalid preset row", e))?;
                    Ok(())
                })
                .unwrap();

            let err = collect_user_structured_files(&library, temp.path(), false)
                .expect_err(&format!("expected InvalidData for case {label}"));
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "expected InvalidData for case {label}, got {err:?}"
            );
        }
    }

    #[test]
    fn exports_settings_json_with_decoupled_global_variables() {
        use serde_json::{Map, Value, json};

        use crate::repositories::SqliteSettingsRepository;

        // 1. Standard case: `settings_sections` (without `variables.global`) + decoupled `global_variables_v1`.
        // Also verifies authoritative `global_variables_v1` overrides any stale `variables.global` in `core`.
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('appearance', '{\"theme\":\"Cobalt\"}', 'h1', 100),
                            ('core', '{\"extension_settings\":{\"other\":\"kept\",\"variables\":{\"global\":{\"stale\":true}}}}', 'h2', 100)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed settings_sections", e))?;
                let mut globals = Map::new();
                globals.insert("gold".to_string(), json!(420));
                globals.insert("nested".to_string(), json!({ "flag": true }));
                SqliteSettingsRepository::write_global_variables_raw_in_tx(tx, &globals, 200)?;
                Ok(())
            })
            .unwrap();

        let exported: BTreeMap<String, Vec<u8>> =
            collect_user_structured_files(&library, temp.path(), false)
                .expect("export structured files")
                .into_iter()
                .collect();
        let settings_bytes = exported
            .get("settings.json")
            .expect("settings.json must be exported");
        let settings_json: Value =
            serde_json::from_slice(settings_bytes).expect("valid exported settings.json");
        assert_eq!(settings_json["theme"], "Cobalt");
        assert_eq!(settings_json["extension_settings"]["other"], "kept");
        assert_eq!(
            settings_json["extension_settings"]["variables"]["global"]["gold"],
            420
        );
        assert_eq!(
            settings_json["extension_settings"]["variables"]["global"]["nested"]["flag"],
            true
        );
        assert!(
            settings_json["extension_settings"]["variables"]["global"]
                .get("stale")
                .is_none(),
            "authoritative global_variables_v1 must override stale core globals"
        );

        // 2. Decoupled globals present even when `settings_sections` is empty still exports `settings.json`.
        let temp_only_globals = tempfile::tempdir().expect("tempdir");
        let library_only_globals =
            SqliteLibrary::open(temp_only_globals.path()).expect("open sqlite");
        library_only_globals
            .with_tx(|tx| {
                let mut globals = Map::new();
                globals.insert("solo".to_string(), json!("preserved"));
                SqliteSettingsRepository::write_global_variables_raw_in_tx(tx, &globals, 300)?;
                Ok(())
            })
            .unwrap();
        let exported_only_globals: BTreeMap<String, Vec<u8>> =
            collect_user_structured_files(&library_only_globals, temp_only_globals.path(), false)
                .expect("export globals-only structured files")
                .into_iter()
                .collect();
        let solo_json: Value = serde_json::from_slice(
            exported_only_globals
                .get("settings.json")
                .expect("settings.json must be exported when global_variables_v1 exists"),
        )
        .expect("valid globals-only settings.json");
        assert_eq!(
            solo_json["extension_settings"]["variables"]["global"]["solo"],
            "preserved"
        );

        // 3. Corrupt `global_variables_v1` row fails fast with InvalidData.
        library_only_globals
            .with_write(|conn| {
                conn.execute(
                    "UPDATE native_settings SET raw_json = '\"corrupt\"' WHERE key = ?1",
                    [SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY],
                )
                .map_err(|e| map_sqlite_error("corrupt global_variables_v1", e))?;
                Ok(())
            })
            .unwrap();
        let err =
            collect_user_structured_files(&library_only_globals, temp_only_globals.path(), false)
                .expect_err("corrupt global_variables_v1 must fail export");
        assert!(
            matches!(err, DomainError::InvalidData(_)),
            "expected InvalidData on corrupt global_variables_v1, got: {err:?}"
        );
    }

    #[test]
    fn exports_legacy_template_global_vars_before_lazy_migration_without_resurrection() {
        use serde_json::Value;

        use crate::repositories::SqliteSettingsRepository;

        // 1. Pre-lazy-migration DB: `settings_sections.core` has empty `{}` globals and
        // `native_settings['template_global_vars']` has legacy data (`global_variables_v1` absent).
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('core', '{\"extension_settings\":{\"other\":\"keep\",\"variables\":{\"global\":{}}}}', 'h1', 100)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed core", e))?;
                tx.execute(
                    "INSERT INTO native_settings (key, raw_json, updated_at_ms)
                     VALUES ('template_global_vars', '{\"legacy_flag\":true,\"dot.key\":7}', 500)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed template_global_vars", e))?;
                Ok(())
            })
            .unwrap();

        let exported: BTreeMap<String, Vec<u8>> =
            collect_user_structured_files(&library, temp.path(), false)
                .expect("export pre-migration legacy globals")
                .into_iter()
                .collect();
        let settings_json: Value = serde_json::from_slice(
            exported
                .get("settings.json")
                .expect("settings.json must be exported"),
        )
        .expect("valid settings.json");
        assert_eq!(settings_json["extension_settings"]["other"], "keep");
        assert_eq!(
            settings_json["extension_settings"]["variables"]["global"]["legacy_flag"],
            true
        );
        assert_eq!(
            settings_json["extension_settings"]["variables"]["global"]["dot.key"],
            7
        );

        // 2. Once `global_variables_v1` exists (even as `{}`), stale `template_global_vars` must NOT resurrect.
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                     VALUES (?1, '{}', 900)",
                    [SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY],
                )
                .map_err(|e| map_sqlite_error("seed empty global_variables_v1", e))?;
                Ok(())
            })
            .unwrap();
        let exported_empty: BTreeMap<String, Vec<u8>> =
            collect_user_structured_files(&library, temp.path(), false)
                .expect("export after explicit empty global_variables_v1")
                .into_iter()
                .collect();
        let empty_json: Value = serde_json::from_slice(
            exported_empty
                .get("settings.json")
                .expect("settings.json must be exported"),
        )
        .expect("valid settings.json");
        assert_eq!(
            empty_json["extension_settings"]["variables"]["global"],
            serde_json::json!({})
        );

        // 3. Only `template_global_vars` present (no `settings_sections` rows at all) still exports `settings.json`.
        let temp_only_legacy = tempfile::tempdir().expect("tempdir");
        let lib_only_legacy = SqliteLibrary::open(temp_only_legacy.path()).expect("open sqlite");
        lib_only_legacy
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO native_settings (key, raw_json, updated_at_ms)
                     VALUES ('template_global_vars', '{\"orphan\":123}', 600)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed orphan template_global_vars", e))?;
                Ok(())
            })
            .unwrap();
        let exported_orphan: BTreeMap<String, Vec<u8>> =
            collect_user_structured_files(&lib_only_legacy, temp_only_legacy.path(), false)
                .expect("export orphan template_global_vars")
                .into_iter()
                .collect();
        let orphan_json: Value = serde_json::from_slice(
            exported_orphan
                .get("settings.json")
                .expect("settings.json must be exported for orphan template_global_vars"),
        )
        .expect("valid orphan settings.json");
        assert_eq!(
            orphan_json["extension_settings"]["variables"]["global"]["orphan"],
            123
        );
    }

    #[test]
    fn streams_large_chat_jsonl_in_bounded_chunks_including_oversized_messages() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        let header = r#"{"chat_metadata":{"integrity":"chunk-test"}}"#;
        let normal_line = format!(r#"{{"name":"Alice","mes":"{}"}}"#, "a".repeat(2_000));
        let oversized_line = format!(
            r#"{{"name":"Alice","mes":"{}"}}"#,
            "z".repeat(CHAT_JSONL_CHUNK_BYTES + 4_096)
        );
        let tail_line = r#"{"name":"Bob","mes":"final"}"#;

        let mut expected = String::new();
        expected.push_str(header);
        expected.push('\n');
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO chats (kind, owner_key, file_name, header_raw, message_count, byte_size, created_at_ms, updated_at_ms)
                     VALUES ('character', 'Alice', 'large', ?1, 82, 250000, 100, 100)",
                    [header],
                )
                .map_err(|e| map_sqlite_error("insert chat", e))?;
                let chat_id = tx.last_insert_rowid();
                for idx in 0..80i64 {
                    tx.execute(
                        "INSERT INTO chat_messages (chat_id, msg_idx, role, name, mes, raw_json)
                         VALUES (?1, ?2, 'assistant', 'Alice', '', ?3)",
                        params![chat_id, idx, &normal_line],
                    )
                    .map_err(|e| map_sqlite_error("insert normal message", e))?;
                    expected.push_str(&normal_line);
                    expected.push('\n');
                }
                tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, mes, raw_json)
                     VALUES (?1, 80, 'assistant', 'Alice', '', ?2)",
                    params![chat_id, &oversized_line],
                )
                .map_err(|e| map_sqlite_error("insert oversized message", e))?;
                expected.push_str(&oversized_line);
                expected.push('\n');

                tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, mes, raw_json)
                     VALUES (?1, 81, 'user', 'Bob', 'final', ?2)",
                    params![chat_id, tail_line],
                )
                .map_err(|e| map_sqlite_error("insert tail message", e))?;
                expected.push_str(tail_line);
                expected.push('\n');
                Ok(())
            })
            .unwrap();

        struct RecordingChunkSink {
            entries: BTreeMap<String, Vec<u8>>,
            write_calls: usize,
            estimated_bytes: u64,
        }

        impl StructuredExportSink for RecordingChunkSink {
            fn ensure_not_cancelled(&self) -> Result<(), DomainError> {
                Ok(())
            }

            fn add_estimated_bytes(&mut self, bytes: u64) {
                self.estimated_bytes = self.estimated_bytes.saturating_add(bytes);
            }

            fn write_entry_with(
                &mut self,
                rel_path: &str,
                write_body: &mut dyn FnMut(&mut dyn std::io::Write) -> Result<(), DomainError>,
            ) -> Result<(), DomainError> {
                struct CountingWriter<'a> {
                    buf: Vec<u8>,
                    writes: &'a mut usize,
                }
                impl std::io::Write for CountingWriter<'_> {
                    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                        *self.writes += 1;
                        self.buf.extend_from_slice(data);
                        Ok(data.len())
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        Ok(())
                    }
                }
                let mut writer = CountingWriter {
                    buf: Vec::new(),
                    writes: &mut self.write_calls,
                };
                write_body(&mut writer)?;
                self.entries.insert(rel_path.to_owned(), writer.buf);
                Ok(())
            }
        }

        let mut sink = RecordingChunkSink {
            entries: BTreeMap::new(),
            write_calls: 0,
            estimated_bytes: 0,
        };
        export_user_structured_files(&library, temp.path(), false, empty_personas, &mut sink)
            .expect("stream large chat");

        assert_eq!(sink.estimated_bytes, 250_000);
        assert!(
            sink.write_calls >= 4,
            "expected multi-chunk writes for large chat, got {}",
            sink.write_calls
        );
        assert_eq!(
            sink.entries["chats/Alice/large.jsonl"],
            expected.into_bytes()
        );
    }

    #[test]
    fn exports_world_books_one_at_a_time_losslessly_and_cancels_before_reading_next_book() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::sqlite::world_info_sql::{
            list_world_books_meta_conn, read_world_entries_for_book,
            upsert_world_book_from_json_in_tx,
        };
        use tt_domain::models::world_info::codec::serialize_world_book_json;

        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        let alpha_blob = "A".repeat(128 * 1024);
        let beta_blob = "B".repeat(128 * 1024);
        let alpha_raw = format!(
            r#"{{"name":"Alpha Lore","extensions":{{"tag":"alpha"}},"originalData":{{"blob":"{alpha_blob}"}},"entries":{{"10":{{"uid":10,"comment":"Second","key":["k2"],"content":"Body 2","extra":true}},"2":{{"uid":2,"comment":"First","key":["k1"],"content":"Body 1"}}}}}}"#
        );
        let beta_raw = format!(
            r#"{{"name":"Beta Lore","originalData":{{"blob":"{beta_blob}"}},"entries":{{"0":{{"uid":0,"comment":"Citadel","key":["citadel"],"content":"High walls"}}}}}}"#
        );

        library
            .with_tx(|tx| {
                upsert_world_book_from_json_in_tx(tx, "01_Alpha", alpha_raw.as_bytes(), 100)?;
                upsert_world_book_from_json_in_tx(tx, "02_Beta", beta_raw.as_bytes(), 200)?;
                Ok(())
            })
            .expect("seed world books");

        // 1. Lossless export matches full `serialize_world_book_json` byte-for-byte.
        let expected_by_name: BTreeMap<String, Vec<u8>> = library
            .with_read(|conn| {
                let mut out = BTreeMap::new();
                for meta in list_world_books_meta_conn(conn)? {
                    let entries = read_world_entries_for_book(conn, &meta.name)?;
                    let bytes = serialize_world_book_json(&meta, &entries)?;
                    out.insert(format!("worlds/{}.json", meta.name), bytes);
                }
                Ok(out)
            })
            .expect("compute reference world book bytes");

        let exported: BTreeMap<String, Vec<u8>> =
            collect_user_structured_files(&library, temp.path(), false)
                .expect("export world books")
                .into_iter()
                .collect();
        assert_eq!(exported.len(), 2);
        assert_eq!(
            exported["worlds/01_Alpha.json"],
            expected_by_name["worlds/01_Alpha.json"]
        );
        assert_eq!(
            exported["worlds/02_Beta.json"],
            expected_by_name["worlds/02_Beta.json"]
        );
        let alpha_json: serde_json::Value =
            serde_json::from_slice(&exported["worlds/01_Alpha.json"]).expect("valid alpha json");
        assert_eq!(alpha_json["originalData"]["blob"], alpha_blob);
        assert_eq!(alpha_json["extensions"]["tag"], "alpha");
        let alpha_entry_keys: Vec<&String> = alpha_json["entries"]
            .as_object()
            .expect("entries object")
            .keys()
            .collect();
        assert_eq!(alpha_entry_keys, vec!["10", "2"]);

        // 2. Replace `02_Beta`'s `book_meta_raw` with a SQLite BLOB (which fails `row.get::<_, String>`
        //    if eagerly fetched) and cancel right after `worlds/01_Alpha.json` is written.
        //    Export must return `Cancelled` without ever reading `02_Beta`'s `book_meta_raw`.
        library
            .with_write(|conn| {
                conn.execute(
                    "UPDATE world_books SET book_meta_raw = X'deadbeef' WHERE name = '02_Beta'",
                    [],
                )
                .map_err(|e| map_sqlite_error("poison second book_meta_raw with blob", e))?;
                Ok(())
            })
            .expect("poison second book");

        struct CancelAfterFirstWorldSink {
            cancelled: AtomicBool,
            emitted_paths: Vec<String>,
        }

        impl StructuredExportSink for CancelAfterFirstWorldSink {
            fn ensure_not_cancelled(&self) -> Result<(), DomainError> {
                if self.cancelled.load(Ordering::Acquire) {
                    return Err(DomainError::cancelled("Job cancelled"));
                }
                Ok(())
            }

            fn write_entry_with(
                &mut self,
                rel_path: &str,
                write_body: &mut dyn FnMut(&mut dyn std::io::Write) -> Result<(), DomainError>,
            ) -> Result<(), DomainError> {
                let mut bytes = Vec::new();
                write_body(&mut bytes)?;
                self.emitted_paths.push(rel_path.to_owned());
                if rel_path == "worlds/01_Alpha.json" {
                    self.cancelled.store(true, Ordering::Release);
                }
                Ok(())
            }
        }

        let mut sink = CancelAfterFirstWorldSink {
            cancelled: AtomicBool::new(false),
            emitted_paths: Vec::new(),
        };
        let err =
            export_user_structured_files(&library, temp.path(), false, empty_personas, &mut sink)
                .expect_err("export must stop with Cancelled after first world book");
        assert!(
            matches!(err, DomainError::Cancelled(_)),
            "expected Cancelled before reading poisoned 02_Beta book_meta_raw, got: {err:?}"
        );
        assert_eq!(sink.emitted_paths, vec!["worlds/01_Alpha.json".to_string()]);
    }
}
