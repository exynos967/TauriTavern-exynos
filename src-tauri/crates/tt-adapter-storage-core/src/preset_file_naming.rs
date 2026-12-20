use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, Visitor};
use tokio::fs;

use crate::file_system::list_files_with_extension_blocking;
use crate::sillytavern_sorting::sort_paths_by_file_name_sillytavern_name;
use tt_domain::errors::DomainError;
use tt_domain::models::filename::sanitize_filename;

#[derive(Debug, Clone)]
pub struct NamedPresetFile {
    #[cfg(test)]
    path: PathBuf,
    pub name: String,
    pub(crate) raw_content: String,
    is_canonical: bool,
}

#[derive(Debug, Clone)]
pub struct PresetFilePaths {
    logical_name: String,
    canonical: PathBuf,
    legacy: PathBuf,
}

impl PresetFilePaths {
    pub fn new(logical_name: &str, directory: &Path, extension: &str) -> Result<Self, DomainError> {
        let canonical_stem = canonical_preset_file_stem(logical_name)?;
        #[allow(deprecated)]
        let legacy_stem = legacy_preset_file_stem(logical_name);

        Ok(Self {
            logical_name: logical_name.to_string(),
            canonical: directory.join(format!("{canonical_stem}{extension}")),
            legacy: directory.join(format!("{legacy_stem}{extension}")),
        })
    }

    #[cfg(test)]
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical
    }

    #[cfg(test)]
    #[deprecated(
        note = "Legacy preset filename compatibility path. Remove after migration window."
    )]
    pub(crate) fn legacy_path(&self) -> &Path {
        &self.legacy
    }

    pub fn resolve_existing(&self) -> Result<Option<PathBuf>, DomainError> {
        let canonical_exists = self.canonical.exists();
        let legacy_exists = self.legacy != self.canonical && self.legacy.exists();

        match (canonical_exists, legacy_exists) {
            (true, true) => Err(DomainError::InvalidData(format!(
                "Conflicting preset files exist for '{}': '{}' and '{}'",
                self.logical_name,
                self.canonical.display(),
                self.legacy.display()
            ))),
            (true, false) => Ok(Some(self.canonical.clone())),
            (false, true) => Ok(Some(self.legacy.clone())),
            (false, false) => Ok(None),
        }
    }

    pub async fn prepare_for_save(&self) -> Result<PathBuf, DomainError> {
        let canonical_exists = self.canonical.exists();
        let legacy_exists = self.legacy != self.canonical && self.legacy.exists();

        match (canonical_exists, legacy_exists) {
            (true, true) => Err(DomainError::InvalidData(format!(
                "Conflicting preset files exist for '{}': '{}' and '{}'",
                self.logical_name,
                self.canonical.display(),
                self.legacy.display()
            ))),
            (true, false) | (false, false) => Ok(self.canonical.clone()),
            (false, true) => {
                fs::rename(&self.legacy, &self.canonical)
                    .await
                    .map_err(|error| {
                        DomainError::InternalError(format!(
                            "Failed to migrate deprecated preset path '{}' -> '{}': {}",
                            self.legacy.display(),
                            self.canonical.display(),
                            error
                        ))
                    })?;
                Ok(self.canonical.clone())
            }
        }
    }
}

pub(crate) fn canonical_preset_file_stem(logical_name: &str) -> Result<String, DomainError> {
    let sanitized = sanitize_filename(logical_name);

    if sanitized.is_empty() {
        return Err(DomainError::InvalidData(format!(
            "Preset name is invalid for filesystem storage: '{}'",
            logical_name
        )));
    }

    Ok(sanitized)
}

#[deprecated(note = "Legacy preset filename compatibility path. Remove after migration window.")]
pub(crate) fn legacy_preset_file_stem(logical_name: &str) -> String {
    logical_name
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            ch if ch.is_alphanumeric() || ch == '-' || ch == '_' || ch == '.' || ch == ' ' => ch,
            _ => '_',
        })
        .collect::<String>()
        .trim()
        .to_string()
}

