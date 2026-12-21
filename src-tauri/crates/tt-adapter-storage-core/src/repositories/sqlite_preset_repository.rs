use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use rusqlite::params;
use serde_json::Value;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::preset::PresetType;
use tt_ports::repositories::content_repository::{ContentRepository, ContentType};
use tt_ports::repositories::preset_repository::PresetRepository;

use crate::preset_file_naming::load_named_preset_files_strict_io;
use crate::sillytavern_sorting::sort_strings_sillytavern_name;
use crate::sqlite::migration::sha256_hex;
use crate::sqlite::{
    SqliteLibrary, exec, exec_or_not_found, map_sqlite_error, now_epoch_ms, query_optional,
    query_vec,
};

/// All supported preset types migrated and managed in the unified SQLite `presets` table.
pub const ALL_PRESET_TYPES: [PresetType; 8] = [
    PresetType::Kobold,
    PresetType::Novel,
    PresetType::OpenAI,
    PresetType::TextGen,
    PresetType::Instruct,
    PresetType::Context,
    PresetType::SysPrompt,
    PresetType::Reasoning,
];

/// Canonical database key stored in `presets.preset_type`.
pub fn preset_type_db_key(preset_type: &PresetType) -> &'static str {
    preset_type.directory_name()
}

pub const META_LEGACY_PRESETS_MIGRATED: &str = "presets_legacy_files_migrated_v8";
pub const META_LEGACY_PRESETS_SKIPPED: &str = "presets_legacy_migration_skipped_v8";

