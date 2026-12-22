use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;

use crate::SqliteWorldInfoRepository;
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
use tt_adapter_storage_core::{
    SqlitePresetRepository, SqliteQuickReplyRepository, SqliteSettingsRepository,
    SqliteThemeRepository,
};
use tt_domain::errors::DomainError;
use tt_domain::models::preset::PresetType;
use tt_ports::bundled_resources::{BundledResources, read_resource_json, read_resource_text};
use tt_ports::repositories::content_repository::{
    ContentItem, ContentRepository, ContentScope, ContentType,
};

const META_DEFAULT_SQLITE_ASSETS_BACKFILLED_V1: &str = "default_sqlite_assets_backfilled_v1";

#[derive(Clone, Copy)]
enum SqliteSeedSource {
    Bundled,
    ExistingFlatFileOnly,
}

/// Content index item from JSON
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContentIndexItem {
    filename: String,
    #[serde(rename = "type")]
    content_type: String,
}

/// File Content Repository implementation
pub struct FileContentRepository {
    resources: Arc<dyn BundledResources>,
    data_root: PathBuf,
    user_content_dir: PathBuf,
    sqlite_library: Option<Arc<SqliteLibrary>>,
}

impl FileContentRepository {
    /// Create a new FileContentRepository
    ///
    /// # Arguments
    ///
    /// * `resources` - Bundled resources holding the default content
    /// * `data_root` - Path to the global data root
    /// * `user_content_dir` - Path to the user content directory (e.g., data/default-user)
    ///   This should be the complete path to the user directory, not just the parent directory.
    pub fn new(
        resources: Arc<dyn BundledResources>,
        data_root: PathBuf,
        user_content_dir: PathBuf,
    ) -> Self {
        Self {
            resources,
            data_root,
            user_content_dir,
            sqlite_library: None,
        }
    }

    /// Seeds bundled SQLite-authoritative assets (`presets`, `themes`, `quick_replies`,
    /// `moving_ui_presets`, `world_books`) directly into the SQLite library instead of
    /// writing duplicate flat JSON files under `default-user/`.
    pub fn with_sqlite_presets(mut self, sqlite_library: Arc<SqliteLibrary>) -> Self {
        self.sqlite_library = Some(sqlite_library);
        self
    }

    fn preset_type_for_content(content_type: &ContentType) -> Option<PresetType> {
        match content_type {
            ContentType::OpenAIPreset => Some(PresetType::OpenAI),
            ContentType::Reasoning => Some(PresetType::Reasoning),
            _ => None,
        }
    }

    /// Convert content type string to enum.
    /// Retired Text Completion content types return `Ok(None)` so upgrades with stale index
    /// entries log a warning and skip cleanly instead of aborting startup.
    fn content_type_from_string(
        &self,
        content_type: &str,
    ) -> Result<Option<ContentType>, DomainError> {
        match content_type {
            "settings" => Ok(Some(ContentType::Settings)),
            "character" => Ok(Some(ContentType::Character)),
            "sprites" => Ok(Some(ContentType::Sprites)),
            "background" => Ok(Some(ContentType::Background)),
            "world" => Ok(Some(ContentType::World)),
            "avatar" => Ok(Some(ContentType::Avatar)),
            "theme" => Ok(Some(ContentType::Theme)),
            "workflow" => Ok(Some(ContentType::Workflow)),
            "openai_preset" => Ok(Some(ContentType::OpenAIPreset)),
            "moving_ui" => Ok(Some(ContentType::MovingUI)),
            "quick_replies" => Ok(Some(ContentType::QuickReplies)),
            "reasoning" => Ok(Some(ContentType::Reasoning)),
            "error_page" => Ok(Some(ContentType::ErrorPage)),
            "stylesheet" => Ok(Some(ContentType::Stylesheet)),
            "kobold_preset" | "novel_preset" | "textgen_preset" | "instruct" | "context"
            | "sysprompt" => Ok(None),
            _ => Err(DomainError::InvalidData(format!(
                "Unknown default content type: {}",
                content_type
            ))),
        }
    }

