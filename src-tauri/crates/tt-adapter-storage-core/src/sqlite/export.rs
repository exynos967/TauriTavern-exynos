use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::OptionalExtension;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::{Personas, insert_personas};
use tt_domain::models::preset::PresetType;
use tt_domain::models::settings::repair::repair_prompt_manager_settings;

use crate::preset_file_naming::canonical_preset_file_stem;
use crate::repositories::{
    ALL_PRESET_TYPES, SqliteSettingsRepository, preset_type_db_key, validate_preset_name,
};

use super::migration::sha256_hex;
use super::{SqliteLibrary, map_sqlite_error};

const MAX_ARCHIVE_FILENAME_BYTES: usize = 255;

fn resolve_preset_type(raw: &str) -> Option<PresetType> {
    ALL_PRESET_TYPES
        .iter()
        .find(|pt| preset_type_db_key(pt) == raw)
        .cloned()
        .or_else(|| PresetType::from_api_id(raw))
}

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

/// Materializes SillyTavern-compatible user backup files directly from `SqliteLibrary`
/// via thin export codecs without creating temporary flat shadow files on disk.
///
/// Returned entries are `(relative_path_inside_user_dir, utf8_or_binary_bytes)`:
/// - `settings.json` (merged from `settings_sections` + decoupled `global_variables_v1` + prompt-manager repair + personas)
/// - `tauritavern-settings.json` & `settings/dynamic-theme.json` (from `native_settings`)
/// - `chats/<owner_key>/<file_name>.jsonl`
/// - `chats/<owner_key>/.tauritavern/<owner_identity>/<namespace>/<entry_key>.json`
/// - `group chats/<file_name>.jsonl`
/// - `group chats/.tauritavern/<owner_identity>/<namespace>/<entry_key>.json`
/// - `backups/<chat_backup>.jsonl[.zst]` & `backups/settings_*.json` / `snapshots/*.json`
/// - `worlds/<name>.json`
/// - `groups/<id>.json`
/// - `themes/<name>.json`
/// - `QuickReplies/<name>.json`
/// - `movingUI/<name>.json`
/// - `<PresetType::directory_name()>/<canonical_stem>.json` (from `presets`)
/// - `secrets.json` (only when `include_secrets == true`)
pub fn export_user_structured_files(
    library: &SqliteLibrary,
    user_root: &Path,
    include_secrets: bool,
    read_personas: fn(&Path) -> Result<Personas, DomainError>,
) -> Result<Vec<(String, Vec<u8>)>, DomainError> {
    let personas = read_personas(user_root)?;
    library.with_read(|conn| {
        let mut files = Vec::<(String, Vec<u8>)>::new();

        // 1. Merged SillyTavern `settings.json`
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
            files.push(("settings.json".to_owned(), settings_doc.to_pretty_vec()));
        }

        // 1b. Native settings stored under `default-user/`
        for (key, rel_path) in [
            ("tauritavern", "tauritavern-settings.json"),
            ("dynamic_theme", "settings/dynamic-theme.json"),
        ] {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = ?1",
                    [key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| map_sqlite_error("Export native_settings", e))?;
            if let Some(raw) = raw {
                files.push((rel_path.to_owned(), raw.into_bytes()));
            }
        }

        // 2. Character & group chats as standard `.jsonl`
        {
            let mut chat_stmt = conn
                .prepare("SELECT id, kind, owner_key, file_name, header_raw FROM chats ORDER BY kind ASC, owner_key ASC, file_name ASC")
                .map_err(|e| map_sqlite_error("Prepare export chats", e))?;
            let mut msg_stmt = conn
                .prepare("SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC")
                .map_err(|e| map_sqlite_error("Prepare export chat_messages", e))?;

            let chat_rows = chat_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| map_sqlite_error("Query export chats", e))?;

            for row in chat_rows {
                let (chat_id, kind, owner_key, file_name, header_raw) =
                    row.map_err(|e| map_sqlite_error("Read export chat row", e))?;
                let mut out = String::with_capacity(header_raw.len() + 256);
                out.push_str(&header_raw);
                out.push('\n');

                let msgs = msg_stmt
                    .query_map([chat_id], |r| r.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query export chat_messages", e))?;
                for msg in msgs {
                    let raw = msg.map_err(|e| map_sqlite_error("Read export chat message", e))?;
                    out.push_str(&raw);
                    out.push('\n');
                }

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
                files.push((rel_path, out.into_bytes()));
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
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
                .map_err(|e| map_sqlite_error("Query export chat_store_kv", e))?;
            for row in rows {
                let (scope_kind, owner_key, owner_identity, namespace, entry_key, raw) =
                    row.map_err(|e| map_sqlite_error("Read export chat_store_kv", e))?;
                let rel_path = if scope_kind == "group" {
                    format!("group chats/.tauritavern/{owner_identity}/{namespace}/{entry_key}.json")
                } else {
                    format!("chats/{owner_key}/.tauritavern/{owner_identity}/{namespace}/{entry_key}.json")
                };
                files.push((rel_path, raw.into_bytes()));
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
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                })
                .map_err(|e| map_sqlite_error("Query export chat_backups", e))?;
            for row in rows {
                let (file_name, format, payload) =
                    row.map_err(|e| map_sqlite_error("Read export chat_backup", e))?;
                let rel_path = if format == "zstd" && !file_name.ends_with(".zst") {
                    format!("backups/{file_name}.zst")
                } else {
                    format!("backups/{file_name}")
                };
                files.push((rel_path, payload));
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
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| map_sqlite_error("Query export settings_snapshots", e))?;
            for row in rows {
                let (id, raw) =
                    row.map_err(|e| map_sqlite_error("Read export settings_snapshot", e))?;
                let rel_path = if id.starts_with("settings_") && id.ends_with(".json") {
                    format!("backups/{id}")
                } else if id.ends_with(".json") {
                    format!("snapshots/{id}")
                } else {
                    format!("snapshots/{id}.json")
                };
                files.push((rel_path, raw.into_bytes()));
            }
        }

        // 3. World infos (`worlds/<name>.json`, losslessly reconstructed from `world_books` + `world_entries`)
        {
            let books = super::world_info_sql::list_world_books_meta_conn(conn)?;
            for meta in books {
                let entries = super::world_info_sql::read_world_entries_for_book(conn, &meta.name)?;
                let raw = tt_domain::models::world_info::codec::serialize_world_book_json(
                    &meta, &entries,
                )?;
                files.push((format!("worlds/{}.json", meta.name), raw));
            }
        }

        // 4. Groups (`groups/<id>.json`)
        {
            let mut stmt = conn
                .prepare("SELECT id, raw_json FROM groups ORDER BY id ASC")
                .map_err(|e| map_sqlite_error("Prepare export groups", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| map_sqlite_error("Query export groups", e))?;
            for row in rows {
                let (id, raw) = row.map_err(|e| map_sqlite_error("Read export group", e))?;
                files.push((format!("groups/{id}.json"), raw.into_bytes()));
            }
        }

        // 5. Themes (`themes/<name>.json`)
        {
            let mut stmt = conn
                .prepare("SELECT name, raw_json FROM themes ORDER BY name ASC")
                .map_err(|e| map_sqlite_error("Prepare export themes", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| map_sqlite_error("Query export themes", e))?;
            for row in rows {
                let (name, raw) = row.map_err(|e| map_sqlite_error("Read export theme", e))?;
                files.push((format!("themes/{name}.json"), raw.into_bytes()));
            }
        }

        // 6. Quick Replies (`QuickReplies/<name>.json`)
        {
            let mut stmt = conn
                .prepare("SELECT name, raw_json FROM quick_replies ORDER BY name ASC")
                .map_err(|e| map_sqlite_error("Prepare export quick_replies", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| map_sqlite_error("Query export quick_replies", e))?;
            for row in rows {
                let (name, raw) =
                    row.map_err(|e| map_sqlite_error("Read export quick_reply", e))?;
                files.push((format!("QuickReplies/{name}.json"), raw.into_bytes()));
            }
        }

        // 6b. MovingUI presets (`movingUI/<name>.json`)
        {
            let mut stmt = conn
                .prepare("SELECT name, raw_json FROM moving_ui_presets ORDER BY name ASC")
                .map_err(|e| map_sqlite_error("Prepare export moving_ui_presets", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| map_sqlite_error("Query export moving_ui_presets", e))?;
            for row in rows {
                let (name, raw) =
                    row.map_err(|e| map_sqlite_error("Read export moving_ui_preset", e))?;
                files.push((format!("movingUI/{name}.json"), raw.into_bytes()));
            }
        }

        // 7. Presets (`<PresetType::directory_name()>/<unique_stem>.json`)
        {
            struct StagedExportPreset {
                preset_type: PresetType,
                name: String,
                bytes: Vec<u8>,
                base_stem: Option<String>,
            }

            let mut stmt = conn
                .prepare(
                    "SELECT preset_type, name, raw_json
                     FROM presets
                     ORDER BY preset_type ASC, name ASC",
                )
                .map_err(|e| map_sqlite_error("Prepare export presets", e))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| map_sqlite_error("Query export presets", e))?;

            let mut staged = Vec::<StagedExportPreset>::new();
            let mut seen_logical_identities = HashSet::<(PresetType, String)>::new();
            for row in rows {
                let (raw_preset_type, name, raw) =
                    row.map_err(|e| map_sqlite_error("Read export preset", e))?;
                let preset_type = resolve_preset_type(&raw_preset_type).ok_or_else(|| {
                    DomainError::InvalidData(format!(
                        "Cannot export preset '{name}' with unknown preset_type '{raw_preset_type}'"
                    ))
                })?;
                validate_preset_name(&name)?;
                if !seen_logical_identities.insert((preset_type.clone(), name.clone())) {
                    return Err(DomainError::InvalidData(format!(
                        "Cannot export duplicate logical preset identity '{}/{}' (raw preset_type '{raw_preset_type}')",
                        preset_type.directory_name(),
                        name
                    )));
                }
                let mut doc = JsonDocument::parse(raw.as_bytes()).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Invalid preset JSON for '{raw_preset_type}/{name}': {error}"
                    ))
                })?;
                let has_matching_name =
                    doc.get::<String>(&["name"]).ok().flatten().as_deref() == Some(name.as_str());
                let bytes = if has_matching_name {
                    raw.into_bytes()
                } else {
                    doc.set("name", &serde_json::Value::from(name.as_str()));
                    doc.to_pretty_vec()
                };
                let base_stem = canonical_preset_file_stem(&name).ok();
                staged.push(StagedExportPreset {
                    preset_type,
                    name,
                    bytes,
                    base_stem,
                });
            }

            let mut base_stem_counts = HashMap::<(&'static str, String), usize>::new();
            for item in &staged {
                if let Some(stem) = &item.base_stem {
                    *base_stem_counts
                        .entry((item.preset_type.directory_name(), stem.to_lowercase()))
                        .or_insert(0) += 1;
                }
            }

            // Reserve exact-match canonical stems before sanitized/hashed fallbacks so a clean
            // preset like "AB" keeps "AB.json" while colliding variants like "A:B" get disambiguated.
            staged.sort_by(|a, b| {
                let a_non_exact = a.base_stem.as_deref() != Some(a.name.as_str());
                let b_non_exact = b.base_stem.as_deref() != Some(b.name.as_str());
                a.preset_type
                    .directory_name()
                    .cmp(b.preset_type.directory_name())
                    .then_with(|| a_non_exact.cmp(&b_non_exact))
                    .then_with(|| a.name.cmp(&b.name))
            });

            let mut used_lower_paths = HashSet::<String>::new();
            let mut preset_files = Vec::<(String, Vec<u8>)>::with_capacity(staged.len());
            for item in staged {
                let dir = item.preset_type.directory_name();
                let ext = item.preset_type.extension();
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
                preset_files.push((rel_path, item.bytes));
            }
            preset_files.sort_by(|a, b| a.0.cmp(&b.0));
            files.extend(preset_files);
        }

        // 8. Secrets (`secrets.json`, only if explicitly requested)
        if include_secrets {
            let raw: Option<String> = conn
                .query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| r.get(0))
                .optional()
                .map_err(|e| map_sqlite_error("Export secrets", e))?;
            if let Some(raw) = raw {
                files.push(("secrets.json".to_owned(), raw.into_bytes()));
            }
        }

        Ok(files)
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

    use super::export_user_structured_files;
    use crate::repositories::SqlitePresetRepository;
    use crate::sqlite::{SqliteLibrary, map_sqlite_error};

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
        repo.save_preset(
            "Alpaca",
            &PresetType::Instruct,
            JsonDocument::parse(b"{\"input_sequence\":\"### Instruction:\"}").unwrap(),
        )
        .await
        .unwrap();
        repo.save_preset(
            "StoryCtx",
            &PresetType::Context,
            JsonDocument::parse(br#"{"story_string":"{{description}}"}"#).unwrap(),
        )
        .await
        .unwrap();

        // Seed colliding sanitized stems ("AB", "A:B", "A?B"), unencodable names ("???", "CON"),
        // case-insensitive colliding names ("Alpha", "alpha"), legacy API id ("kobold"), and a
        // row whose stored JSON is missing/mismatching `"name"`.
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
                     VALUES ('kobold', 'LegacyApiId', '{\"temp\":0.9}', 'aaa', 1, 100),
                            ('OpenAI Settings', 'BodyFixed', '{\"name\":\"Wrong\",\"temperature\":1.2}', 'bbb', 1, 100)",
                    params![],
                )
                .map_err(|e| map_sqlite_error("seed extra preset rows", e))?;
                Ok(())
            })
            .unwrap();

        let exported_vec =
            export_user_structured_files(&library, temp.path(), false, empty_personas)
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

        let err = export_user_structured_files(&library, temp.path(), false, empty_personas)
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

            let err = export_user_structured_files(&library, temp.path(), false, empty_personas)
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
            export_user_structured_files(&library, temp.path(), false, empty_personas)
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
        let exported_only_globals: BTreeMap<String, Vec<u8>> = export_user_structured_files(
            &library_only_globals,
            temp_only_globals.path(),
            false,
            empty_personas,
        )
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
        let err = export_user_structured_files(
            &library_only_globals,
            temp_only_globals.path(),
            false,
            empty_personas,
        )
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
            export_user_structured_files(&library, temp.path(), false, empty_personas)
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
            export_user_structured_files(&library, temp.path(), false, empty_personas)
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
        let exported_orphan: BTreeMap<String, Vec<u8>> = export_user_structured_files(
            &lib_only_legacy,
            temp_only_legacy.path(),
            false,
            empty_personas,
        )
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
}