pub async fn load_named_preset_files(dir: &Path) -> Result<Vec<NamedPresetFile>, DomainError> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || load_named_preset_files_blocking(&dir))
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Preset loading task failed: {error}"))
        })?
}

/// Strictly loads legacy preset files from `dir` for first-time SQLite migration.
///
/// Unlike [`load_named_preset_files`], only `ErrorKind::NotFound` on `dir` is treated as empty;
/// any non-directory path, directory scan I/O error, or file read I/O error fails fast with
/// [`DomainError::InternalError`]. Only permanently malformed file contents (invalid UTF-8,
/// malformed JSON, or unresolvable duplicate logical names) are collected as skip diagnostics.
pub(crate) async fn load_named_preset_files_strict_io(
    dir: &Path,
) -> Result<(Vec<NamedPresetFile>, Vec<String>), DomainError> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || load_named_preset_files_strict_io_blocking(&dir))
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Preset loading task failed: {error}"))
        })?
}

fn load_named_preset_files_strict_io_blocking(
    dir: &Path,
) -> Result<(Vec<NamedPresetFile>, Vec<String>), DomainError> {
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(DomainError::InternalError(format!(
                "Preset directory path '{}' exists but is not a directory",
                dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to inspect preset directory '{}': {error}",
                dir.display()
            )));
        }
    }

    let dir_entries = std::fs::read_dir(dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read preset directory '{}': {error}",
            dir.display()
        ))
    })?;

    let mut files = Vec::new();
    for entry in dir_entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read entry in preset directory '{}': {error}",
                dir.display()
            ))
        })?;
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == "json") {
            continue;
        }
        let file_type = entry.file_type().map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to inspect entry type for '{}': {error}",
                path.display()
            ))
        })?;
        let is_file = if file_type.is_file() {
            true
        } else if file_type.is_symlink() {
            std::fs::metadata(&path)
                .map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to resolve symlink preset '{}': {error}",
                        path.display()
                    ))
                })?
                .is_file()
        } else {
            false
        };
        if is_file {
            files.push(path);
        }
    }

    sort_paths_by_file_name_sillytavern_name(&mut files)?;

    let mut entries: Vec<NamedPresetFile> = Vec::new();
    let mut indices = HashMap::<String, usize>::new();
    let mut skipped: Vec<String> = Vec::new();

    for path in files {
        let entry = match read_named_preset_file_blocking(&path) {
            Ok(entry) => entry,
            Err(DomainError::InvalidData(reason)) => {
                skipped.push(reason);
                continue;
            }
            Err(error) => return Err(error),
        };

        if let Some(existing_index) = indices.get(&entry.name).copied() {
            match (entries[existing_index].is_canonical, entry.is_canonical) {
                (true, false) => {}
                (false, true) => entries[existing_index] = entry,
                _ => skipped.push(format!(
                    "name '{}' is already used by another file: {}",
                    entry.name,
                    path.display()
                )),
            }
        } else {
            indices.insert(entry.name.clone(), entries.len());
            entries.push(entry);
        }
    }

    Ok((entries, skipped))
}

fn load_named_preset_files_blocking(dir: &Path) -> Result<Vec<NamedPresetFile>, DomainError> {
    let mut files = list_files_with_extension_blocking(dir, "json")?;
    sort_paths_by_file_name_sillytavern_name(&mut files)?;

    let mut entries: Vec<NamedPresetFile> = Vec::new();
    let mut indices = HashMap::<String, usize>::new();

    for path in files {
        let entry = match read_named_preset_file_blocking(&path) {
            Ok(entry) => entry,
            Err(error) => {
                report_skipped_preset(error);
                continue;
            }
        };

        if let Some(existing_index) = indices.get(&entry.name).copied() {
            match (entries[existing_index].is_canonical, entry.is_canonical) {
                (true, false) => {}
                (false, true) => entries[existing_index] = entry,
                _ => report_skipped_preset(format_args!(
                    "name '{}' is already used by another file: {}",
                    entry.name,
                    path.display()
                )),
            }
        } else {
            indices.insert(entry.name.clone(), entries.len());
            entries.push(entry);
        }
    }

    Ok(entries)
}