    /// Get the target directory for a content type
    fn get_target_directory(&self, content_type: &ContentType, user_dir: &Path) -> PathBuf {
        match content_type {
            ContentType::Settings => user_dir.to_path_buf(),
            ContentType::Character => user_dir.join("characters"),
            ContentType::Sprites => user_dir.join("characters"),
            ContentType::Background => user_dir.join("backgrounds"),
            ContentType::World => user_dir.join("worlds"),
            ContentType::Avatar => user_dir.join("User Avatars"),
            ContentType::Theme => user_dir.join("themes"),
            ContentType::Workflow => user_dir.join("user").join("workflows"),
            ContentType::OpenAIPreset => user_dir.join("OpenAI Settings"),
            ContentType::MovingUI => user_dir.join("movingUI"),
            ContentType::QuickReplies => user_dir.join("QuickReplies"),
            ContentType::Reasoning => user_dir.join("reasoning"),
            ContentType::ErrorPage => self.data_root.join("_errors"),
            ContentType::Stylesheet => self.data_root.join("_css"),
        }
    }

    fn is_directory_entry(path: &str) -> bool {
        Path::new(path).extension().is_none()
    }

    fn expand_resource_entries(&self, filename: &str) -> Result<Vec<String>, DomainError> {
        if !Self::is_directory_entry(filename) {
            return Ok(vec![filename.to_string()]);
        }

        let entries = self.resources.list_default_files_under("content", filename);
        if entries.is_empty() {
            return Err(DomainError::NotFound(format!(
                "Resource directory is empty or missing: {}",
                filename
            )));
        }

        Ok(entries)
    }

    fn build_destination_path(
        &self,
        item: &ContentItem,
        resource_entry: &str,
        target_dir: &Path,
    ) -> Result<PathBuf, DomainError> {
        if Self::is_directory_entry(&item.filename) {
            let dir_name = Path::new(&item.filename).file_name().ok_or_else(|| {
                DomainError::InvalidData(format!("Invalid directory entry: {}", item.filename))
            })?;

            let prefix = format!("{}/", item.filename.trim_matches('/').replace('\\', "/"));
            let relative_entry = resource_entry
                .strip_prefix(&prefix)
                .unwrap_or(resource_entry);

            return Ok(target_dir.join(dir_name).join(relative_entry));
        }

        let base_filename = Path::new(&item.filename).file_name().ok_or_else(|| {
            DomainError::InvalidData(format!("Invalid filename: {}", item.filename))
        })?;

        Ok(target_dir.join(base_filename))
    }

    fn content_log_path(&self, scope: ContentScope, user_dir: &Path) -> PathBuf {
        match scope {
            ContentScope::User => user_dir.join("content.log"),
            ContentScope::Global => self.data_root.join("content.log"),
        }
    }

