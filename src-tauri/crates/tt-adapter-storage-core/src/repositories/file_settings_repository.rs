use async_trait::async_trait;
use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, Visitor};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::UNIX_EPOCH;

use crate::commit_stage::{CommitSessions, PageGeneration};
use crate::file_system::list_files_with_extension_blocking;
use crate::preset_file_naming::load_named_preset_files;
use crate::sillytavern_sorting::{
    sort_paths_by_file_name_js_default, sort_strings_sillytavern_name,
};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::settings::USER_SETTINGS_FILES;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::Personas;
use tt_domain::models::settings::revision::UserSettingsRevision;
use tt_domain::models::settings::{ChatBackupSettings, SettingsSnapshot, TauriTavernSettings};
use tt_ports::repositories::settings_repository::{
    SettingsAggregateSignature, SettingsCommitResult, SettingsRepository, StoredUserSettings,
};

mod commit;
pub(crate) mod fields;
mod sections;
mod snapshots;

#[derive(Clone)]
struct CachedNativeSettings {
    stamp: sections::NativeSettingsStamp,
    settings: TauriTavernSettings,
}

pub struct FileSettingsRepository {
    base_directory: PathBuf,
    commit_sessions: CommitSessions<Option<UserSettingsRevision>>,
    /// Bundled `default/content/settings.json`, written section by section where no usable file exists.
    default_sections: Arc<sections::DefaultSections>,
    initial_settings: TauriTavernSettings,
    native_settings_cache: Arc<StdMutex<Option<CachedNativeSettings>>>,
}

const SILLYTAVERN_SETTINGS_AGGREGATE_DIRECTORIES: &[&str] = &[
    "KoboldAI Settings",
    "NovelAI Settings",
    "OpenAI Settings",
    "TextGen Settings",
    "worlds",
    "themes",
    "movingUI",
    "QuickReplies",
    "instruct",
    "context",
    "sysprompt",
    "reasoning",
];

#[derive(Clone, Debug, Eq, PartialEq)]
struct SettingsAggregateSignatureEntry {
    label: String,
    size: u64,
    modified_nanos: u128,
}

/// Rejects user settings that this repository could not load, without changing them.
pub fn validate_user_settings_blocking(settings_dir: &Path) -> Result<(), DomainError> {
    sections::validate_core(settings_dir)
}

/// Load native settings and their appearance section before async services exist.
pub fn load_tauritavern_settings_blocking(
    settings_dir: &Path,
    initial_settings: &TauriTavernSettings,
) -> Result<TauriTavernSettings, DomainError> {
    sections::load_native(settings_dir, initial_settings)
}

impl FileSettingsRepository {
    pub fn new(
        settings_dir: PathBuf,
        default_user_settings: JsonDocument,
        initial_settings: TauriTavernSettings,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        Self::from_default_sections(
            settings_dir,
            Arc::new(sections::DefaultSections::new(default_user_settings)),
            initial_settings,
            page,
            max_frame_bytes,
        )
    }

    /// Creates a repository that loads bundled defaults only if a section file is missing or reset.
    pub fn with_default_loader(
        settings_dir: PathBuf,
        default_loader: Arc<dyn Fn() -> Result<JsonDocument, DomainError> + Send + Sync>,
        initial_settings: TauriTavernSettings,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        Self::from_default_sections(
            settings_dir,
            Arc::new(sections::DefaultSections::lazy(default_loader)),
            initial_settings,
            page,
            max_frame_bytes,
        )
    }

    fn from_default_sections(
        settings_dir: PathBuf,
        default_sections: Arc<sections::DefaultSections>,
        initial_settings: TauriTavernSettings,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        Self {
            commit_sessions: CommitSessions::with_memory_buffer(
                settings_dir.join(".staging").join("settings"),
                page,
                max_frame_bytes,
                usize::try_from(max_frame_bytes).unwrap_or(4 * 1024 * 1024),
            ),
            base_directory: settings_dir,
            default_sections,
            initial_settings,
            native_settings_cache: Arc::new(StdMutex::new(None)),
        }
    }

    /// Seeds the native settings cache from a startup snapshot after recording on-disk file stamps.
    pub fn seed_tauritavern_settings_cache(&self, settings: TauriTavernSettings) {
        if let Ok(stamp) = sections::read_native_stamp(&self.base_directory)
            && stamp.core.is_some()
            && let Ok(mut guard) = self.native_settings_cache.lock()
        {
            *guard = Some(CachedNativeSettings { stamp, settings });
        }
    }

