use std::path::Path;

use rusqlite::OptionalExtension;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::{Personas, insert_personas};
use tt_domain::models::settings::repair::repair_prompt_manager_settings;

use super::{SqliteLibrary, map_sqlite_error};

const SECTION_KEYS: [&str; 5] = ["appearance", "presets", "layout", "persona_state", "core"];

/// Materializes SillyTavern-compatible user backup files directly from `SqliteLibrary`
/// via thin export codecs without creating temporary flat shadow files on disk.
///
/// Returned entries are `(relative_path_inside_user_dir, utf8_bytes)`:
/// - `settings.json` (merged from `settings_sections` + prompt-manager repair + personas)
/// - `chats/<owner_key>/<file_name>.jsonl`
/// - `group chats/<file_name>.jsonl`
/// - `worlds/<name>.json`
/// - `groups/<id>.json`
/// - `themes/<name>.json`
/// - `QuickReplies/<name>.json`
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
        if has_any_section {
            repair_prompt_manager_settings(&mut settings_doc);
            insert_personas(&mut settings_doc, &personas)?;
            files.push(("settings.json".to_owned(), settings_doc.to_pretty_vec()));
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

        // 3. World infos (`worlds/<name>.json`, preserving exact UTF-8 raw_json)
        {
            let mut stmt = conn
                .prepare("SELECT name, raw_json FROM world_infos ORDER BY name ASC")
                .map_err(|e| map_sqlite_error("Prepare export world_infos", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| map_sqlite_error("Query export world_infos", e))?;
            for row in rows {
                let (name, raw) = row.map_err(|e| map_sqlite_error("Read export world_info", e))?;
                files.push((format!("worlds/{name}.json"), raw.into_bytes()));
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

        // 7. Secrets (`secrets.json`, only if explicitly requested)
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