    async fn read_content_log(path: &Path) -> Result<(Vec<String>, bool), DomainError> {
        match fs::read_to_string(path).await {
            Ok(text) => Ok((
                text.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
                true,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), false)),
            Err(error) => {
                tracing::error!("Failed to read content log {:?}: {}", path, error);
                Err(DomainError::InternalError(format!(
                    "Failed to read content log: {}",
                    error
                )))
            }
        }
    }

    async fn write_content_log(path: &Path, entries: &[String]) -> Result<(), DomainError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await.map_err(|error| {
                tracing::error!(
                    "Failed to create content log directory {:?}: {}",
                    parent,
                    error
                );
                DomainError::InternalError(format!(
                    "Failed to create content log directory: {}",
                    error
                ))
            })?;
        }

        fs::write(path, entries.join("\n")).await.map_err(|error| {
            tracing::error!("Failed to write content log {:?}: {}", path, error);
            DomainError::InternalError(format!("Failed to write content log: {}", error))
        })
    }

    async fn seed_sqlite_item(
        &self,
        sqlite_library: &Arc<SqliteLibrary>,
        item: &ContentItem,
        resource_entries: &[String],
        user_dir: &Path,
        source: SqliteSeedSource,
    ) -> Result<bool, DomainError> {
        let is_sqlite_backed = Self::preset_type_for_content(&item.content_type).is_some()
            || matches!(
                item.content_type,
                ContentType::Theme
                    | ContentType::QuickReplies
                    | ContentType::MovingUI
                    | ContentType::World
            );
        if !is_sqlite_backed {
            return Ok(false);
        }

        let target_dir = self.get_target_directory(&item.content_type, user_dir);
        for resource_entry in resource_entries {
            let path = Path::new(resource_entry);
            if !path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let raw_json = match source {
                SqliteSeedSource::Bundled => {
                    let resource_path = format!("default/content/{}", resource_entry);
                    read_resource_text(self.resources.as_ref(), &resource_path)?
                }
                SqliteSeedSource::ExistingFlatFileOnly => {
                    let flat_path =
                        self.build_destination_path(item, resource_entry, &target_dir)?;
                    match fs::read_to_string(&flat_path).await {
                        Ok(text) => text,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(err) => {
                            return Err(DomainError::InternalError(format!(
                                "Failed to read orphaned default flat file {:?}: {}",
                                flat_path, err
                            )));
                        }
                    }
                }
            };

            if let Some(preset_type) = Self::preset_type_for_content(&item.content_type) {
                SqlitePresetRepository::seed_preset_if_absent_in_library(
                    sqlite_library,
                    &preset_type,
                    stem,
                    &raw_json,
                )
                .await?;
            } else {
                match item.content_type {
                    ContentType::Theme => {
                        SqliteThemeRepository::seed_theme_if_absent_in_library(
                            sqlite_library,
                            &raw_json,
                        )
                        .await?;
                    }
                    ContentType::QuickReplies => {
                        SqliteQuickReplyRepository::seed_quick_reply_if_absent_in_library(
                            sqlite_library,
                            &raw_json,
                        )
                        .await?;
                    }
                    ContentType::MovingUI => {
                        SqliteSettingsRepository::seed_moving_ui_preset_if_absent_in_library(
                            sqlite_library,
                            stem,
                            &raw_json,
                        )
                        .await?;
                    }
                    ContentType::World => {
                        SqliteWorldInfoRepository::seed_world_if_absent_in_library(
                            sqlite_library,
                            stem,
                            raw_json.as_bytes(),
                        )
                        .await?;
                    }
                    _ => {}
                }
            }
        }
        Ok(true)
    }

    async fn backfill_missing_default_sqlite_assets_once(
        &self,
        sqlite_library: &Arc<SqliteLibrary>,
        content_items: &[ContentItem],
        user_dir: &Path,
    ) -> Result<(), DomainError> {
        let (already_done, themes_empty, qr_empty, moving_ui_empty, worlds_empty) = sqlite_library
            .read_async(|conn| {
                let marker: Option<String> = conn
                    .query_row(
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        params![META_DEFAULT_SQLITE_ASSETS_BACKFILLED_V1],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| {
                        map_sqlite_error("Check default SQLite asset backfill marker", e)
                    })?;
                if marker.as_deref() == Some("1") {
                    return Ok((true, false, false, false, false));
                }
                let count = |sql: &str| -> Result<i64, DomainError> {
                    conn.query_row(sql, [], |row| row.get(0))
                        .map_err(|e| map_sqlite_error("Count SQLite default assets", e))
                };
                Ok((
                    false,
                    count("SELECT COUNT(*) FROM themes")? == 0,
                    count("SELECT COUNT(*) FROM quick_replies")? == 0,
                    count("SELECT COUNT(*) FROM moving_ui_presets")? == 0,
                    count("SELECT COUNT(*) FROM world_books")? == 0,
                ))
            })
            .await?;

        if already_done {
            return Ok(());
        }

        for item in content_items {
            let needs_backfill = match item.content_type {
                ContentType::Theme => themes_empty,
                ContentType::QuickReplies => qr_empty,
                ContentType::MovingUI => moving_ui_empty,
                ContentType::World => worlds_empty,
                _ => false,
            };
            if !needs_backfill {
                continue;
            }
            let resource_entries = self.expand_resource_entries(&item.filename)?;
            let _ = self
                .seed_sqlite_item(
                    sqlite_library,
                    item,
                    &resource_entries,
                    user_dir,
                    SqliteSeedSource::ExistingFlatFileOnly,
                )
                .await?;
        }

        sqlite_library
            .tx_async(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, '1')",
                    params![META_DEFAULT_SQLITE_ASSETS_BACKFILLED_V1],
                )
                .map_err(|e| map_sqlite_error("Record default SQLite asset backfill marker", e))?;
                Ok(())
            })
            .await
    }

    async fn seed_content_scope(
        &self,
        scope: ContentScope,
        content_items: &[ContentItem],
        user_dir: &Path,
    ) -> Result<(), DomainError> {
        let scoped_items = content_items
            .iter()
            .filter(|item| item.content_type.scope() == scope)
            .collect::<Vec<_>>();

        if scoped_items.is_empty() {
            return Ok(());
        }

        let log_path = self.content_log_path(scope, user_dir);
        let (mut content_log, log_existed) = Self::read_content_log(&log_path).await?;
        let mut seen: HashSet<String> = content_log.iter().cloned().collect();
        let mut changed = false;

        for item in scoped_items {
            if seen.contains(&item.filename) {
                tracing::debug!("Skipping content item {}, already in log", item.filename);
                continue;
            }

            let resource_entries = self.expand_resource_entries(&item.filename)?;

            let seeded_sqlite = if let Some(sqlite_library) = self.sqlite_library.as_ref() {
                self.seed_sqlite_item(
                    sqlite_library,
                    item,
                    &resource_entries,
                    user_dir,
                    SqliteSeedSource::Bundled,
                )
                .await?
            } else {
                false
            };

            if !seeded_sqlite {
                let target_dir = self.get_target_directory(&item.content_type, user_dir);
                fs::create_dir_all(&target_dir).await.map_err(|error| {
                    tracing::error!(
                        "Failed to create target directory {:?}: {}",
                        target_dir,
                        error
                    );
                    DomainError::InternalError(format!(
                        "Failed to create target directory: {}",
                        error
                    ))
                })?;

                for resource_entry in resource_entries {
                    let resource_path = format!("default/content/{}", resource_entry);
                    let dest_path =
                        self.build_destination_path(item, &resource_entry, &target_dir)?;

                    if dest_path.exists() {
                        tracing::debug!("Skipping copy, file already exists: {:?}", dest_path);
                        continue;
                    }

                    tracing::debug!("Copying {} to {:?}", resource_path, dest_path);
                    copy_resource_to_file(self.resources.as_ref(), &resource_path, &dest_path)
                        .await?;
                }
            }

            seen.insert(item.filename.clone());
            content_log.push(item.filename.clone());
            changed = true;
        }

        if changed || !log_existed {
            Self::write_content_log(&log_path, &content_log).await
        } else {
            Ok(())
        }
    }
}