    async fn read_presets_from_directory(
        &self,
        dir_name: &str,
    ) -> Result<Vec<Box<RawValue>>, DomainError> {
        let dir = self.base_directory.join(dir_name);
        tokio::task::spawn_blocking(move || read_json_objects_from_directory_blocking(&dir))
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Settings preset read task failed: {error}"))
            })?
    }

    async fn read_ai_settings(
        &self,
        dir_name: &str,
    ) -> Result<(Vec<String>, Vec<String>), DomainError> {
        let dir = self.base_directory.join(dir_name);

        let named_files = load_named_preset_files(&dir).await?;
        let mut settings = Vec::with_capacity(named_files.len());
        let mut names = Vec::with_capacity(named_files.len());

        for file in named_files {
            settings.push(file.raw_content);
            names.push(file.name);
        }

        Ok((settings, names))
    }

    fn settings_signature_entry(
        label: String,
        metadata: &std::fs::Metadata,
    ) -> Result<SettingsAggregateSignatureEntry, DomainError> {
        Ok(SettingsAggregateSignatureEntry {
            label,
            size: metadata.len(),
            modified_nanos: Self::metadata_modified_nanos(metadata)?,
        })
    }

    fn metadata_modified_nanos(metadata: &std::fs::Metadata) -> Result<u128, DomainError> {
        Ok(metadata
            .modified()
            .map_err(|error| {
                DomainError::InternalError(format!("Failed to read file modified time: {}", error))
            })?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos())
    }

    fn push_file_signature_blocking(
        entries: &mut Vec<SettingsAggregateSignatureEntry>,
        label: String,
        path: &Path,
    ) -> Result<(), DomainError> {
        match std::fs::metadata(path) {
            Ok(metadata) => {
                if !metadata.is_file() {
                    return Err(DomainError::InvalidData(format!(
                        "Settings aggregate source is not a file: {}",
                        path.display()
                    )));
                }
                entries.push(Self::settings_signature_entry(label, &metadata)?);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to read settings aggregate source metadata '{}': {}",
                    path.display(),
                    error
                )));
            }
        }

        Ok(())
    }

    fn push_directory_signature_blocking(
        base_directory: &Path,
        entries: &mut Vec<SettingsAggregateSignatureEntry>,
        dir_name: &str,
    ) -> Result<(), DomainError> {
        let dir = base_directory.join(dir_name);
        let dir_entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to read settings directory '{}': {}",
                    dir.display(),
                    error
                )));
            }
        };

        for dir_entry in dir_entries {
            let dir_entry = dir_entry.map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to read settings directory entry in '{}': {}",
                    dir.display(),
                    error
                ))
            })?;
            let path = dir_entry.path();
            if !path.extension().is_some_and(|ext| ext == "json") {
                continue;
            }
            let metadata = match dir_entry.metadata() {
                Ok(metadata) if metadata.file_type().is_symlink() => std::fs::metadata(&path),
                other => other,
            };
            let metadata = match metadata {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(DomainError::InternalError(format!(
                        "Failed to read settings aggregate source metadata '{}': {}",
                        path.display(),
                        error
                    )));
                }
            };
            if !metadata.is_file() {
                continue;
            }
            let file_name = dir_entry.file_name();
            let file_name = file_name.to_str().ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Settings aggregate file name is not valid UTF-8: {}",
                    path.display()
                ))
            })?;
            entries.push(Self::settings_signature_entry(
                format!("{dir_name}/{file_name}"),
                &metadata,
            )?);
        }

        Ok(())
    }

    fn settings_signature_from_entries(
        entries: &[SettingsAggregateSignatureEntry],
    ) -> SettingsAggregateSignature {
        let mut hasher = Sha256::new();

        for entry in entries {
            hasher.update(entry.label.as_bytes());
            hasher.update([0u8]);
            hasher.update(entry.size.to_le_bytes());
            hasher.update(entry.modified_nanos.to_le_bytes());
        }

        let digest = hasher.finalize();
        let mut signature = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut signature, "{byte:02x}");
        }

        SettingsAggregateSignature::new(signature)
    }
}

struct JsonObjectValidator;

impl<'de> Deserialize<'de> for JsonObjectValidator {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ObjectVisitor;

        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = JsonObjectValidator;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(JsonObjectValidator)
            }
        }

        deserializer.deserialize_map(ObjectVisitor)
    }
}

fn read_json_objects_from_directory_blocking(
    dir: &Path,
) -> Result<Vec<Box<RawValue>>, DomainError> {
    let mut paths = list_files_with_extension_blocking(dir, "json")?;
    sort_paths_by_file_name_js_default(&mut paths)?;

    let mut result = Vec::with_capacity(paths.len());
    for path in paths {
        match read_raw_json_object_blocking(&path) {
            Ok(raw) => result.push(raw),
            Err(error) => {
                tracing::warn!("Failed to read settings file {}: {}", path.display(), error);
            }
        }
    }

    Ok(result)
}

fn read_raw_json_object_blocking(path: &Path) -> Result<Box<RawValue>, DomainError> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        DomainError::InternalError(format!("Failed to read {}: {error}", path.display()))
    })?;
    serde_json::from_str::<JsonObjectValidator>(&text).map_err(|error| {
        DomainError::InvalidData(format!("Invalid JSON in {}: {error}", path.display()))
    })?;
    RawValue::from_string(text).map_err(|error| {
        DomainError::InvalidData(format!("Invalid JSON in {}: {error}", path.display()))
    })
}

