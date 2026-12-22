use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use rusqlite::params;
use serde_json::Value;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::preset::PresetType;
use tt_ports::repositories::content_repository::{ContentRepository, ContentType};
use tt_ports::repositories::preset_repository::PresetRepository;

use super::cleanup_verified_legacy_json_files;
use crate::preset_file_naming::load_named_preset_files_strict_io;
use crate::sillytavern_sorting::sort_strings_sillytavern_name;
use crate::sqlite::migration::sha256_hex;
use crate::sqlite::{
    PRESETS_REVISION_WATERMARK_KEY, SqliteLibrary, exec, map_sqlite_error,
    next_monotonic_revision_in_tx, now_epoch_ms, query_optional, query_vec,
    raise_revision_watermark_in_tx,
};

/// All active business preset types exposed to the application/UI.
pub const ALL_PRESET_TYPES: [PresetType; 2] = [PresetType::OpenAI, PresetType::Reasoning];

/// Storage/sync/archive descriptor for a preset bucket in the SQLite `presets` table.
///
/// Covers all 8 `ttsync-core 2.6.0` / legacy SillyTavern preset directories so SQLite sync
/// projection, archive export, and legacy flat-file migration continue to handle historical
/// Text Completion preset rows losslessly without coupling to the narrowed business [`PresetType`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SyncPresetBucket {
    /// Canonical `presets.preset_type` key stored in SQLite (matches `dir_name`).
    pub db_type: &'static str,
    /// Canonical directory name under `default-user/` and in `ttsync-core 2.6.0`.
    pub dir_name: &'static str,
    /// Historical `presets.preset_type` API-ID aliases that map to this canonical bucket
    /// (for deduplication on sync upsert/delete and lossless archive export).
    pub legacy_db_types: &'static [&'static str],
}

impl SyncPresetBucket {
    /// Returns all SQLite `presets.preset_type` keys (canonical first, then legacy aliases)
    /// that belong to this bucket.
    pub fn all_db_keys(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.db_type).chain(self.legacy_db_types.iter().copied())
    }

    /// Returns `true` if `raw` matches either the canonical `db_type` or any legacy alias.
    pub fn matches_db_type(&self, raw: &str) -> bool {
        self.db_type == raw || self.legacy_db_types.contains(&raw)
    }

    pub const fn extension(&self) -> &'static str {
        ".json"
    }
}

/// All 8 preset buckets required for `ttsync-core 2.6.0` protocol and legacy backup
/// compatibility (2 active Chat Completion / Reasoning buckets + 6 retired Text Completion
/// passthrough buckets).
pub const ALL_SYNC_PRESET_BUCKETS: &[SyncPresetBucket] = &[
    SyncPresetBucket {
        db_type: "OpenAI Settings",
        dir_name: "OpenAI Settings",
        legacy_db_types: &["openai"],
    },
    SyncPresetBucket {
        db_type: "reasoning",
        dir_name: "reasoning",
        legacy_db_types: &[],
    },
    SyncPresetBucket {
        db_type: "KoboldAI Settings",
        dir_name: "KoboldAI Settings",
        legacy_db_types: &["kobold", "koboldhorde"],
    },
    SyncPresetBucket {
        db_type: "NovelAI Settings",
        dir_name: "NovelAI Settings",
        legacy_db_types: &["novel"],
    },
    SyncPresetBucket {
        db_type: "TextGen Settings",
        dir_name: "TextGen Settings",
        legacy_db_types: &["textgenerationwebui"],
    },
    SyncPresetBucket {
        db_type: "instruct",
        dir_name: "instruct",
        legacy_db_types: &[],
    },
    SyncPresetBucket {
        db_type: "context",
        dir_name: "context",
        legacy_db_types: &[],
    },
    SyncPresetBucket {
        db_type: "sysprompt",
        dir_name: "sysprompt",
        legacy_db_types: &[],
    },
];

/// Resolves any canonical or legacy `presets.preset_type` database key to its [`SyncPresetBucket`].
pub fn sync_preset_bucket_from_db_type(raw: &str) -> Option<&'static SyncPresetBucket> {
    ALL_SYNC_PRESET_BUCKETS
        .iter()
        .find(|bucket| bucket.matches_db_type(raw))
}