#[derive(Default)]
struct OptionalStringField(Option<String>);

impl<'de> Deserialize<'de> for OptionalStringField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OptionalStringVisitor;

        impl<'de> Visitor<'de> for OptionalStringVisitor {
            type Value = OptionalStringField;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(OptionalStringField(Some(value.to_owned())))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(OptionalStringField(Some(value)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptionalStringField(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptionalStringField(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptionalStringField(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptionalStringField(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptionalStringField(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptionalStringField(None))
            }

            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                d.deserialize_any(self)
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptionalStringField(None))
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptionalStringField(None))
            }
        }

        deserializer.deserialize_any(OptionalStringVisitor)
    }
}

#[derive(Deserialize)]
struct PresetNameOnly {
    #[serde(default)]
    name: OptionalStringField,
}

pub(crate) fn read_named_preset_file_blocking(path: &Path) -> Result<NamedPresetFile, DomainError> {
    let file_stem = path.file_stem().and_then(OsStr::to_str).ok_or_else(|| {
        DomainError::InvalidData(format!(
            "Preset file name is not valid UTF-8: '{}'",
            path.display()
        ))
    })?;
    let bytes = std::fs::read(path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read preset file '{}': {}",
            path.display(),
            error
        ))
    })?;
    let raw_content = String::from_utf8(bytes).map_err(|error| {
        DomainError::InvalidData(format!(
            "Preset file '{}' is not valid UTF-8: {}",
            path.display(),
            error
        ))
    })?;
    let header: PresetNameOnly = serde_json::from_str(&raw_content).map_err(|error| {
        DomainError::InvalidData(format!(
            "Invalid preset JSON in '{}': {}",
            path.display(),
            error
        ))
    })?;
    let name = preset_name(file_stem, header.name.0.as_deref());
    let is_canonical = canonical_preset_file_stem(&name).is_ok_and(|stem| stem == file_stem);

    Ok(NamedPresetFile {
        #[cfg(test)]
        path: path.to_path_buf(),
        name,
        raw_content,
        is_canonical,
    })
}

fn report_skipped_preset(reason: impl std::fmt::Display) {
    tracing::error!(
        target: tt_contracts::observability::USER_VISIBLE_ERROR,
        "Skipped preset: {reason}"
    );
}