#[async_trait]
impl SettingsRepository for FileSettingsRepository {
    async fn save_tauritavern_settings(
        &self,
        settings: &TauriTavernSettings,
    ) -> Result<(), DomainError> {
        let root = self.base_directory.clone();
        let settings = settings.clone();
        let cache = Arc::clone(&self.native_settings_cache);
        tokio::task::spawn_blocking(move || {
            sections::save_native(&root, &settings)?;
            if let Ok(mut guard) = cache.lock() {
                *guard = sections::read_native_stamp(&root)
                    .ok()
                    .filter(|stamp| stamp.core.is_some())
                    .map(|stamp| CachedNativeSettings { stamp, settings });
            }
            Ok(())
        })
        .await
        .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
        let root = self.base_directory.clone();
        let initial_settings = self.initial_settings.clone();
        let cache = Arc::clone(&self.native_settings_cache);
        tokio::task::spawn_blocking(move || {
            let current_stamp = sections::read_native_stamp(&root)?;
            if current_stamp.core.is_some()
                && let Ok(guard) = cache.lock()
                && let Some(cached) = guard.as_ref()
                && cached.stamp == current_stamp
            {
                return Ok(cached.settings.clone());
            }

            let loaded = sections::load_native(&root, &initial_settings)?;
            if let Ok(after_stamp) = sections::read_native_stamp(&root)
                && after_stamp.core.is_some()
                && let Ok(mut guard) = cache.lock()
            {
                *guard = Some(CachedNativeSettings {
                    stamp: after_stamp,
                    settings: loaded.clone(),
                });
            }
            Ok(loaded)
        })
        .await
        .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn reset_tauritavern_settings(
        &self,
        chat_backups: ChatBackupSettings,
    ) -> Result<(), DomainError> {
        let root = self.base_directory.clone();
        let settings = TauriTavernSettings {
            chat_backups,
            ..self.initial_settings.clone()
        };
        let cache = Arc::clone(&self.native_settings_cache);
        tokio::task::spawn_blocking(move || {
            sections::reset_native(&root, &settings)?;
            if let Ok(mut guard) = cache.lock() {
                *guard = sections::read_native_stamp(&root)
                    .ok()
                    .filter(|stamp| stamp.core.is_some())
                    .map(|stamp| CachedNativeSettings { stamp, settings });
            }
            Ok(())
        })
        .await
        .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn save_user_settings(&self, settings: JsonDocument) -> Result<Personas, DomainError> {
        let root = self.base_directory.clone();
        tokio::task::spawn_blocking(move || {
            let stored = sections::StoredSections::read(&root)?;
            Ok(sections::replace_user(&root, settings, stored)?.personas)
        })
        .await
        .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
        let root = self.base_directory.clone();
        let defaults = Arc::clone(&self.default_sections);
        tokio::task::spawn_blocking(move || sections::load_user(&root, &defaults))
            .await
            .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn reset_user_settings(&self, disabled_extensions: &[String]) -> Result<(), DomainError> {
        let root = self.base_directory.clone();
        let defaults = Arc::clone(&self.default_sections);
        let disabled_extensions = disabled_extensions.to_vec();
        tokio::task::spawn_blocking(move || {
            sections::reset_user(&root, &defaults, &disabled_extensions)
        })
        .await
        .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn begin_commit(
        &self,
        expected: Option<UserSettingsRevision>,
    ) -> Result<CommitBegin, DomainError> {
        self.commit_sessions.begin(expected).await
    }

    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError> {
        self.commit_sessions
            .append(session_id, offset, bytes, |_| {})
            .await
    }

    async fn finish_commit(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<SettingsCommitResult, DomainError> {
        self.commit_sessions
            .finish(session_id, expected_size, |session| async move {
                let root = self.base_directory.clone();
                let stage = session.stage;
                let expected = session.metadata;
                tokio::task::spawn_blocking(move || {
                    commit::publish(&root, stage, expected.as_ref())
                })
                .await
                .map_err(|error| DomainError::InternalError(error.to_string()))?
            })
            .await
    }

    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
        self.commit_sessions.abort(session_id).await
    }

    async fn create_snapshot(&self, settings: JsonDocument) -> Result<String, DomainError> {
        let root = self.base_directory.clone();
        tokio::task::spawn_blocking(move || snapshots::create(&root, &settings))
            .await
            .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
        let root = self.base_directory.clone();
        tokio::task::spawn_blocking(move || snapshots::list(&root))
            .await
            .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn load_snapshot(&self, name: &str) -> Result<JsonDocument, DomainError> {
        let root = self.base_directory.clone();
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || snapshots::load(&root, &name))
            .await
            .map_err(|error| DomainError::InternalError(error.to_string()))?
    }

    async fn get_sillytavern_settings_signature(
        &self,
    ) -> Result<SettingsAggregateSignature, DomainError> {
        let base_directory = self.base_directory.clone();
        tokio::task::spawn_blocking(move || {
            let mut entries = Vec::with_capacity(64);

            for &name in USER_SETTINGS_FILES {
                Self::push_file_signature_blocking(
                    &mut entries,
                    name.to_string(),
                    &base_directory.join(name),
                )?;
            }

            for dir_name in SILLYTAVERN_SETTINGS_AGGREGATE_DIRECTORIES {
                Self::push_directory_signature_blocking(&base_directory, &mut entries, dir_name)?;
            }

            let avatars_dir = base_directory.join("User Avatars");
            match std::fs::read_dir(&avatars_dir) {
                Ok(avatars) => {
                    for avatar in avatars {
                        let avatar = avatar
                            .map_err(|error| DomainError::InternalError(error.to_string()))?;
                        let path = avatar.path();
                        let metadata = match avatar.metadata() {
                            Ok(metadata) if metadata.file_type().is_symlink() => {
                                std::fs::metadata(&path)
                            }
                            other => other,
                        };
                        let metadata = match metadata {
                            Ok(metadata) => metadata,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(error) => {
                                return Err(DomainError::InternalError(error.to_string()));
                            }
                        };
                        if metadata.is_file() {
                            entries.push(Self::settings_signature_entry(
                                format!("User Avatars/{}", avatar.file_name().to_string_lossy()),
                                &metadata,
                            )?);
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(DomainError::InternalError(error.to_string())),
            }

            entries.sort_by(|left, right| left.label.cmp(&right.label));

            Ok(Self::settings_signature_from_entries(&entries))
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Settings signature task failed: {error}"))
        })?
    }

    async fn get_themes(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_from_directory("themes").await
    }

    async fn get_moving_ui_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_from_directory("movingUI").await
    }

    async fn get_quick_reply_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_from_directory("QuickReplies").await
    }

    async fn get_instruct_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_from_directory("instruct").await
    }

    async fn get_context_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_from_directory("context").await
    }

    async fn get_sysprompt_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_from_directory("sysprompt").await
    }

    async fn get_reasoning_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_from_directory("reasoning").await
    }

    async fn get_koboldai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings("KoboldAI Settings").await
    }

