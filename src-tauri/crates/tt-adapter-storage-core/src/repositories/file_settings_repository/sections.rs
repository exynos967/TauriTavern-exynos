use std::fs;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::fields::{
    DYNAMIC_THEME_FILE, NATIVE_FILE, PERSONA_STATE_FILE, SECTION_FILES, UserSettingsSections,
};
use crate::file_system::{
    KeptOriginal, persist_bytes_file_blocking, persist_changed_blocking,
    persist_json_file_blocking, replace_keeping_original_blocking,
};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::take_personas;
use tt_domain::models::settings::repair::repair_prompt_manager_settings;
use tt_domain::models::settings::revision::UserSettingsRevision;
use tt_domain::models::settings::{DynamicThemeSettings, TauriTavernSettings};
use tt_ports::repositories::settings_repository::{SettingsCommitResult, StoredUserSettings};

const REVISION_ALGORITHM: &str = "tt-user-settings-sections-sha256-v2";
const CORE: usize = SECTION_FILES.len() - 1;

pub(super) type DefaultSettingsLoader =
    Arc<dyn Fn() -> Result<JsonDocument, DomainError> + Send + Sync>;

pub(super) struct DefaultSections {
    loader: Option<DefaultSettingsLoader>,
    sections: OnceLock<Result<[Vec<u8>; 5], String>>,
}

impl DefaultSections {
    pub(super) fn new(defaults: JsonDocument) -> Self {
        let sections = UserSettingsSections::split(defaults)
            .expect("bundled default settings split into sections");
        let cell = OnceLock::new();
        let _ = cell.set(Ok(sections.into_files().map(|section| section.to_vec())));
        Self {
            loader: None,
            sections: cell,
        }
    }

    pub(super) fn lazy(loader: DefaultSettingsLoader) -> Self {
        Self {
            loader: Some(loader),
            sections: OnceLock::new(),
        }
    }