fn preset_name(file_stem: &str, name: Option<&str>) -> String {
    name.filter(|name| !name.trim().is_empty())
        .unwrap_or(file_stem)
        .to_string()
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::{
        PresetFilePaths, canonical_preset_file_stem, legacy_preset_file_stem,
        load_named_preset_files,
    };
    use tt_domain::errors::DomainError;

    #[test]
    fn canonical_stem_matches_upstream_unicode_behavior() {
        assert_eq!(
            canonical_preset_file_stem("【明月青秋】").expect("valid stem"),
            "【明月青秋】"
        );
        assert_eq!(
            canonical_preset_file_stem("name/with\\unsafe:chars").expect("valid stem"),
            "namewithunsafechars"
        );
        assert_eq!(
            canonical_preset_file_stem("name*with?more\"unsafe<chars>").expect("valid stem"),
            "namewithmoreunsafechars"
        );
        assert_eq!(
            canonical_preset_file_stem(" test:/name?.png. ").expect("valid stem"),
            " testname.png"
        );
        assert_eq!(
            canonical_preset_file_stem("emoji😀【名】").expect("valid stem"),
            "emoji😀【名】"
        );
    }

    #[test]
    fn canonical_stem_rejects_reserved_windows_names() {
        assert!(canonical_preset_file_stem("CON").is_err());
        assert!(canonical_preset_file_stem("NUL.txt").is_err());
        assert!(canonical_preset_file_stem("  .  ").is_err());
    }

    #[test]
    fn legacy_stem_keeps_buggy_underscore_behavior() {
        #[allow(deprecated)]
        let legacy = legacy_preset_file_stem("【明月青秋】");
        assert_eq!(legacy, "_明月青秋_");
    }

    #[tokio::test]
    async fn prepare_for_save_migrates_deprecated_legacy_path() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let paths = PresetFilePaths::new("【明月青秋】", temp.path(), ".json").expect("paths");
        #[allow(deprecated)]
        let legacy = paths.legacy_path().to_path_buf();
        tokio::fs::write(&legacy, r#"{"name":"【明月青秋】"}"#)
            .await
            .expect("write legacy file");

        let canonical = paths.prepare_for_save().await.expect("prepare for save");

        assert_eq!(canonical, paths.canonical_path());
        assert!(canonical.exists());
        assert!(!legacy.exists());
    }

    #[tokio::test]
    async fn prepare_for_save_rejects_conflicting_canonical_and_deprecated_legacy_paths() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let paths = PresetFilePaths::new("【明月青秋】", temp.path(), ".json").expect("paths");
        #[allow(deprecated)]
        let legacy = paths.legacy_path().to_path_buf();
        tokio::fs::write(paths.canonical_path(), r#"{"name":"【明月青秋】"}"#)
            .await
            .expect("write canonical file");
        tokio::fs::write(&legacy, r#"{"name":"【明月青秋】"}"#)
            .await
            .expect("write legacy file");

        let error = paths
            .prepare_for_save()
            .await
            .expect_err("conflicting files should fail");

        assert!(matches!(error, DomainError::InvalidData(_)));
    }

    #[tokio::test]
    async fn load_named_preset_files_prefers_canonical_over_deprecated_legacy() {
        let temp = tempfile::tempdir().expect("create temp dir");
        tokio::fs::write(
            temp.path().join("_明月青秋_.json"),
            r#"{"name":"【明月青秋】","temperature":0.1}"#,
        )
        .await
        .expect("write legacy preset");
        tokio::fs::write(
            temp.path().join("【明月青秋】.json"),
            r#"{"name":"【明月青秋】","temperature":0.9}"#,
        )
        .await
        .expect("write canonical preset");

        let entries = load_named_preset_files(temp.path())
            .await
            .expect("load preset files");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "【明月青秋】");
        assert!(entries[0].is_canonical);
        assert_eq!(entries[0].path, temp.path().join("【明月青秋】.json"));
    }

    #[tokio::test]
    async fn load_named_preset_files_skips_files_that_cannot_be_presets() {
        let temp = tempfile::tempdir().expect("create temp dir");
        for (file, content) in [
            ("Broken.json", "{"),
            ("First.json", r#"{"name":"Shared"}"#),
            ("Second.json", r#"{"name":"Shared"}"#),
            ("Valid.json", r#"{"temperature":0.5}"#),
        ] {
            tokio::fs::write(temp.path().join(file), content)
                .await
                .expect("write preset");
        }

        let entries = load_named_preset_files(temp.path())
            .await
            .expect("load preset files");

        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.name.as_str(), entry.path.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("Shared", temp.path().join("First.json")),
                ("Valid", temp.path().join("Valid.json")),
            ]
        );
    }

    #[tokio::test]
    async fn load_named_preset_files_falls_back_to_file_stem_without_embedded_name() {
        let temp = tempfile::tempdir().expect("create temp dir");
        tokio::fs::write(
            temp.path().join("Plain Preset.json"),
            r#"{"temperature":0.5}"#,
        )
        .await
        .expect("write preset");

        let entries = load_named_preset_files(temp.path())
            .await
            .expect("load preset files");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Plain Preset");
        assert!(entries[0].is_canonical);
    }
}