    async fn get_novelai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings("NovelAI Settings").await
    }

    async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings("OpenAI Settings").await
    }

    async fn get_textgen_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings("TextGen Settings").await
    }

    async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
        let worlds_dir = self.base_directory.join("worlds");
        tokio::task::spawn_blocking(move || {
            let mut world_names = list_files_with_extension_blocking(&worlds_dir, "json")?
                .into_iter()
                .filter_map(|path| {
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .map(|name| name.to_string())
                })
                .collect::<Vec<_>>();

            sort_strings_sillytavern_name(&mut world_names);
            Ok(world_names)
        })
        .await
        .map_err(|error| DomainError::InternalError(format!("World names task failed: {error}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::fields::{APPEARANCE_FILE, DYNAMIC_THEME_FILE, LAYOUT_FILE, PRESETS_FILE};
    use super::{FileSettingsRepository, load_tauritavern_settings_blocking};
    use serde_json::{Value, json};
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::settings::TauriTavernSettings;
    use tt_ports::repositories::settings_repository::SettingsRepository;

    fn document(value: &Value) -> JsonDocument {
        JsonDocument::from_serialize(value).unwrap()
    }

    fn default_user_settings() -> JsonDocument {
        document(&json!({"firstRun": true}))
    }

    async fn load_user(repository: &FileSettingsRepository) -> Value {
        let settings = repository.load_user_settings().await.unwrap().settings;
        serde_json::to_value(settings).unwrap()
    }

    fn new_repository(root: &Path) -> FileSettingsRepository {
        FileSettingsRepository::new(
            root.to_path_buf(),
            default_user_settings(),
            Default::default(),
            Arc::default(),
            4 * 1024 * 1024,
        )
    }

    #[tokio::test]
    async fn settings_sections_migrate_and_sync_independently() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let core_path = temp.path().join("settings.json");
        let mut settings = json!({
            "username": "Local",
            "oai_settings": {"preset_settings_openai": "Local", "temp_openai": 0.7},
            "selected_proxy": {"name": "Local proxy", "url": "https://local.example"},
            "power_user": {
                "theme": "Local theme", "charListGrid": true
            },
            "accountStorage": {"SelectedNavTab": "characters", "plugin.data": "keep"}
        });
        fs::write(&core_path, settings.to_string()).unwrap();
        let loaded = repository.load_user_settings().await.unwrap();
        assert_eq!(serde_json::to_value(&loaded.settings).unwrap(), settings);

        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(100);
        for name in ["settings.json", PRESETS_FILE, LAYOUT_FILE] {
            fs::File::options()
                .write(true)
                .open(temp.path().join(name))
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(stamp))
                .unwrap();
        }
        let revision = loaded.revision;
        let stale_bytes = serde_json::to_vec(&settings).unwrap();
        settings["power_user"]["theme"] = json!("Updated theme");
        let bytes = serde_json::to_vec(&settings).unwrap();
        let session = repository
            .begin_commit(Some(revision.clone()))
            .await
            .unwrap();
        repository
            .append_commit(&session.session_id, 0, &bytes)
            .await
            .unwrap();
        repository
            .finish_commit(&session.session_id, bytes.len() as u64)
            .await
            .unwrap();

        let stale = repository.begin_commit(Some(revision)).await.unwrap();
        repository
            .append_commit(&stale.session_id, 0, &stale_bytes)
            .await
            .unwrap();
        assert!(matches!(
            repository
                .finish_commit(&stale.session_id, stale_bytes.len() as u64)
                .await,
            Err(tt_domain::errors::DomainError::Conflict(_))
        ));
        assert_eq!(load_user(&repository).await, settings);
        for name in ["settings.json", PRESETS_FILE, LAYOUT_FILE] {
            assert_eq!(
                fs::metadata(temp.path().join(name))
                    .unwrap()
                    .modified()
                    .unwrap(),
                stamp
            );
        }
        repository
            .create_snapshot(document(&settings))
            .await
            .unwrap();
        let snapshot = repository.get_snapshots().await.unwrap().remove(0);

        // Incoming core settings carry no appearance, preset or layout fields.
        let incoming = json!({
            "username": "Remote",
            "power_user": {},
            "accountStorage": {"plugin.data": "keep"}
        });
        fs::write(&core_path, incoming.to_string()).unwrap();
        let mut expected = settings.clone();
        expected["username"] = json!("Remote");
        assert_eq!(load_user(&repository).await, expected);

        // A legacy import replaces existing sections through the same migration.
        let mut imported = settings.clone();
        imported["power_user"]["theme"] = json!("Imported theme");
        imported["oai_settings"]["temp_openai"] = json!(0.4);
        fs::write(&core_path, imported.to_string()).unwrap();
        assert_eq!(load_user(&repository).await, imported);

        fs::write(temp.path().join(APPEARANCE_FILE), b"{broken").unwrap();
        let restored = repository.load_snapshot(&snapshot.name).await.unwrap();
        repository.save_user_settings(restored).await.unwrap();
        assert_eq!(load_user(&repository).await, settings);
    }

    #[tokio::test]
    async fn normalized_reads_and_saves_agree_without_changing_unrelated_nulls() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let dirty = json!({
            "prompts": [null, {"identifier": "main"}],
            "prompt_order": [null, {
                "order": [null, {"identifier": "main", "enabled": true}],
                "metadata": null
            }],
            "custom_url": null
        });
        let clean = json!({
            "prompts": [{"identifier": "main"}],
            "prompt_order": [{
                "order": [{"identifier": "main", "enabled": true}],
                "metadata": null
            }],
            "custom_url": null
        });
        let mut expected = clean.clone();
        expected["oai_settings"] = clean.clone();
        repository
            .save_user_settings(document(&expected))
            .await
            .unwrap();
        let core_path = temp.path().join("settings.json");
        let presets_path = temp.path().join(PRESETS_FILE);
        let core = serde_json::to_vec(&dirty).unwrap();
        let presets = serde_json::to_vec(&json!({"oai_settings": dirty})).unwrap();
        fs::write(&core_path, &core).unwrap();
        fs::write(&presets_path, &presets).unwrap();

        let loaded = repository.load_user_settings().await.unwrap();
        assert_eq!(serde_json::to_value(&loaded.settings).unwrap(), expected);
        assert_eq!(fs::read(&core_path).unwrap(), core);
        assert_eq!(fs::read(&presets_path).unwrap(), presets);
        let mut incoming = dirty.clone();
        incoming["oai_settings"] = dirty;
        let bytes = serde_json::to_vec(&incoming).unwrap();
        let session = repository
            .begin_commit(Some(loaded.revision))
            .await
            .unwrap();
        repository
            .append_commit(&session.session_id, 0, &bytes)
            .await
            .unwrap();
        let saved = repository
            .finish_commit(&session.session_id, bytes.len() as u64)
            .await
            .unwrap();
        // The page's next save carries this revision, so it must be the one a load reports.
        assert_eq!(
            saved.revision,
            repository.load_user_settings().await.unwrap().revision
        );
        let core: Value = serde_json::from_slice(&fs::read(core_path).unwrap()).unwrap();
        let presets: Value = serde_json::from_slice(&fs::read(presets_path).unwrap()).unwrap();
        assert_eq!(core, clean);
        assert_eq!(presets, json!({"oai_settings": clean}));
    }

    #[tokio::test]
    async fn native_settings_share_initial_values_without_overwriting_stored_policy() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let initial = TauriTavernSettings {
            ios_policy: Some(json!({"version": 1, "profile": "ios_external_beta"})),
            ..Default::default()
        };
        let repository = FileSettingsRepository::new(
            temp.path().to_path_buf(),
            default_user_settings(),
            initial.clone(),
            Arc::default(),
            1024,
        );
        let first = load_tauritavern_settings_blocking(temp.path(), &initial).unwrap();
        assert_eq!(
            first.ios_policy,
            repository
                .load_tauritavern_settings()
                .await
                .unwrap()
                .ios_policy
        );
        let mut changed = first;
        changed.ios_policy = Some(json!({"version": 1, "profile": "full"}));
        repository
            .save_tauritavern_settings(&changed)
            .await
            .unwrap();
        assert_eq!(
            load_tauritavern_settings_blocking(temp.path(), &initial)
                .unwrap()
                .ios_policy,
            changed.ios_policy
        );
    }

    #[tokio::test]
    async fn dynamic_theme_migrates_and_preserves_existing_section() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let core_path = temp.path().join("tauritavern-settings.json");
        let mut original = tt_domain::models::settings::TauriTavernSettings::default();
        original.dynamic_theme.night_theme = "Night".to_string();
        fs::write(&core_path, serde_json::to_vec(&original).unwrap()).unwrap();
        let loaded =
            super::load_tauritavern_settings_blocking(temp.path(), &Default::default()).unwrap();
        assert_eq!(loaded.dynamic_theme.night_theme, "Night");

        let mut core: serde_json::Value =
            serde_json::from_slice(&fs::read(&core_path).unwrap()).unwrap();
        core["perf_profile"] = json!("quality");
        fs::write(&core_path, core.to_string()).unwrap();
        fs::write(
            temp.path().join(DYNAMIC_THEME_FILE),
            r#"{"night_theme":"Synced"}"#,
        )
        .unwrap();
        let loaded = repository.load_tauritavern_settings().await.unwrap();
        assert_eq!(loaded.perf_profile, "quality");
        assert_eq!(loaded.dynamic_theme.night_theme, "Synced");

        fs::remove_file(&core_path).unwrap();
        let loaded = repository.load_tauritavern_settings().await.unwrap();
        assert_eq!(loaded.dynamic_theme.night_theme, "Synced");
        fs::write(&core_path, serde_json::to_vec(&original).unwrap()).unwrap();
        let loaded = repository.load_tauritavern_settings().await.unwrap();
        assert_eq!(loaded.dynamic_theme.night_theme, "Night");
    }

    #[tokio::test]
    async fn sillytavern_settings_signature_changes_when_source_file_changes() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let sources = ["settings.json", "themes/theme.json", APPEARANCE_FILE];
        for name in sources {
            let path = temp.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "{}").unwrap();
        }
        let mut signature = repository
            .get_sillytavern_settings_signature()
            .await
            .unwrap();
        for name in sources {
            fs::write(temp.path().join(name), r#"{"changed":true}"#).unwrap();
            let updated = repository
                .get_sillytavern_settings_signature()
                .await
                .unwrap();
            assert_ne!(signature, updated);
            signature = updated;
        }
    }

    #[tokio::test]
    async fn corrupt_core_settings_are_preserved_without_resetting_sections() {
        for corrupt_bytes in [b"{oops".as_slice(), b"{\"name\":\"\xff\"}"] {
            let temp = tempfile::tempdir().expect("create temp dir");
            let repository = new_repository(temp.path());
            let expected = json!({"firstRun": true, "power_user": {"theme": "Keep"}});
            repository
                .save_user_settings(document(&expected))
                .await
                .unwrap();
            fs::write(temp.path().join("settings.json"), corrupt_bytes).unwrap();

            assert_eq!(load_user(&repository).await, expected);
            let preserved = fs::read_dir(temp.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("settings.json.corrupt-")
                })
                .unwrap();
            assert_eq!(fs::read(preserved).unwrap(), corrupt_bytes);
        }
    }

    #[tokio::test]
    async fn get_openai_settings_uses_embedded_name_from_deprecated_legacy_file() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let openai_dir = temp.path().join("OpenAI Settings");
        fs::create_dir_all(&openai_dir).expect("create OpenAI Settings dir");
        fs::write(
            openai_dir.join("_明月青秋_.json"),
            r#"{"name":"【明月青秋】","temperature":0.7}"#,
        )
        .expect("write legacy preset file");

        let (settings, names) = repository
            .get_openai_settings()
            .await
            .expect("load openai settings");

        assert_eq!(names, vec!["【明月青秋】".to_string()]);
        assert_eq!(settings.len(), 1);
        assert!(settings[0].contains(r#""temperature":0.7"#));
    }

    #[tokio::test]
    async fn get_openai_settings_prefers_canonical_file_over_deprecated_legacy_duplicate() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let openai_dir = temp.path().join("OpenAI Settings");
        fs::create_dir_all(&openai_dir).expect("create OpenAI Settings dir");
        fs::write(
            openai_dir.join("_明月青秋_.json"),
            r#"{"name":"【明月青秋】","temperature":0.1}"#,
        )
        .expect("write legacy preset file");
        fs::write(
            openai_dir.join("【明月青秋】.json"),
            r#"{"name":"【明月青秋】","temperature":0.9}"#,
        )
        .expect("write canonical preset file");

        let (settings, names) = repository
            .get_openai_settings()
            .await
            .expect("load openai settings");

        assert_eq!(names, vec!["【明月青秋】".to_string()]);
        assert_eq!(settings.len(), 1);
        assert!(settings[0].contains(r#""temperature":0.9"#));
    }

    #[tokio::test]
    async fn get_openai_settings_sorts_like_upstream_locale_compare() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let openai_dir = temp.path().join("OpenAI Settings");
        fs::create_dir_all(&openai_dir).expect("create OpenAI Settings dir");
        fs::write(
            openai_dir.join("😀Book.json"),
            r#"{"name":"😀Book","temperature":0.1}"#,
        )
        .expect("write emoji preset");
        fs::write(
            openai_dir.join("Abook.json"),
            r#"{"name":"Abook","temperature":0.2}"#,
        )
        .expect("write latin preset");
        fs::write(
            openai_dir.join("#Book.json"),
            r##"{"name":"#Book","temperature":0.3}"##,
        )
        .expect("write symbol preset");

        let (_settings, names) = repository
            .get_openai_settings()
            .await
            .expect("load openai settings");

        assert_eq!(
            names,
            vec![
                "#Book".to_string(),
                "😀Book".to_string(),
                "Abook".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn get_world_names_sorts_like_upstream_locale_compare() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let worlds_dir = temp.path().join("worlds");
        fs::create_dir_all(&worlds_dir).expect("create worlds dir");
        fs::write(worlds_dir.join("😀Book.json"), "{}").expect("write emoji world");
        fs::write(worlds_dir.join("Abook.json"), "{}").expect("write latin world");
        fs::write(worlds_dir.join("#Book.json"), "{}").expect("write symbol world");
        fs::write(worlds_dir.join("🧠Lore.json"), "{}").expect("write brain world");
        fs::write(worlds_dir.join("✨Lore.json"), "{}").expect("write sparkles world");
        fs::write(worlds_dir.join("_Book.json"), "{}").expect("write underscore world");
        fs::write(worlds_dir.join("-Book.json"), "{}").expect("write dash world");

        let names = repository
            .get_world_names()
            .await
            .expect("load world names");

        assert_eq!(
            names,
            vec![
                "_Book".to_string(),
                "-Book".to_string(),
                "#Book".to_string(),
                "✨Lore".to_string(),
                "🧠Lore".to_string(),
                "😀Book".to_string(),
                "Abook".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn get_themes_preserves_upstream_js_default_file_name_order() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let themes_dir = temp.path().join("themes");
        fs::create_dir_all(&themes_dir).expect("create themes dir");
        fs::write(themes_dir.join("😀Theme.json"), r#"{"id":"emoji"}"#).expect("write emoji theme");
        fs::write(themes_dir.join("ATheme.json"), r#"{"id":"latin"}"#).expect("write latin theme");
        fs::write(themes_dir.join("#Theme.json"), r#"{"id":"symbol"}"#)
            .expect("write symbol theme");

        let themes = repository.get_themes().await.expect("load themes");
        let ids: Vec<String> = themes
            .iter()
            .map(|theme| {
                let value: Value = serde_json::from_str(theme.get()).expect("valid theme json");
                value["id"].as_str().expect("theme id").to_string()
            })
            .collect();

        assert_eq!(ids, vec!["symbol", "latin", "emoji"]);
    }

    #[tokio::test]
    async fn lazy_default_loader_is_skipped_when_all_sections_exist() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().expect("create temp dir");
        let seed_repo = new_repository(temp.path());
        seed_repo.load_user_settings().await.expect("seed sections");

        let loader_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&loader_calls);
        let lazy_repo = FileSettingsRepository::with_default_loader(
            temp.path().to_path_buf(),
            Arc::new(move || {
                counter.fetch_add(1, Ordering::AcqRel);
                Ok(default_user_settings())
            }),
            Default::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        lazy_repo
            .load_user_settings()
            .await
            .expect("load existing sections");
        assert_eq!(loader_calls.load(Ordering::Acquire), 0);

        fs::remove_file(temp.path().join(APPEARANCE_FILE)).expect("remove appearance section");
        lazy_repo
            .load_user_settings()
            .await
            .expect("restore missing section from lazy defaults");
        assert_eq!(loader_calls.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn legacy_snapshots_move_to_the_upstream_backup_layout() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let legacy = temp.path().join("snapshots");
        let backups = temp.path().join("backups");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&backups).unwrap();
        let upstream_name = |millis: i64| {
            let at = chrono::DateTime::from_timestamp_millis(millis)
                .unwrap()
                .with_timezone(&chrono::Local);
            format!(
                "settings_default-user_{}.json",
                at.format(crate::file_system::BACKUP_TIMESTAMP_FORMAT)
            )
        };
        fs::write(
            legacy.join("settings_1700000000000.json"),
            r#"{"theme":"moved"}"#,
        )
        .unwrap();
        fs::write(
            legacy.join("settings_1700000100000.json"),
            r#"{"theme":"kept"}"#,
        )
        .unwrap();
        fs::write(
            backups.join(upstream_name(1_700_000_100_000)),
            r#"{"theme":"taken"}"#,
        )
        .unwrap();

        repository.migrate_legacy_snapshots().await;

        let moved = upstream_name(1_700_000_000_000);
        assert!(!legacy.join("settings_1700000000000.json").exists());
        assert!(legacy.join("settings_1700000100000.json").exists());
        let names: Vec<_> = repository
            .get_snapshots()
            .await
            .unwrap()
            .into_iter()
            .map(|snapshot| snapshot.name)
            .collect();
        assert!(names.contains(&moved));
        assert_eq!(
            repository.load_snapshot(&moved).await.unwrap().to_string(),
            r#"{"theme":"moved"}"#
        );
        assert!(matches!(
            repository.load_snapshot("../settings.json").await,
            Err(tt_domain::errors::DomainError::InvalidData(_))
        ));
    }

    #[tokio::test]
    async fn snapshots_keep_the_newest_fifty_settings_backups_only() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());
        let backups = temp.path().join("backups");
        fs::create_dir_all(&backups).unwrap();
        let chat_backup = backups.join("chat_alice_20200101-000000.jsonl");
        fs::write(&chat_backup, b"{}").unwrap();
        let oldest = backups.join("settings_default-user_20200101-000000.json");
        for index in 0..50u64 {
            let path = backups.join(format!(
                "settings_default-user_20200101-0000{index:02}.json"
            ));
            fs::write(&path, b"{}").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + index),
                ))
                .unwrap();
        }

        repository
            .create_snapshot(default_user_settings())
            .await
            .unwrap();

        assert_eq!(repository.get_snapshots().await.unwrap().len(), 50);
        assert!(!oldest.exists());
        assert!(chat_backup.exists());
    }

    #[tokio::test]
    async fn commit_rejects_same_length_same_mtime_external_edit_with_conflict() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = new_repository(temp.path());

        let initial_bytes = br#"{"firstRun":false,"theme":"aaaa"}"#;
        let begin = repository.begin_commit(None).await.unwrap();
        repository
            .append_commit(&begin.session_id, 0, initial_bytes)
            .await
            .unwrap();
        let initial_commit = repository
            .finish_commit(&begin.session_id, initial_bytes.len() as u64)
            .await
            .unwrap();

        let core_path = temp.path().join("settings.json");
        let original_text = fs::read_to_string(&core_path).unwrap();
        let original_mtime = fs::metadata(&core_path).unwrap().modified().unwrap();
        assert!(original_text.contains("\"aaaa\""));

        // External tool replaces section with equal length and restores identical mtime.
        let external_text = original_text.replacen("\"aaaa\"", "\"bbbb\"", 1);
        assert_eq!(external_text.len(), original_text.len());
        fs::write(&core_path, &external_text).unwrap();
        fs::File::options()
            .write(true)
            .open(&core_path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(original_mtime))
            .unwrap();

        // Attempting to commit a different value with stale revision must fail with Conflict (409).
        let overwrite_bytes = br#"{"firstRun":false,"theme":"cccc"}"#;
        let begin_overwrite = repository
            .begin_commit(Some(initial_commit.revision.clone()))
            .await
            .unwrap();
        repository
            .append_commit(&begin_overwrite.session_id, 0, overwrite_bytes)
            .await
            .unwrap();
        let overwrite_result = repository
            .finish_commit(&begin_overwrite.session_id, overwrite_bytes.len() as u64)
            .await;
        assert!(matches!(
            overwrite_result,
            Err(tt_domain::errors::DomainError::Conflict(_))
        ));
        assert_eq!(fs::read_to_string(&core_path).unwrap(), external_text);

        // Even re-submitting the pre-edit value with stale revision must reject instead of no-op succeeding.
        let noop_begin = repository
            .begin_commit(Some(initial_commit.revision))
            .await
            .unwrap();
        repository
            .append_commit(&noop_begin.session_id, 0, initial_bytes)
            .await
            .unwrap();
        let noop_result = repository
            .finish_commit(&noop_begin.session_id, initial_bytes.len() as u64)
            .await;
        assert!(matches!(
            noop_result,
            Err(tt_domain::errors::DomainError::Conflict(_))
        ));
        assert_eq!(fs::read_to_string(&core_path).unwrap(), external_text);
    }
}