    pub(super) fn files(&self) -> Result<&[Vec<u8>; 5], DomainError> {
        let result = self.sections.get_or_init(|| {
            let loader = self
                .loader
                .as_ref()
                .expect("lazy default sections carry a loader");
            let document = loader().map_err(|error| error.to_string())?;
            let sections = UserSettingsSections::split(document)
                .map_err(|error| format!("bundled default settings split failed: {error}"))?;
            Ok(sections.into_files().map(|section| section.to_vec()))
        });
        result
            .as_ref()
            .map_err(|message| DomainError::InternalError(message.clone()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct NativeFileStamp {
    pub(super) len: u64,
    pub(super) modified_nanos: u128,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct NativeSettingsStamp {
    pub(super) core: Option<NativeFileStamp>,
    pub(super) dynamic_theme: Option<NativeFileStamp>,
}

pub(super) fn read_native_stamp(root: &Path) -> Result<NativeSettingsStamp, DomainError> {
    Ok(NativeSettingsStamp {
        core: optional_file_stamp(&root.join(NATIVE_FILE))?,
        dynamic_theme: optional_file_stamp(&root.join(DYNAMIC_THEME_FILE))?,
    })
}

fn optional_file_stamp(path: &Path) -> Result<Option<NativeFileStamp>, DomainError> {
    match fs::metadata(path) {
        Ok(metadata) => {
            let modified_nanos = metadata
                .modified()
                .map_err(|error| read_error(path, error))?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            Ok(Some(NativeFileStamp {
                len: metadata.len(),
                modified_nanos,
            }))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(read_error(path, error)),
    }
}

/// The section texts as stored, in [`SECTION_FILES`] order, with their digests.
#[derive(Clone)]
pub(super) struct StoredSections {
    texts: [Vec<u8>; 5],
    digests: [[u8; 32]; 5],
}

pub(super) type SectionFileStamps = [Option<NativeFileStamp>; 5];

pub(super) fn read_section_stamps(root: &Path) -> Result<SectionFileStamps, DomainError> {
    let mut stamps: SectionFileStamps = [None; 5];
    for (stamp, name) in stamps.iter_mut().zip(SECTION_FILES) {
        *stamp = optional_file_stamp(&root.join(name))?;
    }
    Ok(stamps)
}

impl StoredSections {
    /// Reads the files as they are, without normalizing; a missing file reads as empty.
    pub(super) fn read(root: &Path) -> Result<Self, DomainError> {
        let mut texts: [Vec<u8>; 5] = Default::default();
        for (text, name) in texts.iter_mut().zip(SECTION_FILES) {
            let path = root.join(name);
            match fs::read(&path) {
                Ok(bytes) => *text = bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(read_error(&path, error)),
            }
        }
        Ok(Self::new(texts))
    }

    fn new(texts: [Vec<u8>; 5]) -> Self {
        let digests = texts.each_ref().map(|text| Sha256::digest(text).into());
        Self { texts, digests }
    }

    /// The hash of the section hashes, so that a commit rehashes only the sections it changes.
    pub(super) fn revision(&self) -> UserSettingsRevision {
        let mut hasher = Sha256::new();
        for digest in &self.digests {
            hasher.update(digest);
        }
        UserSettingsRevision {
            hash_algorithm: REVISION_ALGORITHM.into(),
            settings_hash: hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        }
    }
}

/// Legacy fields in the core file take precedence over their section files during migration.
pub(super) fn load_user(
    root: &Path,
    defaults: &DefaultSections,
) -> Result<StoredUserSettings, DomainError> {
    let mut texts = <[Vec<u8>; 5]>::default();
    let core;
    (texts[CORE], core) = read_section(root, CORE, defaults)?;
    let mut sections = UserSettingsSections::split(core)
        .map_err(json_error)?
        .into_files();
    let mut migrated = false;
    for index in 0..CORE {
        if sections[index].is_empty() {
            (texts[index], sections[index]) = read_section(root, index, defaults)?;
        } else {
            texts[index] = sections[index].to_vec();
            persist_changed_blocking(&root.join(SECTION_FILES[index]), &texts[index])?;
            migrated = true;
        }
    }
    if migrated {
        texts[CORE] = sections[CORE].to_vec();
        persist_bytes_file_blocking(&root.join(SECTION_FILES[CORE]), &texts[CORE])?;
    }
    let mut settings = UserSettingsSections::from_files(sections)
        .into_settings()
        .map_err(json_error)?;
    repair(&mut settings);
    Ok(StoredUserSettings {
        settings,
        revision: StoredSections::new(texts).revision(),
    })
}

/// Everything that can reject the replacement runs before the first file changes.
pub(super) fn replace_user(
    root: &Path,
    mut settings: JsonDocument,
    mut stored: StoredSections,
) -> Result<(SettingsCommitResult, StoredSections), DomainError> {
    let personas = take_personas(&mut settings)?.unwrap_or_default();
    repair(&mut settings);
    let sections = UserSettingsSections::split(settings)
        .map_err(json_error)?
        .into_files();
    for (index, section) in sections.iter().enumerate() {
        let text = section.to_vec();
        if text != stored.texts[index] {
            persist_bytes_file_blocking(&root.join(SECTION_FILES[index]), &text)?;
            stored.digests[index] = Sha256::digest(&text).into();
            stored.texts[index] = text;
        }
    }
    let revision = stored.revision();
    Ok((SettingsCommitResult { revision, personas }, stored))
}

/// Rejects a core settings file that a load could not split, without changing it.
pub(super) fn validate_core(root: &Path) -> Result<(), DomainError> {
    let path = root.join(SECTION_FILES[CORE]);
    let text = match fs::read(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(read_error(&path, error)),
    };
    JsonDocument::parse(&text)
        .and_then(UserSettingsSections::split)
        .map(drop)
        .map_err(|error| {
            DomainError::InvalidData(format!("Invalid settings {}: {error}", path.display()))
        })
}

pub(super) fn reset_user(
    root: &Path,
    defaults: &DefaultSections,
    disabled_extensions: &[String],
) -> Result<(), DomainError> {
    let default_files = defaults.files()?;
    let mut sections = UserSettingsSections::from_files(
        default_files
            .each_ref()
            .map(|text| JsonDocument::parse(text).expect("default sections are JSON objects")),
    );
    let extension_settings = sections
        .core
        .object_entry(&["extension_settings"])
        .map_err(json_error)?;
    let mut disabled = match extension_settings
        .get(&["disabledExtensions"])
        .map_err(json_error)?
    {
        Some(Value::Array(names)) => names,
        _ => Vec::new(),
    };
    for name in disabled_extensions {
        let name = Value::String(name.clone());
        if !disabled.contains(&name) {
            disabled.push(name);
        }
    }
    extension_settings.set("disabledExtensions", &Value::Array(disabled));
    sections.layout.set("firstRun", &Value::Bool(false));

    for (name, section) in SECTION_FILES.into_iter().zip(sections.into_files()) {
        if name != PERSONA_STATE_FILE {
            persist_changed_blocking(&root.join(name), &section.to_vec())?;
        }
    }
    Ok(())
}

fn repair(settings: &mut JsonDocument) {
    let report = repair_prompt_manager_settings(settings);
    if report.changed() {
        tracing::warn!("Repaired SillyTavern PromptManager settings: {report}");
    }
}

/// Preserve corrupt section files before restoring their defaults.
fn read_section(
    root: &Path,
    index: usize,
    defaults: &DefaultSections,
) -> Result<(Vec<u8>, JsonDocument), DomainError> {
    let path = root.join(SECTION_FILES[index]);
    match fs::read(&path) {
        Ok(stored) => match JsonDocument::parse(&stored) {
            Ok(section) => return Ok((stored, section)),
            Err(error) => {
                let default_text = &defaults.files()?[index];
                replace_corrupt(
                    &path,
                    &format!("Invalid settings {}: {error}", path.display()),
                    default_text,
                )?;
                let text = default_text.clone();
                let section =
                    JsonDocument::parse(&text).expect("default sections are JSON objects");
                return Ok((text, section));
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let default_text = &defaults.files()?[index];
            persist_bytes_file_blocking(&path, default_text)?;
            let text = default_text.clone();
            let section = JsonDocument::parse(&text).expect("default sections are JSON objects");
            return Ok((text, section));
        }
        Err(error) => return Err(read_error(&path, error)),
    }
}

pub(super) fn load_native(
    root: &Path,
    initial_settings: &TauriTavernSettings,
) -> Result<TauriTavernSettings, DomainError> {
    let path = root.join(NATIVE_FILE);
    let mut defaults = serde_json::to_value(initial_settings).map_err(json_error)?;
    defaults
        .as_object_mut()
        .expect("settings object")
        .remove("dynamic_theme");
    let stored = read_optional::<Value>(&path)?;
    let missing_core = stored.is_none();
    let mut value = stored.unwrap_or(defaults);
    let legacy_theme = value
        .as_object_mut()
        .and_then(|map| map.remove("dynamic_theme"));
    let mut settings =
        TauriTavernSettings::from_json_value_with_compat(value.clone()).map_err(json_error)?;
    let theme_path = root.join(DYNAMIC_THEME_FILE);
    if let Some(legacy) = &legacy_theme {
        persist_changed_blocking(&theme_path, &pretty_json(legacy)?)?;
    }
    settings.dynamic_theme = load_or_default(&theme_path, &DynamicThemeSettings::default())?;
    if missing_core || legacy_theme.is_some() {
        persist_json_file_blocking(&path, &value)?;
    }
    Ok(settings)
}

pub(super) fn save_native(root: &Path, settings: &TauriTavernSettings) -> Result<(), DomainError> {
    for (name, text) in native_files(settings)? {
        persist_changed_blocking(&root.join(name), &text)?;
    }
    Ok(())
}

pub(super) fn reset_native(root: &Path, settings: &TauriTavernSettings) -> Result<(), DomainError> {
    for (name, text) in native_files(settings)? {
        let path = root.join(name);
        if let Some(kept) = replace_keeping_original_blocking(&path, KeptOriginal::SafeMode, &text)?
        {
            tracing::info!("Safe mode kept {name} as {}", kept.display());
        }
    }
    Ok(())
}

fn native_files(settings: &TauriTavernSettings) -> Result<[(&str, Vec<u8>); 2], DomainError> {
    let mut core = serde_json::to_value(settings).map_err(json_error)?;
    let theme = core
        .as_object_mut()
        .expect("settings object")
        .remove("dynamic_theme")
        .expect("dynamic theme field");
    Ok([
        (DYNAMIC_THEME_FILE, pretty_json(&theme)?),
        (NATIVE_FILE, pretty_json(&core)?),
    ])
}

fn pretty_json(value: &impl Serialize) -> Result<Vec<u8>, DomainError> {
    serde_json::to_vec_pretty(value).map_err(json_error)
}

fn read_optional<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, DomainError> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(read_error(path, error)),
    };
    serde_json::from_reader(std::io::BufReader::new(file))
        .map(Some)
        .map_err(|error| {
            DomainError::InvalidData(format!("Invalid settings {}: {error}", path.display()))
        })
}

fn load_or_default<T: DeserializeOwned + Serialize + Clone>(
    path: &Path,
    defaults: &T,
) -> Result<T, DomainError> {
    match read_optional(path) {
        Ok(Some(value)) => return Ok(value),
        Ok(None) => persist_json_file_blocking(path, defaults)?,
        Err(DomainError::InvalidData(error)) => {
            replace_corrupt(path, &error, &pretty_json(defaults)?)?
        }
        Err(error) => return Err(error),
    }
    Ok(defaults.clone())
}

fn replace_corrupt(path: &Path, error: &str, defaults: &[u8]) -> Result<(), DomainError> {
    if let Some(kept) = replace_keeping_original_blocking(path, KeptOriginal::Corrupt, defaults)? {
        tracing::error!(
            target: tt_contracts::observability::USER_VISIBLE_ERROR,
            "{error}; original saved at {}; restoring this settings section to defaults",
            kept.display(),
        );
    }
    Ok(())
}

fn read_error(path: &Path, error: std::io::Error) -> DomainError {
    DomainError::InternalError(format!(
        "Failed to read settings {}: {error}",
        path.display()
    ))
}

fn json_error(error: serde_json::Error) -> DomainError {
    DomainError::InvalidData(format!("Invalid settings: {error}"))
}