/// Validates a logical preset name fail-fast before any SQLite read/write.
pub fn validate_preset_name(name: &str) -> Result<&str, DomainError> {
    if name.trim().is_empty() {
        return Err(DomainError::InvalidData(
            "Preset name cannot be empty".to_string(),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(DomainError::InvalidData(format!(
            "Preset name contains invalid control characters: '{}'",
            name
        )));
    }
    if name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return Err(DomainError::InvalidData(format!(
            "Preset name contains invalid path traversal sequence: '{}'",
            name
        )));
    }
    Ok(name)
}

/// Abstraction for reading bundled default preset documents without coupling
/// `tt-adapter-storage-core` to the host `tauritavern` crate's `BundledResources`.
pub trait DefaultPresetAssetReader: Send + Sync {
    fn read_resource_document(&self, relative_path: &str) -> Result<JsonDocument, DomainError>;
}

impl<F> DefaultPresetAssetReader for F
where
    F: Fn(&str) -> Result<JsonDocument, DomainError> + Send + Sync,
{
    fn read_resource_document(&self, relative_path: &str) -> Result<JsonDocument, DomainError> {
        self(relative_path)
    }
}

/// SQLite-backed implementation of [`PresetRepository`] backed by the v8 `presets` table.
pub struct SqlitePresetRepository {
    library: Arc<SqliteLibrary>,
    content_repository: Option<Arc<dyn ContentRepository>>,
    default_asset_reader: Option<Arc<dyn DefaultPresetAssetReader>>,
}

impl SqlitePresetRepository {
    /// Creates a repository without bundled default preset fallback (`get_default_preset` returns `Ok(None)`).
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self {
            library,
            content_repository: None,
            default_asset_reader: None,
        }
    }

    /// Creates a repository wired with bundled default preset lookup matching `FilePresetRepository`.
    pub fn with_defaults(
        library: Arc<SqliteLibrary>,
        content_repository: Arc<dyn ContentRepository>,
        default_asset_reader: Arc<dyn DefaultPresetAssetReader>,
    ) -> Self {
        Self {
            library,
            content_repository: Some(content_repository),
            default_asset_reader: Some(default_asset_reader),
        }
    }

    /// Lists all preset names stored for `preset_type` sorted in SillyTavern display order.
    pub async fn list_presets(&self, preset_type: &PresetType) -> Result<Vec<String>, DomainError> {
        let type_key = preset_type_db_key(preset_type).to_owned();
        self.library
            .read_async(move |conn| {
                let mut names = query_vec(
                    conn,
                    "SELECT name FROM presets WHERE preset_type = ?1 ORDER BY name ASC",
                    [type_key],
                    |row| row.get::<_, String>(0),
                    [
                        "Prepare list presets",
                        "Query list presets",
                        "Read preset name row",
                    ],
                )?;
                sort_strings_sillytavern_name(&mut names);
                Ok(names)
            })
            .await
    }

    /// Idempotently imports legacy on-disk preset JSON files from
    /// `<user_dir>/<preset_type.directory_name()>/*.json` into SQLite `presets`.
    ///
    /// Uses `INSERT OR IGNORE` so already-migrated or edited SQLite rows always win, and
    /// records a one-time completion marker in `schema_meta` inside the same write transaction
    /// so later deletions of migrated presets never resurrect from leftover flat files on restart.
    pub async fn migrate_legacy_preset_files(&self, user_dir: &Path) -> Result<usize, DomainError> {
        let already_migrated = self
            .library
            .read_async(|conn| {
                let marker: Option<String> = query_optional(
                    conn,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_LEGACY_PRESETS_MIGRATED],
                    |row| row.get(0),
                    "Check legacy preset migration marker",
                )?;
                Ok(marker.as_deref() == Some("1"))
            })
            .await?;
        if already_migrated {
            return Ok(0);
        }

        let mut staged: Vec<(&'static str, String, String, String)> = Vec::new();
        let mut skipped_diagnostics: Vec<String> = Vec::new();

        for preset_type in &ALL_PRESET_TYPES {
            let dir = user_dir.join(preset_type.directory_name());
            let type_key = preset_type_db_key(preset_type);
            let (files, dir_skipped) = load_named_preset_files_strict_io(&dir).await?;
            for reason in dir_skipped {
                tracing::warn!(
                    preset_type = type_key,
                    "Skipped corrupt legacy preset file during SQLite migration: {reason}"
                );
                skipped_diagnostics.push(format!("{type_key}: {reason}"));
            }
            for file in files {
                if let Err(error) = validate_preset_name(&file.name) {
                    tracing::warn!(
                        preset_type = type_key,
                        preset_name = %file.name,
                        "Skipped legacy preset file during SQLite migration: {error}"
                    );
                    skipped_diagnostics.push(format!(
                        "{type_key}: invalid preset name '{}': {error}",
                        file.name
                    ));
                    continue;
                }
                if let Err(error) = JsonDocument::parse(file.raw_content.as_bytes()) {
                    tracing::warn!(
                        preset_type = type_key,
                        preset_name = %file.name,
                        "Skipped invalid legacy preset JSON during SQLite migration: {error}"
                    );
                    skipped_diagnostics.push(format!(
                        "{type_key}: invalid preset JSON for '{}': {error}",
                        file.name
                    ));
                    continue;
                }
                let digest = sha256_hex(file.raw_content.as_bytes());
                staged.push((type_key, file.name, file.raw_content, digest));
            }
        }

        let skipped_json = if skipped_diagnostics.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&skipped_diagnostics).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to serialize legacy preset migration diagnostics: {error}"
                    ))
                })?,
            )
        };

        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                let mut imported = 0usize;
                for (type_key, name, raw_json, digest) in staged {
                    let affected = exec(
                        tx,
                        "INSERT OR IGNORE INTO presets
                            (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                        params![type_key, name, raw_json, digest, now],
                        "Import legacy preset into SQLite",
                    )?;
                    imported += affected;
                }
                if let Some(skipped_json) = skipped_json {
                    exec(
                        tx,
                        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                        params![META_LEGACY_PRESETS_SKIPPED, skipped_json],
                        "Record skipped legacy preset diagnostics",
                    )?;
                }
                exec(
                    tx,
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, '1')",
                    [META_LEGACY_PRESETS_MIGRATED],
                    "Record legacy preset migration marker",
                )?;
                Ok(imported)
            })
            .await
    }

    /// Inserts a bundled default preset row into SQLite `presets` if no row with
    /// `(preset_type, name)` already exists (`INSERT OR IGNORE`), preserving any
    /// existing user edits.
    pub async fn seed_preset_if_absent_in_library(
        library: &Arc<SqliteLibrary>,
        preset_type: &PresetType,
        name: &str,
        raw_json: &str,
    ) -> Result<bool, DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        JsonDocument::parse(raw_json.as_bytes()).map_err(|error| {
            DomainError::InvalidData(format!("Invalid default preset JSON for '{name}': {error}"))
        })?;
        let type_key = preset_type_db_key(preset_type).to_owned();
        let digest = sha256_hex(raw_json.as_bytes());
        let raw_json = raw_json.to_owned();
        let now = now_epoch_ms();
        let affected = library
            .tx_async(move |tx| {
                exec(
                    tx,
                    "INSERT OR IGNORE INTO presets
                        (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                    params![type_key, name, raw_json, digest, now],
                    "Seed default preset into SQLite",
                )
            })
            .await?;
        Ok(affected > 0)
    }

    fn map_content_type(content_type: &ContentType) -> Option<PresetType> {
        match content_type {
            ContentType::KoboldPreset => Some(PresetType::Kobold),
            ContentType::NovelPreset => Some(PresetType::Novel),
            ContentType::OpenAIPreset => Some(PresetType::OpenAI),
            ContentType::TextGenPreset => Some(PresetType::TextGen),
            ContentType::Instruct => Some(PresetType::Instruct),
            ContentType::Context => Some(PresetType::Context),
            ContentType::SysPrompt => Some(PresetType::SysPrompt),
            ContentType::Reasoning => Some(PresetType::Reasoning),
            _ => None,
        }
    }
}