async fn copy_resource_to_file(
    resources: &dyn BundledResources,
    resource_relative_path: &str,
    destination: &Path,
) -> Result<(), DomainError> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).await.map_err(|error| {
            tracing::error!(
                "Failed to create destination directory {:?}: {}",
                parent,
                error
            );
            DomainError::InternalError(format!("Failed to create directory: {}", error))
        })?;
    }

    let bytes = resources.read_bytes(resource_relative_path)?;
    fs::write(destination, bytes).await.map_err(|error| {
        tracing::error!(
            "Failed to write copied resource {:?} to {:?}: {}",
            resource_relative_path,
            destination,
            error
        );
        DomainError::InternalError(format!("Failed to write resource file: {}", error))
    })
}

#[async_trait]
impl ContentRepository for FileContentRepository {
    async fn copy_default_content_to_user(&self, user_handle: &str) -> Result<(), DomainError> {
        tracing::info!("Synchronizing default content for user: {}", user_handle);

        let content_items = self.get_content_index().await?;
        let user_dir = self.user_content_dir.clone();

        fs::create_dir_all(&user_dir).await.map_err(|e| {
            tracing::error!("Failed to create user directory {:?}: {}", user_dir, e);
            DomainError::InternalError(format!("Failed to create user directory: {}", e))
        })?;

        self.seed_content_scope(ContentScope::Global, &content_items, &user_dir)
            .await?;
        self.seed_content_scope(ContentScope::User, &content_items, &user_dir)
            .await?;

        if let Some(sqlite_library) = self.sqlite_library.as_ref() {
            self.backfill_missing_default_sqlite_assets_once(
                sqlite_library,
                &content_items,
                &user_dir,
            )
            .await?;
        }

        tracing::info!("Default content synchronized successfully");
        Ok(())
    }