/// Resolves a `default-user/<dir_name>/` sync/archive directory name to its [`SyncPresetBucket`].
pub fn sync_preset_bucket_from_dir_name(dir_name: &str) -> Option<&'static SyncPresetBucket> {
    ALL_SYNC_PRESET_BUCKETS
        .iter()
        .find(|bucket| bucket.dir_name == dir_name)
}

/// Canonical database key stored in `presets.preset_type`.
pub fn preset_type_db_key(preset_type: &PresetType) -> &'static str {
    preset_type.directory_name()
}

/// Maps a stored `presets.preset_type` database key back to its canonical [`PresetType`].
pub fn preset_type_from_db_key(key: &str) -> Option<PresetType> {
    ALL_PRESET_TYPES
        .iter()
        .find(|candidate| preset_type_db_key(candidate) == key)
        .cloned()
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
            super::recover_interrupted_legacy_json_claims(user_dir.to_path_buf()).await;
            return Ok(0);
        }

        let mut staged: Vec<(&'static str, String, String, String, PathBuf, u64, bool)> =
            Vec::new();
        let mut skipped_diagnostics: Vec<String> = Vec::new();
        let canon_user_dir = std::fs::canonicalize(user_dir).ok();

        for bucket in ALL_SYNC_PRESET_BUCKETS {
            let dir = user_dir.join(bucket.dir_name);
            let type_key = bucket.db_type;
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
                let byte_len = file.raw_content.len() as u64;
                let digest = sha256_hex(file.raw_content.as_bytes());
                let eligible_for_cleanup = canon_user_dir.as_deref().is_some_and(|cr| {
                    super::is_verified_contained_regular_file(user_dir, cr, &file.path)
                });
                staged.push((
                    type_key,
                    file.name,
                    file.raw_content,
                    digest,
                    file.path,
                    byte_len,
                    eligible_for_cleanup,
                ));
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
        let (imported, cleanup_candidates) = self
            .library
            .tx_async(move |tx| {
                let marker: Option<String> = query_optional(
                    tx,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_LEGACY_PRESETS_MIGRATED],
                    |row| row.get(0),
                    "Check legacy preset migration marker inside transaction",
                )?;
                if marker.as_deref() == Some("1") {
                    return Ok((0usize, Vec::new()));
                }

                let mut imported = 0usize;
                let mut cleanup_candidates: Vec<(PathBuf, u64, String)> = Vec::new();
                for (type_key, name, raw_json, digest, path, byte_len, eligible_for_cleanup) in
                    staged
                {
                    let existing_raw: Option<String> = query_optional(
                        tx,
                        "SELECT raw_json FROM presets WHERE preset_type = ?1 AND name = ?2 LIMIT 1",
                        params![type_key, &name],
                        |row| row.get(0),
                        "Check existing preset before legacy migration",
                    )?;
                    if let Some(existing_raw) = existing_raw {
                        if eligible_for_cleanup && existing_raw == raw_json {
                            cleanup_candidates.push((path, byte_len, digest));
                        }
                        continue;
                    }
                    let next_revision =
                        next_monotonic_revision_in_tx(tx, PRESETS_REVISION_WATERMARK_KEY, 0)?;
                    let affected = exec(
                        tx,
                        "INSERT INTO presets
                            (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![type_key, name, raw_json, &digest, next_revision, now],
                        "Import legacy preset into SQLite",
                    )?;
                    imported += affected;
                    if eligible_for_cleanup && affected > 0 {
                        cleanup_candidates.push((path, byte_len, digest));
                    }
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
                Ok((imported, cleanup_candidates))
            })
            .await?;

        cleanup_verified_legacy_json_files(user_dir.to_path_buf(), cleanup_candidates).await;
        Ok(imported)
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
        let inserted = library
            .tx_async(move |tx| {
                let existing: Option<i64> = query_optional(
                    tx,
                    "SELECT 1 FROM presets WHERE preset_type = ?1 AND name = ?2 LIMIT 1",
                    params![&type_key, &name],
                    |row| row.get(0),
                    "Check existing preset before seeding default",
                )?;
                if existing.is_some() {
                    return Ok(false);
                }
                let next_revision =
                    next_monotonic_revision_in_tx(tx, PRESETS_REVISION_WATERMARK_KEY, 0)?;
                let affected = exec(
                    tx,
                    "INSERT INTO presets
                        (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![type_key, name, raw_json, digest, next_revision, now],
                    "Seed default preset into SQLite",
                )?;
                Ok(affected > 0)
            })
            .await?;
        Ok(inserted)
    }

    fn map_content_type(content_type: &ContentType) -> Option<PresetType> {
        match content_type {
            ContentType::OpenAIPreset => Some(PresetType::OpenAI),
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
        preset: JsonDocument,
    ) -> Result<(), DomainError> {
        self.save_preset_with_revision(name, preset_type, preset, None)
            .await
            .map(|_| ())
    }

    async fn save_preset_with_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
        mut preset: JsonDocument,
        expected_revision: Option<i64>,
    ) -> Result<i64, DomainError> {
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
            .tx_async(move |tx| {
                let existing_revision: Option<i64> = query_optional(
                    tx,
                    "SELECT revision FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![&type_key, &name],
                    |row| row.get(0),
                    "Failed to read existing preset revision",
                )?;
                let current_revision = existing_revision.unwrap_or(0);
                if let Some(expected) = expected_revision
                    && expected != current_revision
                {
                    return Err(DomainError::Conflict(format!(
                        "Preset `{type_key}/{name}` revision conflict: expected revision {expected}, current revision {current_revision}"
                    )));
                }
                let next_revision = next_monotonic_revision_in_tx(
                    tx,
                    PRESETS_REVISION_WATERMARK_KEY,
                    current_revision,
                )?;
                tx.execute(
                    "INSERT INTO presets
                        (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(preset_type, name) DO UPDATE SET
                        raw_json = excluded.raw_json,
                        sha256 = excluded.sha256,
                        revision = excluded.revision,
                        updated_at_ms = excluded.updated_at_ms",
                    params![type_key, name, raw_json, digest, next_revision, now],
                )
                .map_err(|error| map_sqlite_error("Failed to save preset", error))?;
                Ok(next_revision)
            })
            .await
    }

    async fn delete_preset(&self, name: &str, preset_type: &PresetType) -> Result<(), DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        let type_key = preset_type_db_key(preset_type).to_owned();

        self.library
            .tx_async(move |tx| {
                let existing_revision: Option<i64> = query_optional(
                    tx,
                    "SELECT revision FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![&type_key, &name],
                    |row| row.get(0),
                    "Failed to read existing preset revision before delete",
                )?;
                let Some(existing_revision) = existing_revision else {
                    return Err(DomainError::NotFound(format!("Preset not found: {name}")));
                };
                raise_revision_watermark_in_tx(
                    tx,
                    PRESETS_REVISION_WATERMARK_KEY,
                    existing_revision,
                )?;
                let affected = exec(
                    tx,
                    "DELETE FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![type_key, &name],
                    "Failed to delete preset",
                )?;
                if affected == 0 {
                    return Err(DomainError::NotFound(format!("Preset not found: {name}")));
                }
                Ok(())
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
        self.get_preset_with_revision(name, preset_type)
            .await
            .map(|opt| opt.map(|(doc, _)| doc))
    }

    async fn get_preset_with_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<(JsonDocument, i64)>, DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        let type_key = preset_type_db_key(preset_type).to_owned();
        let lookup_name = name.clone();

        let row = self
            .library
            .read_async(move |conn| {
                query_optional(
                    conn,
                    "SELECT raw_json, revision FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![type_key, lookup_name],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                    "Failed to read preset",
                )
            })
            .await?;

        row.map(|(text, revision)| {
            let doc = JsonDocument::parse(text.as_bytes()).map_err(|error| {
                DomainError::InvalidData(format!("Invalid preset JSON for '{name}': {error}"))
            })?;
            Ok((doc, revision))
        })
        .transpose()
    }

    async fn get_preset_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<i64>, DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        let type_key = preset_type_db_key(preset_type).to_owned();

        self.library
            .read_async(move |conn| {
                query_optional(
                    conn,
                    "SELECT revision FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![type_key, name],
                    |row| row.get::<_, i64>(0),
                    "Failed to read preset revision",
                )
            })
            .await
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
            &PresetType::Reasoning,
            doc(r#"{"kind":"reasoning"}"#),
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
        let reasoning = repo
            .get_preset("Shared", &PresetType::Reasoning)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            openai.get::<Value>(&["kind"]).unwrap(),
            Some(json!("openai"))
        );
        assert_eq!(
            reasoning.get::<Value>(&["kind"]).unwrap(),
            Some(json!("reasoning"))
        );

        let openai_names = repo.list_presets(&PresetType::OpenAI).await.unwrap();
        assert_eq!(openai_names.len(), 2);
        assert!(openai_names.contains(&"Shared".to_string()));
        assert!(openai_names.contains(&"【明月青秋】".to_string()));

        // Deleting OpenAI "Shared" leaves Reasoning "Shared" intact.
        repo.delete_preset("Shared", &PresetType::OpenAI)
            .await
            .unwrap();
        assert!(
            repo.preset_exists("Shared", &PresetType::Reasoning)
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
        let reasoning_dir = user_dir.join(PresetType::Reasoning.directory_name());
        tokio::fs::create_dir_all(&openai_dir).await.unwrap();
        tokio::fs::create_dir_all(&reasoning_dir).await.unwrap();

        tokio::fs::write(
            openai_dir.join("【明月青秋】.json"),
            r#"{"name":"【明月青秋】","temperature":0.6}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(openai_dir.join("Broken.json"), "{not-valid-json")
            .await
            .unwrap();
        tokio::fs::write(openai_dir.join("notes.txt"), "keep non-json file")
            .await
            .unwrap();
        tokio::fs::write(
            reasoning_dir.join("DeepSeek.json"),
            r#"{"prefix":"<think>"}"#,
        )
        .await
        .unwrap();

        let library = SqliteLibrary::open(temp.path()).expect("open library");
        let repo = SqlitePresetRepository::new(library);

        // Pre-seed a newer SQLite edit for "DeepSeek" to prove migration never clobbers SQLite.
        repo.save_preset(
            "DeepSeek",
            &PresetType::Reasoning,
            doc(r#"{"prefix":"SQLITE_WINS"}"#),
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
        // Post-commit cleanup removes verified-migrated file while keeping corrupt, non-JSON,
        // and divergent (SQLite-edited) legacy files untouched.
        assert!(
            !openai_dir.join("【明月青秋】.json").exists(),
            "verified migrated legacy preset file should be removed post-commit"
        );
        assert!(
            openai_dir.join("Broken.json").exists(),
            "corrupt legacy preset file must remain untouched"
        );
        assert!(
            openai_dir.join("notes.txt").exists(),
            "non-JSON file must remain untouched"
        );
        assert!(
            reasoning_dir.join("DeepSeek.json").exists(),
            "legacy file with content divergent from SQLite edit must remain untouched"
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

        let preserved_reasoning = repo
            .get_preset("DeepSeek", &PresetType::Reasoning)
            .await
            .unwrap()
            .expect("SQLite reasoning preset preserved");
        assert_eq!(
            preserved_reasoning
                .get::<String>(&["prefix"])
                .unwrap()
                .as_deref(),
            Some("SQLITE_WINS")
        );

        // Deleting a migrated preset must NOT resurrect even if a legacy flat file reappears on disk.
        repo.delete_preset("【明月青秋】", &PresetType::OpenAI)
            .await
            .unwrap();
        tokio::fs::write(
            openai_dir.join("【明月青秋】.json"),
            r#"{"name":"【明月青秋】","temperature":0.6}"#,
        )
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
                    filename: "DeepSeek.json".to_string(),
                    content_type: ContentType::Reasoning,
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
            repo.get_default_preset("Default", &PresetType::Reasoning)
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
        let openai_dir = user_dir.join(PresetType::OpenAI.directory_name());
        tokio::fs::create_dir_all(&openai_dir).await.unwrap();
        tokio::fs::write(
            openai_dir.join("Classic.json"),
            r#"{"name":"Classic","temperature":0.8}"#,
        )
        .await
        .unwrap();

        // Place a regular file where the reasoning directory belongs to trigger a
        // deterministic non-NotFound directory error across all platforms and privileges.
        let reasoning_path = user_dir.join(PresetType::Reasoning.directory_name());
        tokio::fs::write(&reasoning_path, b"not a directory")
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
            repo.get_preset("Classic", &PresetType::OpenAI)
                .await
                .unwrap()
                .is_none(),
            "aborted migration must not partially commit presets"
        );
        assert!(
            openai_dir.join("Classic.json").exists(),
            "aborted migration must not remove legacy files"
        );

        // Remove the blocker and create a valid reasoning directory containing both
        // valid presets and permanently corrupt JSON / invalid UTF-8 files.
        tokio::fs::remove_file(&reasoning_path).await.unwrap();
        tokio::fs::create_dir_all(&reasoning_path).await.unwrap();
        tokio::fs::write(
            reasoning_path.join("Recovered.json"),
            r#"{"name":"Recovered","prefix":"<think>"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(reasoning_path.join("Corrupt.json"), "{broken-json")
            .await
            .unwrap();
        tokio::fs::write(reasoning_path.join("BadUtf8.json"), [0xffu8, 0xfe])
            .await
            .unwrap();

        let imported = repo
            .migrate_legacy_preset_files(&user_dir)
            .await
            .expect("retry migration after fixing blocker");
        assert_eq!(imported, 2);
        assert!(
            !openai_dir.join("Classic.json").exists(),
            "verified migrated Classic.json should be cleaned up post-commit"
        );
        assert!(
            !reasoning_path.join("Recovered.json").exists(),
            "verified migrated Recovered.json should be cleaned up post-commit"
        );
        assert!(
            reasoning_path.join("Corrupt.json").exists(),
            "corrupt JSON file must remain untouched"
        );
        assert!(
            reasoning_path.join("BadUtf8.json").exists(),
            "invalid UTF-8 file must remain untouched"
        );

        assert!(
            repo.get_preset("Classic", &PresetType::OpenAI)
                .await
                .unwrap()
                .is_some()
        );
        let recovered = repo
            .get_preset("Recovered", &PresetType::Reasoning)
            .await
            .unwrap()
            .expect("recovered preset imported");
        assert_eq!(
            recovered.get::<String>(&["prefix"]).unwrap().as_deref(),
            Some("<think>")
        );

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

    #[tokio::test]
    async fn optimistic_locking_increments_and_rejects_stale_preset_writes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");
        let repo = SqlitePresetRepository::new(library);

        // Creating with non-zero expected_revision fails fast without creating a row.
        let err = repo
            .save_preset_with_revision(
                "Guarded",
                &PresetType::OpenAI,
                doc(r#"{"temperature":0.5}"#),
                Some(2),
            )
            .await
            .expect_err("non-zero expected_revision on missing preset must fail");
        assert!(matches!(err, DomainError::Conflict(_)));
        assert_eq!(
            repo.get_preset_revision("Guarded", &PresetType::OpenAI)
                .await
                .unwrap(),
            None
        );

        // Creating with expected_revision = Some(0) succeeds at revision 1.
        let rev1 = repo
            .save_preset_with_revision(
                "Guarded",
                &PresetType::OpenAI,
                doc(r#"{"temperature":0.7}"#),
                Some(0),
            )
            .await
            .expect("create with expected_revision=0");
        assert_eq!(rev1, 1);

        let (loaded, loaded_rev) = repo
            .get_preset_with_revision("Guarded", &PresetType::OpenAI)
            .await
            .unwrap()
            .expect("preset exists");
        assert_eq!(loaded_rev, 1);
        assert_eq!(loaded.get::<f64>(&["temperature"]).unwrap(), Some(0.7));

        // Matching expected_revision = Some(1) advances to revision 2.
        let rev2 = repo
            .save_preset_with_revision(
                "Guarded",
                &PresetType::OpenAI,
                doc(r#"{"temperature":1.2}"#),
                Some(1),
            )
            .await
            .expect("update with matching revision");
        assert_eq!(rev2, 2);

        // Stale expected_revision = Some(1) fails with Conflict and leaves revision 2 intact.
        let conflict = repo
            .save_preset_with_revision(
                "Guarded",
                &PresetType::OpenAI,
                doc(r#"{"temperature":9.9}"#),
                Some(1),
            )
            .await
            .expect_err("stale revision must fail with Conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));

        let (after_conflict, rev_after) = repo
            .get_preset_with_revision("Guarded", &PresetType::OpenAI)
            .await
            .unwrap()
            .expect("preset preserved");
        assert_eq!(rev_after, 2);
        assert_eq!(
            after_conflict.get::<f64>(&["temperature"]).unwrap(),
            Some(1.2)
        );

        // Legacy callers passing None remain backward compatible.
        let rev3 = repo
            .save_preset_with_revision(
                "Guarded",
                &PresetType::OpenAI,
                doc(r#"{"temperature":0.85}"#),
                None,
            )
            .await
            .expect("unconditional save with None");
        assert_eq!(rev3, 3);
    }

    #[tokio::test]
    async fn delete_and_recreate_preset_monotonic_revision_blocks_stale_aba_writes() {
        // R3-04: Deleting a preset and recreating it with the same name must allocate a strictly
        // greater revision (> deleted revision) so stale windows holding the pre-delete revision
        // cannot pass CAS on the recreated preset.
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");
        let repo = SqlitePresetRepository::new(Arc::clone(&library));

        let rev1 = repo
            .save_preset_with_revision(
                "AbaPreset",
                &PresetType::OpenAI,
                doc(r#"{"temperature":0.7,"marker":"original-v1"}"#),
                Some(0),
            )
            .await
            .expect("create original preset");
        assert_eq!(rev1, 1);

        repo.delete_preset("AbaPreset", &PresetType::OpenAI)
            .await
            .expect("delete preset");

        let recreated_rev = repo
            .save_preset_with_revision(
                "AbaPreset",
                &PresetType::OpenAI,
                doc(r#"{"temperature":1.15,"marker":"recreated-v2"}"#),
                Some(0),
            )
            .await
            .expect("recreate preset with expected_revision=0");
        assert!(
            recreated_rev > rev1,
            "recreated preset must receive strictly higher revision than {rev1}, got {recreated_rev}"
        );

        // Stale window holding rev1 from before deletion must be rejected with Conflict (409).
        let aba_err = repo
            .save_preset_with_revision(
                "AbaPreset",
                &PresetType::OpenAI,
                doc(r#"{"temperature":0.1,"marker":"stale-aba-clobber"}"#),
                Some(rev1),
            )
            .await
            .expect_err("stale pre-delete revision must fail with Conflict");
        assert!(matches!(aba_err, DomainError::Conflict(_)));

        let (stored_doc, stored_rev) = repo
            .get_preset_with_revision("AbaPreset", &PresetType::OpenAI)
            .await
            .unwrap()
            .expect("recreated preset remains intact");
        assert_eq!(stored_rev, recreated_rev);
        assert_eq!(
            stored_doc.get::<String>(&["marker"]).unwrap().as_deref(),
            Some("recreated-v2")
        );

        // Upgraded-DB edge case: pre-watermark row at revision 4 deleted without watermark must
        // raise watermark so recreation gets revision > 4 and blocks stale expected_revision=4.
        library
            .with_tx(|tx| {
                tx.execute(
                    "DELETE FROM schema_meta WHERE key = ?1",
                    [PRESETS_REVISION_WATERMARK_KEY],
                )
                .map_err(|e| map_sqlite_error("clear preset watermark", e))?;
                tx.execute(
                    "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES (?1, 'LegacyRev4', '{\"name\":\"LegacyRev4\"}', 'deadbeef', 4, 100)",
                    [preset_type_db_key(&PresetType::OpenAI)],
                )
                .map_err(|e| map_sqlite_error("seed pre-watermark preset", e))?;
                Ok(())
            })
            .unwrap();
        repo.delete_preset("LegacyRev4", &PresetType::OpenAI)
            .await
            .expect("delete pre-watermark rev4 preset");
        let rev_after_legacy = repo
            .save_preset_with_revision(
                "LegacyRev4",
                &PresetType::OpenAI,
                doc(r#"{"marker":"recreated-legacy"}"#),
                Some(0),
            )
            .await
            .expect("recreate LegacyRev4");
        assert!(
            rev_after_legacy > 4,
            "recreated pre-watermark preset must exceed deleted rev 4, got {rev_after_legacy}"
        );
        assert!(matches!(
            repo.save_preset_with_revision(
                "LegacyRev4",
                &PresetType::OpenAI,
                doc(r#"{"marker":"stale-4"}"#),
                Some(4),
            )
            .await,
            Err(DomainError::Conflict(_))
        ));
    }
}