#[async_trait]
impl PresetRepository for SqlitePresetRepository {
    async fn save_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
        mut preset: JsonDocument,
    ) -> Result<(), DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        let type_key = preset_type_db_key(preset_type).to_owned();

        // Preserve logical name in place matching FilePresetRepository semantics.
        preset.set("name", &Value::from(name.as_str()));
        let pretty_bytes = preset.to_pretty_vec();
        JsonDocument::parse(&pretty_bytes).map_err(|error| {
            DomainError::InvalidData(format!("Invalid preset JSON for '{name}': {error}"))
        })?;
        let raw_json = String::from_utf8(pretty_bytes).map_err(|error| {
            DomainError::InvalidData(format!(
                "Preset JSON for '{name}' is not valid UTF-8: {error}"
            ))
        })?;
        let digest = sha256_hex(raw_json.as_bytes());
        let now = now_epoch_ms();

        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO presets
                        (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5)
                     ON CONFLICT(preset_type, name) DO UPDATE SET
                        raw_json = excluded.raw_json,
                        sha256 = excluded.sha256,
                        revision = presets.revision + 1,
                        updated_at_ms = excluded.updated_at_ms",
                    params![type_key, name, raw_json, digest, now],
                )
                .map_err(|error| map_sqlite_error("Failed to save preset", error))?;
                Ok(())
            })
            .await
    }

    async fn delete_preset(&self, name: &str, preset_type: &PresetType) -> Result<(), DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        let type_key = preset_type_db_key(preset_type).to_owned();

        self.library
            .write_async(move |conn| {
                exec_or_not_found(
                    conn,
                    "DELETE FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![type_key, &name],
                    "Failed to delete preset",
                    || format!("Preset not found: {name}"),
                )
            })
            .await
    }

    async fn preset_exists(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<bool, DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        let type_key = preset_type_db_key(preset_type).to_owned();

        self.library
            .read_async(move |conn| {
                let exists: Option<i64> = query_optional(
                    conn,
                    "SELECT 1 FROM presets WHERE preset_type = ?1 AND name = ?2 LIMIT 1",
                    params![type_key, name],
                    |row| row.get(0),
                    "Failed to check preset existence",
                )?;
                Ok(exists.is_some())
            })
            .await
    }

    async fn get_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        let type_key = preset_type_db_key(preset_type).to_owned();
        let lookup_name = name.clone();

        let raw_json = self
            .library
            .read_async(move |conn| {
                query_optional(
                    conn,
                    "SELECT raw_json FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![type_key, lookup_name],
                    |row| row.get::<_, String>(0),
                    "Failed to read preset",
                )
            })
            .await?;

        raw_json
            .map(|text| {
                JsonDocument::parse(text.as_bytes()).map_err(|error| {
                    DomainError::InvalidData(format!("Invalid preset JSON for '{name}': {error}"))
                })
            })
            .transpose()
    }

    async fn get_default_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        let (Some(content_repository), Some(default_asset_reader)) =
            (&self.content_repository, &self.default_asset_reader)
        else {
            return Ok(None);
        };

        let content_items = content_repository.get_content_index().await?;
        for item in content_items {
            if let Some(item_type) = Self::map_content_type(&item.content_type)
                && item_type == *preset_type
            {
                let item_name = Path::new(&item.filename)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&item.filename);
                if item_name == name {
                    let relative_path = format!("default/content/{}", item.filename);
                    return default_asset_reader
                        .read_resource_document(&relative_path)
                        .map(Some);
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tt_ports::repositories::content_repository::ContentItem;

    struct StubContentRepository {
        items: Vec<ContentItem>,
    }

    #[async_trait]
    impl ContentRepository for StubContentRepository {
        async fn copy_default_content_to_user(
            &self,
            _user_handle: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn get_content_index(&self) -> Result<Vec<ContentItem>, DomainError> {
            Ok(self.items.clone())
        }
    }

    fn doc(json: &str) -> JsonDocument {
        JsonDocument::parse(json.as_bytes()).expect("valid test JsonDocument")
    }

    #[tokio::test]
    async fn crud_revision_bump_and_sha256_tracking_work_end_to_end() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");
        let repo = SqlitePresetRepository::new(Arc::clone(&library));

        assert!(
            !repo
                .preset_exists("Creative", &PresetType::OpenAI)
                .await
                .unwrap()
        );
        assert!(
            repo.get_preset("Creative", &PresetType::OpenAI)
                .await
                .unwrap()
                .is_none()
        );

        // Save v1: inserts row with revision = 1 and injects `name` field.
        repo.save_preset(
            "Creative",
            &PresetType::OpenAI,
            doc(r#"{"temperature":0.7,"top_p":0.95}"#),
        )
        .await
        .expect("save v1");

        assert!(
            repo.preset_exists("Creative", &PresetType::OpenAI)
                .await
                .unwrap()
        );
        let loaded = repo
            .get_preset("Creative", &PresetType::OpenAI)
            .await
            .unwrap()
            .expect("preset exists");
        assert_eq!(
            loaded.get::<String>(&["name"]).unwrap().as_deref(),
            Some("Creative")
        );
        assert_eq!(loaded.get::<f64>(&["temperature"]).unwrap(), Some(0.7));

        let (rev1, sha1): (i64, String) = library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT revision, sha256 FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![preset_type_db_key(&PresetType::OpenAI), "Creative"],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| map_sqlite_error("read rev1", e))
            })
            .unwrap();
        assert_eq!(rev1, 1);
        assert_eq!(sha1.len(), 64);

        // Overwrite v2: bumps revision to 2 and updates sha256.
        repo.save_preset(
            "Creative",
            &PresetType::OpenAI,
            doc(r#"{"temperature":1.1,"top_p":0.9}"#),
        )
        .await
        .expect("save v2");

        let (rev2, sha2): (i64, String) = library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT revision, sha256 FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![preset_type_db_key(&PresetType::OpenAI), "Creative"],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| map_sqlite_error("read rev2", e))
            })
            .unwrap();
        assert_eq!(rev2, 2);
        assert_ne!(sha1, sha2);

        // Delete removes preset; second delete fails with NotFound.
        repo.delete_preset("Creative", &PresetType::OpenAI)
            .await
            .expect("delete preset");
        assert!(
            !repo
                .preset_exists("Creative", &PresetType::OpenAI)
                .await
                .unwrap()
        );
        let missing_err = repo
            .delete_preset("Creative", &PresetType::OpenAI)
            .await
            .expect_err("deleting missing preset must fail");
        assert!(matches!(missing_err, DomainError::NotFound(_)));
    }

    #[tokio::test]
    async fn isolates_presets_across_types_and_validates_names_fail_fast() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");
        let repo = SqlitePresetRepository::new(library);

        // Same logical name across distinct PresetTypes must never collide.
        repo.save_preset("Shared", &PresetType::OpenAI, doc(r#"{"kind":"openai"}"#))
            .await
            .unwrap();
        repo.save_preset(
            "Shared",
            &PresetType::Instruct,
            doc(r#"{"kind":"instruct"}"#),
        )
        .await
        .unwrap();
        repo.save_preset(
            "【明月青秋】",
            &PresetType::OpenAI,
            doc(r#"{"temperature":0.8}"#),
        )
        .await
        .unwrap();

        let openai = repo
            .get_preset("Shared", &PresetType::OpenAI)
            .await
            .unwrap()
            .unwrap();
        let instruct = repo
            .get_preset("Shared", &PresetType::Instruct)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            openai.get::<Value>(&["kind"]).unwrap(),
            Some(json!("openai"))
        );
        assert_eq!(
            instruct.get::<Value>(&["kind"]).unwrap(),
            Some(json!("instruct"))
        );

        let openai_names = repo.list_presets(&PresetType::OpenAI).await.unwrap();
        assert_eq!(openai_names.len(), 2);
        assert!(openai_names.contains(&"Shared".to_string()));
        assert!(openai_names.contains(&"【明月青秋】".to_string()));

        // Deleting OpenAI "Shared" leaves Instruct "Shared" intact.
        repo.delete_preset("Shared", &PresetType::OpenAI)
            .await
            .unwrap();
        assert!(
            repo.preset_exists("Shared", &PresetType::Instruct)
                .await
                .unwrap()
        );

        // Fail-fast name validation rejects empty, traversal, and control chars.
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "foo\0bar",
            "line\nbreak",
        ] {
            assert!(
                matches!(
                    repo.save_preset(bad, &PresetType::OpenAI, doc("{}")).await,
                    Err(DomainError::InvalidData(_))
                ),
                "expected InvalidData for preset name {bad:?}"
            );
            assert!(
                matches!(
                    repo.get_preset(bad, &PresetType::OpenAI).await,
                    Err(DomainError::InvalidData(_))
                ),
                "expected InvalidData on get_preset for {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn migrates_legacy_preset_files_idempotently_without_overwriting_sqlite_edits() {
        let temp = tempfile::tempdir().expect("tempdir");
        let user_dir = temp.path().join("default-user");
        let openai_dir = user_dir.join(PresetType::OpenAI.directory_name());
        let context_dir = user_dir.join(PresetType::Context.directory_name());
        tokio::fs::create_dir_all(&openai_dir).await.unwrap();
        tokio::fs::create_dir_all(&context_dir).await.unwrap();

        tokio::fs::write(
            openai_dir.join("【明月青秋】.json"),
            r#"{"name":"【明月青秋】","temperature":0.6}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(openai_dir.join("Broken.json"), "{not-valid-json")
            .await
            .unwrap();
        tokio::fs::write(
            context_dir.join("StoryContext.json"),
            r#"{"story_string":"{{description}}"}"#,
        )
        .await
        .unwrap();

        let library = SqliteLibrary::open(temp.path()).expect("open library");
        let repo = SqlitePresetRepository::new(library);

        // Pre-seed a newer SQLite edit for "StoryContext" to prove migration never clobbers SQLite.
        repo.save_preset(
            "StoryContext",
            &PresetType::Context,
            doc(r#"{"story_string":"SQLITE_WINS"}"#),
        )
        .await
        .unwrap();

        let first_imported = repo
            .migrate_legacy_preset_files(&user_dir)
            .await
            .expect("first migration");
        assert_eq!(
            first_imported, 1,
            "only new OpenAI preset should be inserted"
        );

        // Second migration is a strict no-op.
        let second_imported = repo
            .migrate_legacy_preset_files(&user_dir)
            .await
            .expect("second migration");
        assert_eq!(second_imported, 0);

        let migrated_openai = repo
            .get_preset("【明月青秋】", &PresetType::OpenAI)
            .await
            .unwrap()
            .expect("migrated OpenAI preset exists");
        assert_eq!(
            migrated_openai.get::<f64>(&["temperature"]).unwrap(),
            Some(0.6)
        );

        let preserved_context = repo
            .get_preset("StoryContext", &PresetType::Context)
            .await
            .unwrap()
            .expect("SQLite context preset preserved");
        assert_eq!(
            preserved_context
                .get::<String>(&["story_string"])
                .unwrap()
                .as_deref(),
            Some("SQLITE_WINS")
        );

        // Deleting a migrated preset must NOT resurrect from the leftover flat file on restart.
        repo.delete_preset("【明月青秋】", &PresetType::OpenAI)
            .await
            .unwrap();
        assert_eq!(
            repo.migrate_legacy_preset_files(&user_dir)
                .await
                .expect("post-delete migration check"),
            0
        );
        assert!(
            repo.get_preset("【明月青秋】", &PresetType::OpenAI)
                .await
                .unwrap()
                .is_none(),
            "deleted preset must stay deleted even when legacy flat file remains on disk"
        );
    }

    #[tokio::test]
    async fn resolves_bundled_default_presets_through_injected_asset_reader() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");
        let content_repo: Arc<dyn ContentRepository> = Arc::new(StubContentRepository {
            items: vec![
                ContentItem {
                    filename: "Default.json".to_string(),
                    content_type: ContentType::OpenAIPreset,
                },
                ContentItem {
                    filename: "Alpaca.json".to_string(),
                    content_type: ContentType::Instruct,
                },
            ],
        });
        let asset_reader: Arc<dyn DefaultPresetAssetReader> = Arc::new(|rel_path: &str| {
            assert_eq!(rel_path, "default/content/Default.json");
            JsonDocument::parse(br#"{"name":"Default","temperature":1.0}"#)
                .map_err(|e| DomainError::InvalidData(e.to_string()))
        });

        let repo = SqlitePresetRepository::with_defaults(library, content_repo, asset_reader);

        let found = repo
            .get_default_preset("Default", &PresetType::OpenAI)
            .await
            .unwrap()
            .expect("default OpenAI preset found");
        assert_eq!(found.get::<f64>(&["temperature"]).unwrap(), Some(1.0));

        // Mismatched type returns None without invoking asset reader.
        assert!(
            repo.get_default_preset("Default", &PresetType::Instruct)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            repo.get_default_preset("Missing", &PresetType::OpenAI)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn legacy_migration_aborts_without_marker_on_io_error_and_records_corrupt_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let user_dir = temp.path().join("default-user");
        let kobold_dir = user_dir.join(PresetType::Kobold.directory_name());
        tokio::fs::create_dir_all(&kobold_dir).await.unwrap();
        tokio::fs::write(
            kobold_dir.join("Classic.json"),
            r#"{"name":"Classic","temp":0.8}"#,
        )
        .await
        .unwrap();

        // Place a regular file where the OpenAI Settings directory belongs to trigger a
        // deterministic non-NotFound directory error across all platforms and privileges.
        let openai_path = user_dir.join(PresetType::OpenAI.directory_name());
        tokio::fs::write(&openai_path, b"not a directory")
            .await
            .unwrap();

        let library = SqliteLibrary::open(temp.path()).expect("open library");
        let repo = SqlitePresetRepository::new(Arc::clone(&library));

        let err = repo
            .migrate_legacy_preset_files(&user_dir)
            .await
            .expect_err("non-directory preset path must abort migration");
        assert!(matches!(err, DomainError::InternalError(_)));

        let marker: Option<String> = library
            .with_read(|conn| {
                query_optional(
                    conn,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_LEGACY_PRESETS_MIGRATED],
                    |row| row.get(0),
                    "check marker absent",
                )
            })
            .unwrap();
        assert_eq!(
            marker, None,
            "completion marker must NOT be recorded after migration I/O error"
        );
        assert!(
            repo.get_preset("Classic", &PresetType::Kobold)
                .await
                .unwrap()
                .is_none(),
            "aborted migration must not partially commit presets"
        );

        // Remove the blocker and create a valid OpenAI Settings directory containing both
        // valid presets and permanently corrupt JSON / invalid UTF-8 files.
        tokio::fs::remove_file(&openai_path).await.unwrap();
        tokio::fs::create_dir_all(&openai_path).await.unwrap();
        tokio::fs::write(
            openai_path.join("Recovered.json"),
            r#"{"name":"Recovered","temperature":0.95}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(openai_path.join("Corrupt.json"), "{broken-json")
            .await
            .unwrap();
        tokio::fs::write(openai_path.join("BadUtf8.json"), [0xffu8, 0xfe])
            .await
            .unwrap();

        let imported = repo
            .migrate_legacy_preset_files(&user_dir)
            .await
            .expect("retry migration after fixing blocker");
        assert_eq!(imported, 2);

        assert!(
            repo.get_preset("Classic", &PresetType::Kobold)
                .await
                .unwrap()
                .is_some()
        );
        let recovered = repo
            .get_preset("Recovered", &PresetType::OpenAI)
            .await
            .unwrap()
            .expect("recovered preset imported");
        assert_eq!(recovered.get::<f64>(&["temperature"]).unwrap(), Some(0.95));

        let (marker_after, skipped_raw): (Option<String>, Option<String>) = library
            .with_read(|conn| {
                let marker = query_optional(
                    conn,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_LEGACY_PRESETS_MIGRATED],
                    |row| row.get(0),
                    "read marker",
                )?;
                let skipped = query_optional(
                    conn,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_LEGACY_PRESETS_SKIPPED],
                    |row| row.get(0),
                    "read skipped diagnostics",
                )?;
                Ok((marker, skipped))
            })
            .unwrap();
        assert_eq!(marker_after.as_deref(), Some("1"));
        let skipped_entries: Vec<String> = serde_json::from_str(
            skipped_raw
                .as_deref()
                .expect("corrupt files must be recorded in schema_meta"),
        )
        .expect("skipped diagnostics must be a JSON string array");
        assert_eq!(skipped_entries.len(), 2, "{skipped_entries:?}");
        assert!(
            skipped_entries
                .iter()
                .any(|entry| entry.contains("Corrupt.json")),
            "{skipped_entries:?}"
        );
        assert!(
            skipped_entries
                .iter()
                .any(|entry| entry.contains("BadUtf8.json")),
            "{skipped_entries:?}"
        );
    }
}