    async fn get_content_index(&self) -> Result<Vec<ContentItem>, DomainError> {
        let index_items: Vec<ContentIndexItem> =
            read_resource_json(self.resources.as_ref(), "default/content/index.json")?;

        // Convert to domain model, skipping retired Text Completion types cleanly.
        let mut content_items = Vec::with_capacity(index_items.len());
        for item in index_items {
            match self.content_type_from_string(&item.content_type)? {
                Some(content_type) => content_items.push(ContentItem {
                    filename: item.filename,
                    content_type,
                }),
                None => {
                    tracing::warn!(
                        filename = %item.filename,
                        content_type = %item.content_type,
                        "Skipping retired default content index entry"
                    );
                }
            }
        }

        Ok(content_items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tempfile::TempDir;
    use tt_adapter_storage_core::commit_stage::PageGeneration;
    use tt_adapter_storage_core::{ALL_SYNC_PRESET_BUCKETS, SqliteSettingsRepository};
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::settings::TauriTavernSettings;
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::quick_reply_repository::QuickReplyRepository;
    use tt_ports::repositories::settings_repository::SettingsRepository;
    use tt_ports::repositories::theme_repository::ThemeRepository;
    use tt_ports::repositories::world_info_repository::WorldInfoRepository;

    struct RepoBundledResources {
        repo_root: PathBuf,
    }

    impl RepoBundledResources {
        fn new() -> Self {
            let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../..")
                .canonicalize()
                .expect("resolve repository root");
            Self { repo_root }
        }
    }

    impl BundledResources for RepoBundledResources {
        fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>, DomainError> {
            let path = self.repo_root.join(relative_path);
            std::fs::read(&path).map_err(|err| {
                DomainError::NotFound(format!("Resource not found {:?}: {}", path, err))
            })
        }

        fn list_default_files_under(&self, root: &str, prefix: &str) -> Vec<String> {
            fn collect(root: &Path, current: &Path, out: &mut Vec<String>) {
                let Ok(entries) = std::fs::read_dir(current) else {
                    return;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Ok(file_type) = entry.file_type() else {
                        continue;
                    };
                    if file_type.is_dir() {
                        collect(root, &path, out);
                    } else if file_type.is_file()
                        && let Ok(rel) = path.strip_prefix(root)
                    {
                        out.push(rel.to_string_lossy().replace('\\', "/"));
                    }
                }
            }

            let base = self.repo_root.join("default").join(root);
            let mut files = Vec::new();
            collect(&base, &base, &mut files);
            files.sort();

            let normalized_prefix = prefix.trim_matches('/').replace('\\', "/");
            if normalized_prefix.is_empty() {
                return files;
            }

            let query = format!("{normalized_prefix}/");
            files
                .into_iter()
                .filter(|path| path.starts_with(&query))
                .collect()
        }
    }

    fn build_settings_repo(
        library: Arc<SqliteLibrary>,
        user_dir: PathBuf,
    ) -> SqliteSettingsRepository {
        SqliteSettingsRepository::new(
            library,
            user_dir,
            JsonDocument::parse(b"{}").expect("valid empty settings"),
            TauriTavernSettings::default(),
            Arc::new(PageGeneration::default()),
            1024 * 1024,
        )
    }

    #[tokio::test]
    async fn fresh_install_seeds_default_themes_quick_replies_and_worlds_into_sqlite() {
        let tmp = TempDir::new().expect("create tempdir");
        let data_root = tmp.path().to_path_buf();
        let user_dir = data_root.join("default-user");
        let library = Arc::new(SqliteLibrary::open(&data_root).expect("open sqlite library"));
        let resources: Arc<dyn BundledResources> = Arc::new(RepoBundledResources::new());
        let repo = FileContentRepository::new(resources, data_root.clone(), user_dir.clone())
            .with_sqlite_presets(Arc::clone(&library));

        repo.copy_default_content_to_user("default-user")
            .await
            .expect("seed fresh install defaults");

        let settings = build_settings_repo(Arc::clone(&library), user_dir.clone());
        let themes = settings.get_themes().await.expect("list themes");
        let theme_names: BTreeSet<String> = themes
            .iter()
            .filter_map(|raw| {
                serde_json::from_str::<serde_json::Value>(raw.get())
                    .ok()
                    .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_owned))
            })
            .collect();
        for expected in [
            "Azure",
            "Cappuccino",
            "Celestial Macaron",
            "Dark Lite",
            "Dark V 1.0",
        ] {
            assert!(
                theme_names.contains(expected),
                "expected bundled theme '{expected}' in SQLite, got {theme_names:?}"
            );
        }

        let quick_replies = settings
            .get_quick_reply_presets()
            .await
            .expect("list quick replies");
        assert_eq!(quick_replies.len(), 1);
        let qr_val: serde_json::Value =
            serde_json::from_str(quick_replies[0].get()).expect("parse quick reply json");
        assert_eq!(qr_val.get("name").and_then(|v| v.as_str()), Some("Default"));

        let moving_ui_presets = settings
            .get_moving_ui_presets()
            .await
            .expect("list movingUI presets");
        assert_eq!(moving_ui_presets.len(), 1);
        let moving_ui_val: serde_json::Value =
            serde_json::from_str(moving_ui_presets[0].get()).expect("parse movingUI json");
        assert_eq!(
            moving_ui_val.get("name").and_then(|v| v.as_str()),
            Some("Default")
        );

        let worlds = settings.get_world_names().await.expect("list worlds");
        assert_eq!(worlds, vec!["Eldoria".to_string()]);
        let entry_count: i64 = library
            .read_async(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM world_entries WHERE book_name = 'Eldoria'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| map_sqlite_error("count Eldoria entries", e))
            })
            .await
            .expect("count Eldoria entries");
        assert!(entry_count > 0, "expected seeded Eldoria world entries");

        assert!(
            !user_dir.join("themes").exists(),
            "fresh install should not create duplicate flat themes directory"
        );
        assert!(
            !user_dir.join("QuickReplies").exists(),
            "fresh install should not create duplicate flat QuickReplies directory"
        );
        assert!(
            !user_dir.join("movingUI").exists(),
            "fresh install should not create duplicate flat movingUI directory"
        );
        assert!(
            !user_dir.join("worlds").exists(),
            "fresh install should not create duplicate flat worlds directory"
        );

        // Verify default Presets are seeded into SQLite `presets` with no flat preset dirs created.
        let preset_repo = SqlitePresetRepository::new(Arc::clone(&library));
        for (preset_type, expected_name) in [
            (PresetType::OpenAI, "Default"),
            (PresetType::OpenAI, "Agent"),
            (PresetType::Reasoning, "DeepSeek"),
        ] {
            assert!(
                preset_repo
                    .preset_exists(expected_name, &preset_type)
                    .await
                    .expect("check seeded preset"),
                "expected bundled preset `{}/{expected_name}` in SQLite",
                preset_type.directory_name()
            );
        }
        let expected_preset_count = repo
            .get_content_index()
            .await
            .expect("read content index")
            .iter()
            .filter(|item| {
                FileContentRepository::preset_type_for_content(&item.content_type).is_some()
            })
            .count() as i64;
        let actual_preset_count: i64 = library
            .read_async(|conn| {
                conn.query_row("SELECT COUNT(*) FROM presets", [], |row| row.get(0))
                    .map_err(|e| map_sqlite_error("count seeded presets", e))
            })
            .await
            .expect("count seeded presets");
        assert_eq!(actual_preset_count, expected_preset_count);
        for bucket in ALL_SYNC_PRESET_BUCKETS {
            assert!(
                !user_dir.join(bucket.dir_name).exists(),
                "fresh install should not create duplicate flat preset directory `{}`",
                bucket.dir_name
            );
        }
    }

    #[tokio::test]
    async fn skips_retired_text_completion_types_in_content_index_without_error() {
        struct StaticIndexResources {
            index_json: Vec<u8>,
        }

        impl BundledResources for StaticIndexResources {
            fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>, DomainError> {
                if relative_path == "default/content/index.json" {
                    Ok(self.index_json.clone())
                } else {
                    Err(DomainError::NotFound(relative_path.to_string()))
                }
            }

            fn list_default_files_under(&self, _root: &str, _prefix: &str) -> Vec<String> {
                Vec::new()
            }
        }

        let tmp = TempDir::new().expect("create tempdir");
        let data_root = tmp.path().to_path_buf();
        let user_dir = data_root.join("default-user");
        let resources: Arc<dyn BundledResources> = Arc::new(StaticIndexResources {
            index_json: br#"[
                {"filename": "presets/openai/Default.json", "type": "openai_preset"},
                {"filename": "presets/kobold/Neutral.json", "type": "kobold_preset"},
                {"filename": "presets/novel/Clio.json", "type": "novel_preset"},
                {"filename": "presets/textgen/Default.json", "type": "textgen_preset"},
                {"filename": "presets/instruct/Alpaca.json", "type": "instruct"},
                {"filename": "presets/context/Default.json", "type": "context"},
                {"filename": "presets/sysprompt/Blank.json", "type": "sysprompt"},
                {"filename": "presets/reasoning/DeepSeek.json", "type": "reasoning"}
            ]"#
            .to_vec(),
        });
        let repo = FileContentRepository::new(resources, data_root.clone(), user_dir.clone());
        let items = repo
            .get_content_index()
            .await
            .expect("retired content types must be skipped without error");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].content_type, ContentType::OpenAIPreset);
        assert_eq!(items[1].content_type, ContentType::Reasoning);

        let unknown_resources: Arc<dyn BundledResources> = Arc::new(StaticIndexResources {
            index_json: br#"[{"filename": "bad.json", "type": "totally_unknown_type"}]"#.to_vec(),
        });
        let unknown_repo = FileContentRepository::new(unknown_resources, data_root, user_dir);
        let err = unknown_repo
            .get_content_index()
            .await
            .expect_err("unknown content type must still fail fast");
        assert!(matches!(err, DomainError::InvalidData(_)));
    }

    #[tokio::test]
    async fn backfills_orphaned_flat_defaults_once_and_preserves_custom_edits() {
        let tmp = TempDir::new().expect("create tempdir");
        let data_root = tmp.path().to_path_buf();
        let user_dir = data_root.join("default-user");
        let library = Arc::new(SqliteLibrary::open(&data_root).expect("open sqlite library"));
        let resources = Arc::new(RepoBundledResources::new());
        let repo = FileContentRepository::new(
            resources.clone() as Arc<dyn BundledResources>,
            data_root.clone(),
            user_dir.clone(),
        )
        .with_sqlite_presets(Arc::clone(&library));

        // Simulate a prior broken fresh install: content.log already recorded the items,
        // orphaned flat files sit under default-user/, and SQLite tables are empty.
        let index_items = repo.get_content_index().await.expect("read index");
        let user_log: Vec<String> = index_items
            .iter()
            .filter(|i| i.content_type.scope() == ContentScope::User)
            .map(|i| i.filename.clone())
            .collect();
        std::fs::create_dir_all(user_dir.join("themes")).expect("mkdir themes");
        std::fs::create_dir_all(user_dir.join("QuickReplies")).expect("mkdir QuickReplies");
        std::fs::create_dir_all(user_dir.join("worlds")).expect("mkdir worlds");
        std::fs::write(user_dir.join("content.log"), user_log.join("\n")).expect("write log");

        let mut dark_lite: serde_json::Value = serde_json::from_slice(
            &resources
                .read_bytes("default/content/themes/Dark Lite.json")
                .expect("read Dark Lite"),
        )
        .expect("parse Dark Lite");
        dark_lite["blur_strength"] = serde_json::json!(42);
        std::fs::write(
            user_dir.join("themes/Dark Lite.json"),
            serde_json::to_vec_pretty(&dark_lite).expect("serialize Dark Lite"),
        )
        .expect("write modified Dark Lite flat file");
        std::fs::write(
            user_dir.join("QuickReplies/Default.json"),
            resources
                .read_bytes("default/content/presets/quick-replies/Default.json")
                .expect("read Default QR"),
        )
        .expect("write Default QR flat file");
        std::fs::write(
            user_dir.join("worlds/Eldoria.json"),
            resources
                .read_bytes("default/content/Eldoria.json")
                .expect("read Eldoria"),
        )
        .expect("write Eldoria flat file");

        repo.copy_default_content_to_user("default-user")
            .await
            .expect("run backfill");

        let settings = build_settings_repo(Arc::clone(&library), user_dir.clone());
        let themes = settings.get_themes().await.expect("list themes");
        assert_eq!(
            themes.len(),
            1,
            "only orphaned flat themes present on disk should be backfilled"
        );
        let parsed_theme: serde_json::Value =
            serde_json::from_str(themes[0].get()).expect("parse theme");
        assert_eq!(parsed_theme["name"], "Dark Lite");
        assert_eq!(parsed_theme["blur_strength"], 42);
        assert_eq!(
            settings
                .get_quick_reply_presets()
                .await
                .expect("list qr")
                .len(),
            1
        );
        assert_eq!(
            settings.get_world_names().await.expect("list worlds"),
            vec!["Eldoria".to_string()]
        );

        // Delete backfilled assets and re-run: marker must prevent resurrection.
        SqliteThemeRepository::new(Arc::clone(&library))
            .delete_theme("Dark Lite")
            .await
            .expect("delete Dark Lite");
        SqliteQuickReplyRepository::new(Arc::clone(&library))
            .delete_quick_reply_set("Default")
            .await
            .expect("delete Default QR");
        SqliteWorldInfoRepository::new(Arc::clone(&library), Arc::default(), 4 * 1024 * 1024)
            .delete_world_info("Eldoria")
            .await
            .expect("delete Eldoria worldbook");

        repo.copy_default_content_to_user("default-user")
            .await
            .expect("re-run after delete");

        assert!(
            settings.get_themes().await.expect("list themes").is_empty(),
            "deleted theme must not be resurrected"
        );
        assert!(
            settings
                .get_quick_reply_presets()
                .await
                .expect("list qr")
                .is_empty(),
            "deleted quick reply must not be resurrected"
        );
        assert!(
            settings
                .get_world_names()
                .await
                .expect("list worlds")
                .is_empty(),
            "deleted Eldoria worldbook must not be resurrected"
        );
    }

    #[tokio::test]
    async fn upgrading_user_without_orphaned_flat_files_does_not_resurrect_deleted_assets() {
        let tmp = TempDir::new().expect("create tempdir");
        let data_root = tmp.path().to_path_buf();
        let user_dir = data_root.join("default-user");
        let library = Arc::new(SqliteLibrary::open(&data_root).expect("open sqlite library"));
        let resources: Arc<dyn BundledResources> = Arc::new(RepoBundledResources::new());
        let repo = FileContentRepository::new(resources, data_root.clone(), user_dir.clone())
            .with_sqlite_presets(Arc::clone(&library));

        // Simulate an upgraded user whose flat files were already cleaned up by flat migration
        // and who intentionally deleted all themes/quick replies/worlds.
        let index_items = repo.get_content_index().await.expect("read index");
        let user_log: Vec<String> = index_items
            .iter()
            .filter(|i| i.content_type.scope() == ContentScope::User)
            .map(|i| i.filename.clone())
            .collect();
        std::fs::create_dir_all(&user_dir).expect("mkdir default-user");
        std::fs::write(user_dir.join("content.log"), user_log.join("\n")).expect("write log");

        repo.copy_default_content_to_user("default-user")
            .await
            .expect("sync defaults");

        let settings = build_settings_repo(Arc::clone(&library), user_dir);
        assert!(settings.get_themes().await.expect("list themes").is_empty());
        assert!(
            settings
                .get_quick_reply_presets()
                .await
                .expect("list qr")
                .is_empty()
        );
        assert!(
            settings
                .get_moving_ui_presets()
                .await
                .expect("list movingUI")
                .is_empty()
        );
        assert!(
            settings
                .get_world_names()
                .await
                .expect("list worlds")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn partial_non_empty_table_backfill_only_backfills_empty_tables() {
        let tmp = TempDir::new().expect("create tempdir");
        let data_root = tmp.path().to_path_buf();
        let user_dir = data_root.join("default-user");
        let library = Arc::new(SqliteLibrary::open(&data_root).expect("open sqlite library"));
        let resources = Arc::new(RepoBundledResources::new());
        let repo = FileContentRepository::new(
            resources.clone() as Arc<dyn BundledResources>,
            data_root.clone(),
            user_dir.clone(),
        )
        .with_sqlite_presets(Arc::clone(&library));

        // Pre-populate `themes` with a custom theme while leaving `quick_replies` and `world_books` empty.
        SqliteThemeRepository::seed_theme_if_absent_in_library(
            &library,
            r#"{"name":"MyCustomTheme","blur_strength":7}"#,
        )
        .await
        .expect("seed custom theme");

        // Record content.log and place orphaned flat files for all three tables on disk.
        let index_items = repo.get_content_index().await.expect("read index");
        let user_log: Vec<String> = index_items
            .iter()
            .filter(|i| i.content_type.scope() == ContentScope::User)
            .map(|i| i.filename.clone())
            .collect();
        std::fs::create_dir_all(user_dir.join("themes")).expect("mkdir themes");
        std::fs::create_dir_all(user_dir.join("QuickReplies")).expect("mkdir QuickReplies");
        std::fs::create_dir_all(user_dir.join("worlds")).expect("mkdir worlds");
        std::fs::write(user_dir.join("content.log"), user_log.join("\n")).expect("write log");
        std::fs::write(
            user_dir.join("themes/Dark Lite.json"),
            resources
                .read_bytes("default/content/themes/Dark Lite.json")
                .expect("read Dark Lite"),
        )
        .expect("write Dark Lite flat file");
        std::fs::write(
            user_dir.join("QuickReplies/Default.json"),
            resources
                .read_bytes("default/content/presets/quick-replies/Default.json")
                .expect("read Default QR"),
        )
        .expect("write Default QR flat file");
        std::fs::write(
            user_dir.join("worlds/Eldoria.json"),
            resources
                .read_bytes("default/content/Eldoria.json")
                .expect("read Eldoria"),
        )
        .expect("write Eldoria flat file");

        repo.copy_default_content_to_user("default-user")
            .await
            .expect("run partial backfill");

        let settings = build_settings_repo(Arc::clone(&library), user_dir);
        let themes = settings.get_themes().await.expect("list themes");
        assert_eq!(
            themes.len(),
            1,
            "non-empty themes table must not backfill orphaned Dark Lite flat file"
        );
        let theme_val: serde_json::Value =
            serde_json::from_str(themes[0].get()).expect("parse theme");
        assert_eq!(theme_val["name"], "MyCustomTheme");

        let quick_replies = settings
            .get_quick_reply_presets()
            .await
            .expect("list quick replies");
        assert_eq!(
            quick_replies.len(),
            1,
            "empty quick_replies table should backfill orphaned Default.json"
        );
        let qr_val: serde_json::Value =
            serde_json::from_str(quick_replies[0].get()).expect("parse qr");
        assert_eq!(qr_val["name"], "Default");

        assert_eq!(
            settings.get_world_names().await.expect("list worlds"),
            vec!["Eldoria".to_string()],
            "empty world_books table should backfill orphaned Eldoria.json"
        );
    }
}
