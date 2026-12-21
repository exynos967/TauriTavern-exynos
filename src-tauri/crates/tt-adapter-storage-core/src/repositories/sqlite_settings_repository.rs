use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::commit_stage::{CommitSessions, PageGeneration};
use crate::file_system::list_files_with_extension_blocking;
use crate::preset_file_naming::load_named_preset_files;
use crate::repositories::settings_fields::{
    UserSettingsSections, read_legacy_flat_tauritavern_settings,
};
use crate::repositories::sqlite_preset_repository::{
    ALL_PRESET_TYPES, META_LEGACY_PRESETS_MIGRATED, preset_type_db_key, preset_type_from_db_key,
};
use crate::sillytavern_sorting::{
    compare_js_default, compare_sillytavern_name, sort_paths_by_file_name_js_default,
    sort_strings_sillytavern_name,
};
use crate::sqlite::migration::{finalize_sha256_hex, sha256_hex};
use crate::sqlite::{SqliteLibrary, exec, map_sqlite_error, now_epoch_ms, query_vec};
use tt_contracts::byte_commit::CommitBegin;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::{Personas, take_personas};
use tt_domain::models::preset::PresetType;
use tt_domain::models::settings::repair::repair_prompt_manager_settings;
use tt_domain::models::settings::revision::{
    GlobalVariablesUpdate, GlobalVariablesWriteResult, SettingsRevisionTransition,
    UserSettingsRevision, try_apply_global_variable_ops, validate_variable_payload_size,
};
use tt_domain::models::settings::{
    ChatBackupSettings, DynamicThemeSettings, SettingsSnapshot, TauriTavernSettings,
};
use tt_ports::repositories::settings_repository::{
    PresetsSettingsSnapshot, SettingsAggregateSignature, SettingsCommitResult, SettingsRepository,
    StoredUserSettings,
};

const REVISION_ALGORITHM: &str = "tt-user-settings-sections-sha256-v2";
const SECTION_KEYS: [&str; 5] = ["appearance", "presets", "layout", "persona_state", "core"];
const PERSONA_STATE_INDEX: usize = 3;
const CORE_INDEX: usize = 4;
const LEGACY_TEMPLATE_GLOBAL_VARS_KEY: &str = "template_global_vars";
const MAX_SETTINGS_SNAPSHOTS: i64 = 50;

const FS_PRESET_DIRECTORIES: &[&str] = &[
    "KoboldAI Settings",
    "NovelAI Settings",
    "OpenAI Settings",
    "TextGen Settings",
    "movingUI",
    "instruct",
    "context",
    "sysprompt",
    "reasoning",
];

type DefaultSettingsLoader = Arc<dyn Fn() -> Result<JsonDocument, DomainError> + Send + Sync>;
type GlobalVariablesMap = serde_json::Map<String, Value>;

struct SqlitePresetSnapshotRow {
    preset_type: String,
    name: String,
    raw_json: String,
    revision: i64,
}

struct DefaultSections {
    loader: Option<DefaultSettingsLoader>,
    sections: OnceLock<Result<[Vec<u8>; 5], String>>,
}

impl DefaultSections {
    fn new(defaults: JsonDocument) -> Self {
        let split = UserSettingsSections::split(defaults)
            .expect("bundled default settings split into sections");
        let cell = OnceLock::new();
        let _ = cell.set(Ok(split.into_files().map(|section| section.to_vec())));
        Self {
            loader: None,
            sections: cell,
        }
    }

    fn lazy(loader: DefaultSettingsLoader) -> Self {
        Self {
            loader: Some(loader),
            sections: OnceLock::new(),
        }
    }

    fn files(&self) -> Result<&[Vec<u8>; 5], DomainError> {
        let result = self.sections.get_or_init(|| {
            let loader = self.loader.as_ref().expect("lazy default loader");
            let doc = loader().map_err(|e| e.to_string())?;
            let split = UserSettingsSections::split(doc)
                .map_err(|e| format!("bundled default settings split failed: {e}"))?;
            Ok(split.into_files().map(|section| section.to_vec()))
        });
        result
            .as_ref()
            .map_err(|msg| DomainError::InternalError(msg.clone()))
    }
}

pub struct SqliteSettingsRepository {
    library: Arc<SqliteLibrary>,
    /// `default-user/` directory for reading filesystem-backed preset directories and User Avatars.
    user_dir: PathBuf,
    commit_sessions: CommitSessions<Option<UserSettingsRevision>>,
    default_sections: Arc<DefaultSections>,
    initial_settings: TauriTavernSettings,
}

impl SqliteSettingsRepository {
    pub fn new(
        library: Arc<SqliteLibrary>,
        user_dir: PathBuf,
        default_user_settings: JsonDocument,
        initial_settings: TauriTavernSettings,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        Self::from_default_sections(
            library,
            user_dir,
            Arc::new(DefaultSections::new(default_user_settings)),
            initial_settings,
            page,
            max_frame_bytes,
        )
    }

    pub fn with_default_loader(
        library: Arc<SqliteLibrary>,
        user_dir: PathBuf,
        default_loader: DefaultSettingsLoader,
        initial_settings: TauriTavernSettings,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        Self::from_default_sections(
            library,
            user_dir,
            Arc::new(DefaultSections::lazy(default_loader)),
            initial_settings,
            page,
            max_frame_bytes,
        )
    }

    fn from_default_sections(
        library: Arc<SqliteLibrary>,
        user_dir: PathBuf,
        default_sections: Arc<DefaultSections>,
        initial_settings: TauriTavernSettings,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        Self {
            commit_sessions: CommitSessions::with_memory_buffer(
                user_dir.join(".staging").join("settings"),
                page,
                max_frame_bytes,
                usize::try_from(max_frame_bytes).unwrap_or(4 * 1024 * 1024),
            ),
            library,
            user_dir,
            default_sections,
            initial_settings,
        }
    }

    pub async fn cleanup_orphaned_commit_staging(&self) {
        self.commit_sessions.cleanup_orphans().await;
    }

    pub const GLOBAL_VARIABLES_NATIVE_KEY: &'static str = "global_variables_v1";

    fn section_index(name: &str) -> Option<usize> {
        SECTION_KEYS.iter().position(|&key| key == name)
    }

    fn compute_revision(texts: &[Vec<u8>; 5]) -> UserSettingsRevision {
        let mut digests = [0u8; 32 * 5];
        let (slots, _) = digests.as_chunks_mut::<32>();
        for (slot, text) in slots.iter_mut().zip(texts) {
            slot.copy_from_slice(&Sha256::digest(text));
        }
        UserSettingsRevision {
            hash_algorithm: REVISION_ALGORITHM.into(),
            settings_hash: sha256_hex(&digests),
        }
    }

    fn compute_section_hashes(texts: &[Vec<u8>; 5]) -> BTreeMap<String, String> {
        SECTION_KEYS
            .iter()
            .zip(texts)
            .map(|(key, text)| ((*key).to_string(), sha256_hex(text)))
            .collect()
    }

    /// Removes `extension_settings.variables.global` from `doc` without perturbing unrelated
    /// keys or raw escapes, returning the extracted map if a non-null global map was present.
    pub fn strip_global_variables_from_doc(
        doc: &mut JsonDocument,
    ) -> Result<Option<serde_json::Map<String, Value>>, DomainError> {
        if !doc
            .get_raw("extension_settings")
            .is_some_and(|raw| raw.get().contains("\"variables\""))
        {
            return Ok(None);
        }
        let Some(variables) = doc
            .object_mut(&["extension_settings", "variables"])
            .map_err(|e| DomainError::InvalidData(format!("Invalid variable settings: {e}")))?
        else {
            return Ok(None);
        };
        if variables.get_raw("global").is_none() {
            return Ok(None);
        }
        let extracted = variables
            .get::<Option<serde_json::Map<String, Value>>>(&["global"])
            .map_err(|e| DomainError::InvalidData(format!("Invalid global variables: {e}")))?
            .flatten();
        variables.remove("global");
        Ok(extracted)
    }

    /// Merges the authoritative decoupled global variables map into `extension_settings.variables.global`.
    pub fn merge_global_variables_into_doc(
        doc: &mut JsonDocument,
        vars: &serde_json::Map<String, Value>,
    ) -> Result<(), DomainError> {
        doc.object_entry(&["extension_settings", "variables"])
            .map_err(|e| DomainError::InvalidData(format!("Invalid variable settings: {e}")))?
            .set("global", &Value::Object(vars.clone()));
        Ok(())
    }

    /// Reads the authoritative decoupled `global_variables_v1` row (and its `updated_at_ms`),
    /// returning `Ok(None)` when the row has not been created yet.
    pub fn read_global_variables_entry_on_conn(
        conn: &rusqlite::Connection,
    ) -> Result<Option<(GlobalVariablesMap, i64)>, DomainError> {
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
                [Self::GLOBAL_VARIABLES_NATIVE_KEY],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| map_sqlite_error("Read decoupled global variables", e))?;
        match row {
            Some((raw, updated_at_ms)) => {
                let vars: serde_json::Map<String, Value> =
                    serde_json::from_str(&raw).map_err(|e| {
                        DomainError::InvalidData(format!("Invalid global variables: {e}"))
                    })?;
                Ok(Some((vars, updated_at_ms)))
            }
            None => Ok(None),
        }
    }

    /// Reads the authoritative global variables map and its `updated_at_ms` using the unified
    /// 3-tier precedence across normal reads, ZIP backup export, and sync projection:
    /// 1. `native_settings['global_variables_v1']` (strictly authoritative even when `{}`)
    /// 2. Non-empty `extension_settings.variables.global` in `settings_sections['core']`
    /// 3. Legacy `native_settings['template_global_vars']`
    /// 4. Empty `extension_settings.variables.global: {}` in `settings_sections['core']`
    pub fn read_authoritative_global_variables_on_conn(
        conn: &rusqlite::Connection,
    ) -> Result<Option<(GlobalVariablesMap, i64)>, DomainError> {
        if let Some(entry) = Self::read_global_variables_entry_on_conn(conn)? {
            return Ok(Some(entry));
        }
        let legacy_core: Option<(String, i64)> = conn
            .query_row(
                "SELECT raw_json, updated_at_ms FROM settings_sections WHERE section = 'core'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| map_sqlite_error("Read legacy core global variables", e))?;
        let mut empty_core_fallback: Option<(GlobalVariablesMap, i64)> = None;
        if let Some((raw_core, core_ts)) = legacy_core {
            let doc = JsonDocument::parse(raw_core.as_bytes())
                .map_err(|e| DomainError::InvalidData(format!("Invalid core settings: {e}")))?;
            if let Some(vars) = doc
                .get::<Option<serde_json::Map<String, Value>>>(&[
                    "extension_settings",
                    "variables",
                    "global",
                ])
                .map_err(|e| DomainError::InvalidData(format!("Invalid global variables: {e}")))?
                .flatten()
            {
                if !vars.is_empty() {
                    return Ok(Some((vars, core_ts)));
                }
                empty_core_fallback = Some((vars, core_ts));
            }
        }
        let legacy_template: Option<(String, i64)> = conn
            .query_row(
                "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
                [LEGACY_TEMPLATE_GLOBAL_VARS_KEY],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| map_sqlite_error("Read legacy template global variables", e))?;
        if let Some((raw, template_ts)) = legacy_template {
            let vars: serde_json::Map<String, Value> = serde_json::from_str(&raw).map_err(|e| {
                DomainError::InvalidData(format!("Invalid legacy global variables: {e}"))
            })?;
            return Ok(Some((vars, template_ts)));
        }
        Ok(empty_core_fallback)
    }

    /// Reads the authoritative global variables map with transparent fallback to legacy
    /// `settings_sections.core` / `template_global_vars` before lazy migration runs.
    pub fn read_global_variables_on_conn(
        conn: &rusqlite::Connection,
    ) -> Result<serde_json::Map<String, Value>, DomainError> {
        Ok(Self::read_authoritative_global_variables_on_conn(conn)?
            .map(|(vars, _)| vars)
            .unwrap_or_default())
    }

    /// Persists the authoritative decoupled global variables map into `native_settings` without
    /// modifying `settings_sections.core` or altering settings section hashes.
    pub fn write_global_variables_raw_in_tx(
        tx: &rusqlite::Transaction<'_>,
        vars: &serde_json::Map<String, Value>,
        now: i64,
    ) -> Result<(), DomainError> {
        validate_variable_payload_size(vars)?;
        let raw = serde_json::to_string(vars)
            .map_err(|e| DomainError::InvalidData(format!("Serialize global variables: {e}")))?;
        write_native_setting(
            tx,
            Self::GLOBAL_VARIABLES_NATIVE_KEY,
            &raw,
            now,
            "Persist decoupled global variables",
        )?;
        Self::clear_legacy_globals(tx)?;
        Ok(())
    }

    fn read_stored_texts(conn: &rusqlite::Connection) -> Result<[Vec<u8>; 5], DomainError> {
        let mut stmt = conn
            .prepare_cached("SELECT section, raw_json FROM settings_sections")
            .map_err(|e| map_sqlite_error("Prepare read settings_sections", e))?;
        let mut by_key = BTreeMap::<String, Vec<u8>>::new();
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| map_sqlite_error("Query settings_sections", e))?;
        for row in rows {
            let (section, raw) =
                row.map_err(|e| map_sqlite_error("Read settings_section row", e))?;
            by_key.insert(section, raw.into_bytes());
        }
        let mut texts: [Vec<u8>; 5] = Default::default();
        for (idx, key) in SECTION_KEYS.iter().enumerate() {
            if let Some(bytes) = by_key.remove(*key) {
                texts[idx] = bytes;
            }
        }
        Ok(texts)
    }

    fn persist_section_in_tx(
        tx: &rusqlite::Transaction<'_>,
        section_key: &str,
        bytes: &[u8],
        now: i64,
    ) -> Result<(), DomainError> {
        let text = std::str::from_utf8(bytes).map_err(|e| {
            DomainError::InvalidData(format!("Settings section invalid UTF-8: {e}"))
        })?;
        let digest = sha256_hex(bytes);
        tx.execute(
            "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![section_key, text, digest, now],
        )
        .map_err(|e| map_sqlite_error("Persist settings_section", e))?;
        Ok(())
    }

    pub fn write_global_variables_in_tx(
        tx: &rusqlite::Transaction<'_>,
        update: GlobalVariablesUpdate,
        now: i64,
    ) -> Result<GlobalVariablesWriteResult, DomainError> {
        let texts = Self::read_stored_texts(tx)?;
        let revision = Self::compute_revision(&texts);
        let merged_globals = match update {
            GlobalVariablesUpdate::ReplaceAll(vars) => vars,
            GlobalVariablesUpdate::Patch(ops) => {
                let mut live = Self::read_global_variables_on_conn(tx)?;
                try_apply_global_variable_ops(&mut live, &ops)?;
                live
            }
            GlobalVariablesUpdate::PatchTopLevel { set, delete } => {
                let mut live = Self::read_global_variables_on_conn(tx)?;
                for key in delete {
                    live.remove(&key);
                }
                for (key, value) in set {
                    live.insert(key, value);
                }
                live
            }
        };
        Self::write_global_variables_raw_in_tx(tx, &merged_globals, now)?;
        Ok(GlobalVariablesWriteResult {
            transition: SettingsRevisionTransition {
                previous: revision.clone(),
                current: revision,
            },
            merged_globals,
        })
    }

    pub fn clear_legacy_globals(tx: &rusqlite::Transaction<'_>) -> Result<(), DomainError> {
        tx.execute(
            "DELETE FROM native_settings WHERE key = ?1",
            [LEGACY_TEMPLATE_GLOBAL_VARS_KEY],
        )
        .map_err(|e| map_sqlite_error("Retire legacy global variables", e))?;
        Ok(())
    }

    fn load_or_init_section(
        tx: &rusqlite::Transaction<'_>,
        index: usize,
        stored: &[u8],
        default: &[u8],
        now: i64,
    ) -> Result<(Vec<u8>, JsonDocument), DomainError> {
        if !stored.is_empty()
            && let Ok(doc) = JsonDocument::parse(stored)
        {
            return Ok((stored.to_vec(), doc));
        }
        Self::persist_section_in_tx(tx, SECTION_KEYS[index], default, now)?;
        let doc = JsonDocument::parse(default).expect("default section JSON");
        Ok((default.to_vec(), doc))
    }

    fn replace_user_in_tx(
        tx: &rusqlite::Transaction<'_>,
        mut settings: JsonDocument,
        expected: Option<&UserSettingsRevision>,
        persist_globals_to_native: bool,
    ) -> Result<SettingsCommitResult, DomainError> {
        let mut current_texts = Self::read_stored_texts(tx)?;
        if let Some(expected_rev) = expected {
            let current_rev = Self::compute_revision(&current_texts);
            if current_rev != *expected_rev {
                return Err(DomainError::Conflict(
                    "Settings changed since they were loaded".to_string(),
                ));
            }
        }

        let personas = take_personas(&mut settings)?.unwrap_or_default();
        let report = repair_prompt_manager_settings(&mut settings);
        if report.changed() {
            tracing::warn!("Repaired SillyTavern PromptManager settings: {report}");
        }
        let mut split = UserSettingsSections::split(settings)
            .map_err(|e| DomainError::InvalidData(format!("Invalid settings: {e}")))?
            .into_files();
        let extracted_globals = Self::strip_global_variables_from_doc(&mut split[CORE_INDEX])?;
        let now = now_epoch_ms();
        if persist_globals_to_native && let Some(vars) = extracted_globals {
            Self::write_global_variables_raw_in_tx(tx, &vars, now)?;
        }
        for (idx, doc) in split.iter().enumerate() {
            let next_bytes = doc.to_vec();
            if next_bytes != current_texts[idx] {
                Self::persist_section_in_tx(tx, SECTION_KEYS[idx], &next_bytes, now)?;
                current_texts[idx] = next_bytes;
            }
        }

        Ok(SettingsCommitResult {
            revision: Self::compute_revision(&current_texts),
            section_hashes: Self::compute_section_hashes(&current_texts),
            personas,
        })
    }

    fn commit_sections_in_tx(
        tx: &rusqlite::Transaction<'_>,
        sections: BTreeMap<String, JsonDocument>,
        expected_section_hashes: BTreeMap<String, String>,
    ) -> Result<SettingsCommitResult, DomainError> {
        for key in sections.keys().chain(expected_section_hashes.keys()) {
            if Self::section_index(key).is_none() {
                return Err(DomainError::InvalidData(format!(
                    "Unknown settings section: {key}"
                )));
            }
        }
        for section_name in sections.keys() {
            let has_expected_hash = expected_section_hashes
                .get(section_name)
                .is_some_and(|hash| !hash.trim().is_empty());
            if !has_expected_hash {
                return Err(DomainError::InvalidData(format!(
                    "Missing or empty expectedSectionHashes entry for settings section '{section_name}'"
                )));
            }
        }

        let mut current_texts = Self::read_stored_texts(tx)?;
        let current_section_hashes = Self::compute_section_hashes(&current_texts);
        let current_revision = Self::compute_revision(&current_texts);

        for section_name in sections.keys() {
            let expected_hash = expected_section_hashes
                .get(section_name)
                .map(String::as_str)
                .expect("validated non-empty expected section hash");
            let actual_hash = current_section_hashes
                .get(section_name)
                .map(String::as_str)
                .unwrap_or("");
            if actual_hash != expected_hash {
                let conflict_details = serde_json::json!({
                    "section": section_name,
                    "currentRevision": {
                        "hash_algorithm": current_revision.hash_algorithm,
                        "settings_hash": current_revision.settings_hash,
                        "section_hashes": current_section_hashes,
                    }
                });
                return Err(DomainError::Conflict(format!(
                    "Settings section '{section_name}' changed since it was loaded ({conflict_details})"
                )));
            }
        }

        let mut prepared = Vec::<(usize, Vec<u8>)>::with_capacity(sections.len());
        let mut personas = Personas::new();
        for (section_name, mut doc) in sections {
            let idx = Self::section_index(&section_name).expect("validated section key");
            if let Some(extracted_personas) = take_personas(&mut doc)? {
                personas.extend(extracted_personas);
            }
            if section_name == "presets" {
                let report = repair_prompt_manager_settings(&mut doc);
                if report.changed() {
                    tracing::warn!("Repaired SillyTavern PromptManager settings: {report}");
                }
            }
            if section_name == "core" {
                let _ = Self::strip_global_variables_from_doc(&mut doc)?;
                doc = UserSettingsSections::split(doc)
                    .map_err(|e| DomainError::InvalidData(format!("Invalid core section: {e}")))?
                    .core;
            }
            prepared.push((idx, doc.to_vec()));
        }

        let now = now_epoch_ms();
        for (idx, next_bytes) in prepared {
            if next_bytes != current_texts[idx] {
                Self::persist_section_in_tx(tx, SECTION_KEYS[idx], &next_bytes, now)?;
                current_texts[idx] = next_bytes;
            }
        }

        Ok(SettingsCommitResult {
            revision: Self::compute_revision(&current_texts),
            section_hashes: Self::compute_section_hashes(&current_texts),
            personas,
        })
    }

    async fn read_fs_presets(&self, dir_name: &str) -> Result<Vec<Box<RawValue>>, DomainError> {
        let dir = self.user_dir.join(dir_name);
        tokio::task::spawn_blocking(move || {
            let mut paths = list_files_with_extension_blocking(&dir, "json")?;
            sort_paths_by_file_name_js_default(&mut paths)?;
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                match std::fs::read_to_string(&path) {
                    Ok(text) => {
                        if let Ok(raw) = RawValue::from_string(text)
                            && raw.get().trim_start().starts_with('{')
                        {
                            out.push(raw);
                        }
                    }
                    Err(e) => tracing::warn!("Failed to read preset {}: {e}", path.display()),
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| DomainError::InternalError(format!("Preset read task failed: {e}")))?
    }

    async fn read_merged_presets(
        &self,
        preset_type: &PresetType,
    ) -> Result<Vec<(String, String)>, DomainError> {
        let type_key = preset_type_db_key(preset_type).to_owned();
        let (mut items, legacy_migrated): (Vec<(String, String)>, bool) = self
            .library
            .read_async(move |conn| {
                let rows = query_vec(
                    conn,
                    "SELECT name, raw_json FROM presets WHERE preset_type = ?1",
                    [type_key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                    ["Prepare read presets", "Query presets", "Collect presets"],
                )?;
                let migrated: Option<String> = conn
                    .query_row(
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        [META_LEGACY_PRESETS_MIGRATED],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check legacy preset migration marker", e))?;
                Ok((rows, migrated.as_deref() == Some("1")))
            })
            .await?;

        if legacy_migrated {
            // Once startup migration has completed, SQLite `presets` is strictly authoritative:
            // never resurrect deleted presets from leftover legacy flat files on disk.
            return Ok(items);
        }

        let mut seen_names: HashSet<String> = items.iter().map(|(name, _)| name.clone()).collect();
        let legacy_dir = self.user_dir.join(preset_type.directory_name());
        let legacy_files = load_named_preset_files(&legacy_dir).await?;
        for file in legacy_files {
            if seen_names.insert(file.name.clone()) {
                items.push((file.name, file.raw_content));
            }
        }
        Ok(items)
    }

    async fn read_presets_raw_objects(
        &self,
        preset_type: &PresetType,
    ) -> Result<Vec<Box<RawValue>>, DomainError> {
        let mut items = self.read_merged_presets(preset_type).await?;
        items
            .sort_by(|a, b| compare_js_default(&format!("{}.json", a.0), &format!("{}.json", b.0)));
        let mut out = Vec::with_capacity(items.len());
        for (_, text) in items {
            if let Ok(raw) = RawValue::from_string(text)
                && raw.get().trim_start().starts_with('{')
            {
                out.push(raw);
            }
        }
        Ok(out)
    }

    async fn read_ai_settings(
        &self,
        preset_type: &PresetType,
    ) -> Result<(Vec<String>, Vec<String>), DomainError> {
        let mut items = self.read_merged_presets(preset_type).await?;
        items.sort_by(|a, b| compare_sillytavern_name(&a.0, &b.0));
        let mut settings = Vec::with_capacity(items.len());
        let mut names = Vec::with_capacity(items.len());
        for (name, raw_content) in items {
            settings.push(raw_content);
            names.push(name);
        }
        Ok((settings, names))
    }

    fn preset_type_index(preset_type: &PresetType) -> usize {
        match preset_type {
            PresetType::Kobold => 0,
            PresetType::Novel => 1,
            PresetType::OpenAI => 2,
            PresetType::TextGen => 3,
            PresetType::Instruct => 4,
            PresetType::Context => 5,
            PresetType::SysPrompt => 6,
            PresetType::Reasoning => 7,
        }
    }

    fn read_sqlite_presets_snapshot_on_conn(
        conn: &rusqlite::Connection,
    ) -> Result<(Vec<SqlitePresetSnapshotRow>, bool), DomainError> {
        let rows = query_vec(
            conn,
            "SELECT preset_type, name, raw_json, revision FROM presets ORDER BY preset_type, name",
            [],
            |row| {
                Ok(SqlitePresetSnapshotRow {
                    preset_type: row.get(0)?,
                    name: row.get(1)?,
                    raw_json: row.get(2)?,
                    revision: row.get(3)?,
                })
            },
            [
                "Prepare read presets snapshot",
                "Query presets snapshot",
                "Collect presets snapshot",
            ],
        )?;
        let migrated: Option<String> = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                [META_LEGACY_PRESETS_MIGRATED],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| map_sqlite_error("Check legacy preset migration marker", e))?;
        Ok((rows, migrated.as_deref() == Some("1")))
    }

    fn build_presets_snapshot(
        sqlite_rows: Vec<SqlitePresetSnapshotRow>,
        legacy_rows: Vec<(PresetType, String, String)>,
    ) -> PresetsSettingsSnapshot {
        let mut buckets: [Vec<(String, String, i64)>; 8] = Default::default();
        let mut seen: [HashSet<String>; 8] = Default::default();

        for row in sqlite_rows {
            let Some(preset_type) = preset_type_from_db_key(&row.preset_type) else {
                continue;
            };
            let idx = Self::preset_type_index(&preset_type);
            if seen[idx].insert(row.name.clone()) {
                buckets[idx].push((row.name, row.raw_json, row.revision));
            }
        }

        for (preset_type, name, raw_content) in legacy_rows {
            let idx = Self::preset_type_index(&preset_type);
            if seen[idx].insert(name.clone()) {
                buckets[idx].push((name, raw_content, 0));
            }
        }

        let mut preset_revisions: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
        for preset_type in &ALL_PRESET_TYPES {
            let idx = Self::preset_type_index(preset_type);
            if buckets[idx].is_empty() {
                continue;
            }
            let api_bucket = preset_revisions
                .entry(preset_type.to_api_id().to_owned())
                .or_default();
            for (name, _, revision) in &buckets[idx] {
                api_bucket.insert(name.clone(), *revision);
            }
        }

        let split_ai = |mut items: Vec<(String, String, i64)>| -> (Vec<String>, Vec<String>) {
            items.sort_by(|a, b| compare_sillytavern_name(&a.0, &b.0));
            let mut settings = Vec::with_capacity(items.len());
            let mut names = Vec::with_capacity(items.len());
            for (name, raw_content, _) in items {
                settings.push(raw_content);
                names.push(name);
            }
            (settings, names)
        };

        let to_raw_objects = |mut items: Vec<(String, String, i64)>| -> Vec<Box<RawValue>> {
            items.sort_by(|a, b| {
                compare_js_default(&format!("{}.json", a.0), &format!("{}.json", b.0))
            });
            let mut out = Vec::with_capacity(items.len());
            for (_, text, _) in items {
                if let Ok(raw) = RawValue::from_string(text)
                    && raw.get().trim_start().starts_with('{')
                {
                    out.push(raw);
                }
            }
            out
        };

        let [
            kobold_items,
            novel_items,
            openai_items,
            textgen_items,
            instruct_items,
            context_items,
            sysprompt_items,
            reasoning_items,
        ] = buckets;

        let (koboldai_settings, koboldai_setting_names) = split_ai(kobold_items);
        let (novelai_settings, novelai_setting_names) = split_ai(novel_items);
        let (openai_settings, openai_setting_names) = split_ai(openai_items);
        let (textgen_settings, textgen_setting_names) = split_ai(textgen_items);

        PresetsSettingsSnapshot {
            koboldai_settings,
            koboldai_setting_names,
            novelai_settings,
            novelai_setting_names,
            openai_settings,
            openai_setting_names,
            textgen_settings,
            textgen_setting_names,
            instruct_presets: to_raw_objects(instruct_items),
            context_presets: to_raw_objects(context_items),
            sysprompt_presets: to_raw_objects(sysprompt_items),
            reasoning_presets: to_raw_objects(reasoning_items),
            preset_revisions,
        }
    }

    async fn read_table_raw_objects(
        &self,
        table: &'static str,
    ) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.library
            .read_async(move |conn| {
                let sql = format!("SELECT name, raw_json FROM {table}");
                let mut items: Vec<(String, String)> = query_vec(
                    conn,
                    &sql,
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                    [
                        "Prepare read table objects",
                        "Query table objects",
                        "Collect table objects",
                    ],
                )?;
                items.sort_by(|a, b| {
                    compare_js_default(&format!("{}.json", a.0), &format!("{}.json", b.0))
                });
                let mut out = Vec::with_capacity(items.len());
                for (_, text) in items {
                    if let Ok(raw) = RawValue::from_string(text)
                        && raw.get().trim_start().starts_with('{')
                    {
                        out.push(raw);
                    }
                }
                Ok(out)
            })
            .await
    }
}

/// Startup helper that reads `TauriTavernSettings` before full composition starts:
/// - If `_tauritavern/library.db` already exists and flat migration has finished (or no
///   legacy flat data exists), loads from SQLite `native_settings`.
/// - If legacy flat structured data exists and migration has not yet completed, reads flat
///   `default-user/tauritavern-settings.json` / `settings/dynamic-theme.json` (or defaults)
///   without creating or mutating `library.db` so startup migration backs up the untouched
///   flat directory and verifies exact table counts cleanly.
/// - On a brand-new empty data root, initializes `library.db` and persists default native settings.
pub fn load_tauritavern_settings_for_data_root(
    data_root: &Path,
    initial_settings: &TauriTavernSettings,
) -> Result<TauriTavernSettings, DomainError> {
    load_tauritavern_settings_for_data_root_with_progress(data_root, initial_settings, &|_| {})
        .map(|(settings, _)| settings)
}

pub fn load_tauritavern_settings_for_data_root_with_progress(
    data_root: &Path,
    initial_settings: &TauriTavernSettings,
    on_stage: &dyn Fn(&str),
) -> Result<(TauriTavernSettings, Option<Arc<SqliteLibrary>>), DomainError> {
    let db_path = crate::sqlite::library_db_path(data_root);
    crate::sqlite::recover_interrupted_sqlite_import(&db_path)?;
    if !db_path.is_file() {
        if crate::sqlite::migration::has_legacy_flat_data(data_root)? {
            return Ok((
                read_legacy_flat_tauritavern_settings(
                    &data_root.join("default-user"),
                    initial_settings,
                )?,
                None,
            ));
        }
        let library = SqliteLibrary::open_with_progress(data_root, on_stage)?;
        let settings = load_native_settings_from_sqlite(&library, initial_settings)?;
        return Ok((settings, Some(library)));
    }

    let library = SqliteLibrary::open_with_progress(data_root, on_stage)?;
    if !crate::sqlite::migration::is_flat_migration_completed(&library)?
        && crate::sqlite::migration::has_legacy_flat_data(data_root)?
    {
        let settings = read_legacy_flat_tauritavern_settings(
            &data_root.join("default-user"),
            initial_settings,
        )?;
        return Ok((settings, Some(library)));
    }

    let settings = load_native_settings_from_sqlite(&library, initial_settings)?;
    Ok((settings, Some(library)))
}

pub fn load_native_settings_from_sqlite(
    library: &SqliteLibrary,
    initial_settings: &TauriTavernSettings,
) -> Result<TauriTavernSettings, DomainError> {
    library.with_tx(|tx| load_native_in_tx(tx, initial_settings))
}

fn write_native_setting(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    text: &str,
    now: i64,
    context: &str,
) -> Result<(), DomainError> {
    exec(
        tx,
        "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
        params![key, text, now],
        context,
    )?;
    Ok(())
}

fn load_native_in_tx(
    tx: &rusqlite::Transaction<'_>,
    initial_settings: &TauriTavernSettings,
) -> Result<TauriTavernSettings, DomainError> {
    let stored_core: Option<String> = tx
        .query_row(
            "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Read native tauritavern settings", e))?;

    let mut defaults = serde_json::to_value(initial_settings)
        .map_err(|e| DomainError::InvalidData(format!("Invalid default settings: {e}")))?;
    defaults
        .as_object_mut()
        .expect("settings object")
        .remove("dynamic_theme");

    let missing_core = stored_core.is_none();
    let mut value = match stored_core {
        Some(text) => serde_json::from_str::<Value>(&text)
            .map_err(|e| DomainError::InvalidData(format!("Invalid native settings JSON: {e}")))?,
        None => defaults,
    };
    let legacy_theme = value
        .as_object_mut()
        .and_then(|map| map.remove("dynamic_theme"));
    let mut settings = TauriTavernSettings::from_json_value_with_compat(value.clone())
        .map_err(|e| DomainError::InvalidData(format!("Invalid native settings: {e}")))?;

    let now = now_epoch_ms();
    if let Some(legacy) = &legacy_theme {
        let text = serde_json::to_string_pretty(legacy)
            .map_err(|e| DomainError::InvalidData(format!("Serialize dynamic theme: {e}")))?;
        write_native_setting(
            tx,
            "dynamic_theme",
            &text,
            now,
            "Persist migrated dynamic_theme",
        )?;
    }

    let stored_theme: Option<String> = tx
        .query_row(
            "SELECT raw_json FROM native_settings WHERE key = 'dynamic_theme'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Read native dynamic_theme", e))?;

    settings.dynamic_theme = match stored_theme
        .as_deref()
        .map(serde_json::from_str::<DynamicThemeSettings>)
    {
        Some(Ok(parsed)) => parsed,
        Some(Err(_)) | None => {
            let context = if stored_theme.is_some() {
                "Reset corrupt dynamic_theme"
            } else {
                "Initialize dynamic_theme"
            };
            let theme = DynamicThemeSettings::default();
            let text = serde_json::to_string_pretty(&theme).unwrap_or_default();
            write_native_setting(tx, "dynamic_theme", &text, now, context)?;
            theme
        }
    };

    if missing_core || legacy_theme.is_some() {
        let core_text = serde_json::to_string_pretty(&value)
            .map_err(|e| DomainError::InvalidData(format!("Serialize native settings: {e}")))?;
        write_native_setting(
            tx,
            "tauritavern",
            &core_text,
            now,
            "Persist native settings",
        )?;
    }

    Ok(settings)
}

fn save_native_in_tx(
    tx: &rusqlite::Transaction<'_>,
    settings: &TauriTavernSettings,
) -> Result<(), DomainError> {
    let mut core = serde_json::to_value(settings)
        .map_err(|e| DomainError::InvalidData(format!("Serialize native settings: {e}")))?;
    let theme = core
        .as_object_mut()
        .expect("settings object")
        .remove("dynamic_theme")
        .expect("dynamic_theme field");
    let now = now_epoch_ms();
    let core_text = serde_json::to_string_pretty(&core)
        .map_err(|e| DomainError::InvalidData(format!("Serialize native core: {e}")))?;
    let theme_text = serde_json::to_string_pretty(&theme)
        .map_err(|e| DomainError::InvalidData(format!("Serialize dynamic theme: {e}")))?;

    write_native_setting(
        tx,
        "tauritavern",
        &core_text,
        now,
        "Save native tauritavern settings",
    )?;
    write_native_setting(
        tx,
        "dynamic_theme",
        &theme_text,
        now,
        "Save native dynamic_theme",
    )
}

#[async_trait]
impl SettingsRepository for SqliteSettingsRepository {
    async fn save_tauritavern_settings(
        &self,
        settings: &TauriTavernSettings,
    ) -> Result<(), DomainError> {
        let settings = settings.clone();
        self.library
            .tx_async(move |tx| save_native_in_tx(tx, &settings))
            .await
    }

    async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
        let initial = self.initial_settings.clone();
        self.library
            .tx_async(move |tx| load_native_in_tx(tx, &initial))
            .await
    }

    async fn reset_tauritavern_settings(
        &self,
        chat_backups: ChatBackupSettings,
    ) -> Result<(), DomainError> {
        let settings = TauriTavernSettings {
            chat_backups,
            ..self.initial_settings.clone()
        };
        let user_dir = self.user_dir.clone();
        self.library
            .tx_async(move |tx| {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| {
                        map_sqlite_error("Read existing native settings for safe-mode backup", e)
                    })?;
                if let Some(raw) = existing {
                    let _ = std::fs::create_dir_all(&user_dir);
                    let stamp = Utc::now().format("%Y%m%d-%H%M%S");
                    let backup_path =
                        user_dir.join(format!("tauritavern-settings.json.safe-mode-{stamp}"));
                    let _ = std::fs::write(&backup_path, raw.as_bytes());
                }
                save_native_in_tx(tx, &settings)
            })
            .await
    }

    async fn save_user_settings(&self, settings: JsonDocument) -> Result<Personas, DomainError> {
        self.library
            .tx_async(move |tx| {
                let result = Self::replace_user_in_tx(tx, settings, None, true)?;
                Ok(result.personas)
            })
            .await
    }

    async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
        let defaults = Arc::clone(&self.default_sections);
        self.library
            .tx_async(move |tx| {
                let stored = Self::read_stored_texts(tx)?;
                let default_files = defaults.files()?;
                let now = now_epoch_ms();
                let mut texts: [Vec<u8>; 5] = Default::default();

                // Read core section first; legacy flat fields in core take precedence.
                let (core_bytes, core_doc) = Self::load_or_init_section(
                    tx,
                    CORE_INDEX,
                    &stored[CORE_INDEX],
                    &default_files[CORE_INDEX],
                    now,
                )?;
                texts[CORE_INDEX] = core_bytes;

                let mut split_sections = UserSettingsSections::split(core_doc)
                    .map_err(|e| DomainError::InvalidData(format!("Invalid settings core: {e}")))?
                    .into_files();
                let mut migrated = false;
                for idx in 0..CORE_INDEX {
                    if split_sections[idx].is_empty() {
                        (texts[idx], split_sections[idx]) = Self::load_or_init_section(
                            tx,
                            idx,
                            &stored[idx],
                            &default_files[idx],
                            now,
                        )?;
                    } else {
                        let bytes = split_sections[idx].to_vec();
                        Self::persist_section_in_tx(tx, SECTION_KEYS[idx], &bytes, now)?;
                        texts[idx] = bytes;
                        migrated = true;
                    }
                }

                // Transparent lazy migration & decoupling of `extension_settings.variables.global`
                // using the single authoritative 3-tier reader shared with export & sync projection.
                let has_decoupled_row = Self::read_global_variables_entry_on_conn(tx)?.is_some();
                let authoritative_globals =
                    Self::read_authoritative_global_variables_on_conn(tx)?.map(|(vars, _)| vars);
                let has_legacy_template: bool = tx
                    .query_row(
                        "SELECT 1 FROM native_settings WHERE key = ?1",
                        [LEGACY_TEMPLATE_GLOBAL_VARS_KEY],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check legacy global variables", e))?
                    .is_some();

                let core = &mut split_sections[CORE_INDEX];
                let core_had_global_key = core
                    .get_raw("extension_settings")
                    .is_some_and(|raw| raw.get().contains("\"variables\""))
                    && core
                        .object_mut(&["extension_settings", "variables"])
                        .map_err(|e| {
                            DomainError::InvalidData(format!("Invalid variable settings: {e}"))
                        })?
                        .is_some_and(|vars| vars.get_raw("global").is_some());
                if core_had_global_key {
                    migrated = true;
                    let _ = Self::strip_global_variables_from_doc(core)?;
                }

                if !has_decoupled_row {
                    if let Some(ref vars) = authoritative_globals {
                        Self::write_global_variables_raw_in_tx(tx, vars, now)?;
                    } else if has_legacy_template {
                        Self::clear_legacy_globals(tx)?;
                    }
                } else if has_legacy_template {
                    Self::clear_legacy_globals(tx)?;
                }

                if migrated {
                    let bytes = split_sections[CORE_INDEX].to_vec();
                    Self::persist_section_in_tx(tx, SECTION_KEYS[CORE_INDEX], &bytes, now)?;
                    texts[CORE_INDEX] = bytes;
                }

                let revision = Self::compute_revision(&texts);
                let section_hashes = Self::compute_section_hashes(&texts);
                let mut merged = UserSettingsSections::from_files(split_sections)
                    .into_settings()
                    .map_err(|e| {
                        DomainError::InvalidData(format!("Invalid settings merge: {e}"))
                    })?;
                if let Some(vars) = authoritative_globals {
                    Self::merge_global_variables_into_doc(&mut merged, &vars)?;
                }
                let report = repair_prompt_manager_settings(&mut merged);
                if report.changed() {
                    tracing::warn!("Repaired SillyTavern PromptManager settings: {report}");
                }

                Ok(StoredUserSettings {
                    settings: merged,
                    revision,
                    section_hashes,
                })
            })
            .await
    }

    async fn reset_user_settings(&self, disabled_extensions: &[String]) -> Result<(), DomainError> {
        let defaults = Arc::clone(&self.default_sections);
        let disabled_extensions = disabled_extensions.to_vec();
        self.library
            .tx_async(move |tx| {
                let default_files = defaults.files()?;
                let mut sections =
                    UserSettingsSections::from_files(default_files.each_ref().map(|text| {
                        JsonDocument::parse(text).expect("default sections are objects")
                    }));
                let default_globals = Self::strip_global_variables_from_doc(&mut sections.core)?;
                let extension_settings = sections
                    .core
                    .object_entry(&["extension_settings"])
                    .map_err(|e| DomainError::InvalidData(format!("Invalid settings: {e}")))?;
                let mut disabled = match extension_settings
                    .get(&["disabledExtensions"])
                    .map_err(|e| DomainError::InvalidData(format!("Invalid settings: {e}")))?
                {
                    Some(Value::Array(names)) => names,
                    _ => Vec::new(),
                };
                for name in disabled_extensions {
                    let val = Value::String(name);
                    if !disabled.contains(&val) {
                        disabled.push(val);
                    }
                }
                extension_settings.set("disabledExtensions", &Value::Array(disabled));
                sections.layout.set("firstRun", &Value::Bool(false));

                let now = now_epoch_ms();
                if let Some(vars) = default_globals {
                    Self::write_global_variables_raw_in_tx(tx, &vars, now)?;
                } else {
                    tx.execute(
                        "DELETE FROM native_settings WHERE key = ?1",
                        [Self::GLOBAL_VARIABLES_NATIVE_KEY],
                    )
                    .map_err(|e| map_sqlite_error("Reset decoupled global variables", e))?;
                }
                for (idx, doc) in sections.into_files().into_iter().enumerate() {
                    if idx != PERSONA_STATE_INDEX {
                        Self::persist_section_in_tx(tx, SECTION_KEYS[idx], &doc.to_vec(), now)?;
                    }
                }
                Ok(())
            })
            .await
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
        let library = Arc::clone(&self.library);
        self.commit_sessions
            .finish(session_id, expected_size, |session| async move {
                let expected = session.metadata;
                let bytes = session
                    .stage
                    .take_bytes_async(|e| {
                        DomainError::InternalError(format!("Settings stage read failed: {e}"))
                    })
                    .await?;
                let doc = JsonDocument::parse(&bytes)
                    .map_err(|e| DomainError::InvalidData(format!("Invalid settings JSON: {e}")))?;
                library
                    .tx_async(move |tx| Self::replace_user_in_tx(tx, doc, expected.as_ref(), false))
                    .await
            })
            .await
    }

    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
        self.commit_sessions.abort(session_id).await
    }

    async fn commit_sections(
        &self,
        sections: BTreeMap<String, JsonDocument>,
        expected_section_hashes: BTreeMap<String, String>,
    ) -> Result<SettingsCommitResult, DomainError> {
        self.library
            .tx_async(move |tx| Self::commit_sections_in_tx(tx, sections, expected_section_hashes))
            .await
    }

    async fn load_global_variables(&self) -> Result<serde_json::Map<String, Value>, DomainError> {
        self.library
            .read_async(Self::read_global_variables_on_conn)
            .await
    }

    async fn load_global_variables_and_revision(
        &self,
    ) -> Result<(serde_json::Map<String, Value>, UserSettingsRevision), DomainError> {
        self.library
            .read_async(|conn| {
                let vars = Self::read_global_variables_on_conn(conn)?;
                let texts = Self::read_stored_texts(conn)?;
                Ok((vars, Self::compute_revision(&texts)))
            })
            .await
    }

    async fn create_snapshot(&self, settings: JsonDocument) -> Result<String, DomainError> {
        static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);
        let now = now_epoch_ms();
        let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "settings_default-user_{}_{:04}.json",
            Utc::now().format("%Y%m%d-%H%M%S%3f"),
            seq % 10_000
        );
        let raw_json = String::from_utf8(settings.to_vec()).map_err(|e| {
            DomainError::InvalidData(format!("Settings snapshot invalid UTF-8: {e}"))
        })?;
        let name_ret = name.clone();
        self.library
            .tx_async(move |tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO settings_snapshots (id, created_at_ms, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![name, now, raw_json],
                )
                .map_err(|e| map_sqlite_error("Create settings snapshot", e))?;
                // Prune beyond newest 50 snapshots.
                tx.execute(
                    "DELETE FROM settings_snapshots WHERE id NOT IN (
                        SELECT id FROM settings_snapshots ORDER BY created_at_ms DESC, id DESC LIMIT ?1
                    )",
                    [MAX_SETTINGS_SNAPSHOTS],
                )
                .map_err(|e| map_sqlite_error("Prune settings snapshots", e))?;
                Ok(())
            })
            .await?;
        Ok(name_ret)
    }

    async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
        self.library
            .read_async(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, created_at_ms, LENGTH(CAST(raw_json AS BLOB))
                         FROM settings_snapshots
                         ORDER BY created_at_ms DESC, id DESC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare list settings_snapshots", e))?;
                let rows = stmt
                    .query_map([], |row| {
                        let name: String = row.get(0)?;
                        let ms: i64 = row.get(1)?;
                        let size: i64 = row.get(2)?;
                        Ok(SettingsSnapshot {
                            name,
                            date: ms,
                            size: size.max(0) as u64,
                        })
                    })
                    .map_err(|e| map_sqlite_error("Query settings_snapshots", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect settings_snapshots", e))
            })
            .await
    }

    async fn load_snapshot(&self, name: &str) -> Result<JsonDocument, DomainError> {
        let name = name.to_owned();
        self.library
            .read_async(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM settings_snapshots WHERE id = ?1",
                        [&name],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load settings snapshot", e))?;
                let Some(text) = raw else {
                    return Err(DomainError::NotFound(format!(
                        "Settings snapshot not found: {name}"
                    )));
                };
                JsonDocument::parse(text.as_bytes()).map_err(|e| {
                    DomainError::InvalidData(format!("Invalid settings snapshot {name}: {e}"))
                })
            })
            .await
    }

    async fn get_sillytavern_settings_signature(
        &self,
    ) -> Result<SettingsAggregateSignature, DomainError> {
        let user_dir = self.user_dir.clone();
        self.library
            .read_async(move |conn| {
                let mut hasher = Sha256::new();

                // 1. SQLite-backed tables (O(table_rows) in-memory index scan, zero filesystem stat!)
                for sql in [
                    "SELECT section, sha256, updated_at_ms FROM settings_sections ORDER BY section",
                    "SELECT name, LENGTH(raw_json), updated_at_ms FROM themes ORDER BY name",
                    "SELECT name, LENGTH(raw_json), updated_at_ms FROM quick_replies ORDER BY name",
                    "SELECT name, revision, updated_at_ms FROM world_books ORDER BY name",
                ] {
                    let mut stmt = conn
                        .prepare_cached(sql)
                        .map_err(|e| map_sqlite_error("Prepare signature query", e))?;
                    let rows = stmt
                        .query_map([], |row| {
                            let k: String = row.get(0)?;
                            let v: rusqlite::types::Value = row.get(1)?;
                            let ts: i64 = row.get(2)?;
                            Ok((k, v, ts))
                        })
                        .map_err(|e| map_sqlite_error("Query signature rows", e))?;
                    for row in rows {
                        let (k, v, ts) =
                            row.map_err(|e| map_sqlite_error("Read signature row", e))?;
                        hasher.update(k.as_bytes());
                        hasher.update([0u8]);
                        match v {
                            rusqlite::types::Value::Text(s) => hasher.update(s.as_bytes()),
                            rusqlite::types::Value::Integer(n) => hasher.update(n.to_le_bytes()),
                            _ => {}
                        }
                        hasher.update(ts.to_le_bytes());
                    }
                    hasher.update([0xffu8]);
                }

                // 1b. SQLite-backed v8 `presets` table
                {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT preset_type, name, sha256, revision, updated_at_ms
                             FROM presets
                             ORDER BY preset_type, name",
                        )
                        .map_err(|e| map_sqlite_error("Prepare presets signature query", e))?;
                    let rows = stmt
                        .query_map([], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, i64>(3)?,
                                row.get::<_, i64>(4)?,
                            ))
                        })
                        .map_err(|e| map_sqlite_error("Query presets signature rows", e))?;
                    for row in rows {
                        let (preset_type, name, sha256, revision, updated_at_ms) =
                            row.map_err(|e| map_sqlite_error("Read presets signature row", e))?;
                        hasher.update(preset_type.as_bytes());
                        hasher.update([0u8]);
                        hasher.update(name.as_bytes());
                        hasher.update([0u8]);
                        hasher.update(sha256.as_bytes());
                        hasher.update([0u8]);
                        hasher.update(revision.to_le_bytes());
                        hasher.update(updated_at_ms.to_le_bytes());
                    }
                    hasher.update([0xffu8]);
                }

                // 1c. Decoupled (or pre-migration legacy) global variables stored in `native_settings`
                for key in [
                    Self::GLOBAL_VARIABLES_NATIVE_KEY,
                    LEGACY_TEMPLATE_GLOBAL_VARS_KEY,
                ] {
                    if let Some((raw_json, updated_at_ms)) = conn
                        .query_row(
                            "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
                            [key],
                            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                        )
                        .optional()
                        .map_err(|e| {
                            map_sqlite_error("Query decoupled global variables signature", e)
                        })?
                    {
                        hasher.update(key.as_bytes());
                        hasher.update([0u8]);
                        hasher.update(sha256_hex(raw_json.as_bytes()).as_bytes());
                        hasher.update(updated_at_ms.to_le_bytes());
                    }
                }
                hasher.update([0xffu8]);

                // 2. Remaining filesystem directories & physical User Avatars
                // Once legacy flat presets are migrated into SQLite v8, only `movingUI` remains
                // filesystem-backed so leftover flat preset files cannot skew the aggregate signature.
                let legacy_migrated = conn
                    .query_row(
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        [META_LEGACY_PRESETS_MIGRATED],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check legacy preset migration marker", e))?
                    .as_deref()
                    == Some("1");
                let mut fs_entries: Vec<(String, u64, u128)> = Vec::new();
                if legacy_migrated {
                    collect_fs_sig(&user_dir, "movingUI", true, &mut fs_entries)?;
                } else {
                    for dir_name in FS_PRESET_DIRECTORIES {
                        collect_fs_sig(&user_dir, dir_name, true, &mut fs_entries)?;
                    }
                }
                collect_fs_sig(&user_dir, "User Avatars", false, &mut fs_entries)?;
                fs_entries.sort_by(|a, b| a.0.cmp(&b.0));
                for (label, size, mtime) in fs_entries {
                    hasher.update(label.as_bytes());
                    hasher.update([0u8]);
                    hasher.update(size.to_le_bytes());
                    hasher.update(mtime.to_le_bytes());
                }

                Ok(SettingsAggregateSignature::new(finalize_sha256_hex(hasher)))
            })
            .await
    }

    async fn get_themes(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_table_raw_objects("themes").await
    }

    async fn get_moving_ui_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_fs_presets("movingUI").await
    }

    async fn get_quick_reply_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_table_raw_objects("quick_replies").await
    }

    async fn get_instruct_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_raw_objects(&PresetType::Instruct).await
    }

    async fn get_context_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_raw_objects(&PresetType::Context).await
    }

    async fn get_sysprompt_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_raw_objects(&PresetType::SysPrompt).await
    }

    async fn get_reasoning_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_raw_objects(&PresetType::Reasoning).await
    }

    async fn get_koboldai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings(&PresetType::Kobold).await
    }

    async fn get_novelai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings(&PresetType::Novel).await
    }

    async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings(&PresetType::OpenAI).await
    }

    async fn get_textgen_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings(&PresetType::TextGen).await
    }

    async fn get_preset_revisions(
        &self,
    ) -> Result<BTreeMap<String, BTreeMap<String, i64>>, DomainError> {
        let (rows, legacy_migrated): (Vec<(String, String, i64)>, bool) = self
            .library
            .read_async(|conn| {
                let rows = query_vec(
                    conn,
                    "SELECT preset_type, name, revision FROM presets ORDER BY preset_type, name",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    [
                        "Prepare read preset revisions",
                        "Query preset revisions",
                        "Collect preset revisions",
                    ],
                )?;
                let migrated: Option<String> = conn
                    .query_row(
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        [META_LEGACY_PRESETS_MIGRATED],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check legacy preset migration marker", e))?;
                Ok((rows, migrated.as_deref() == Some("1")))
            })
            .await?;

        let mut revisions: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
        for (type_key, name, revision) in rows {
            let Some(preset_type) = preset_type_from_db_key(&type_key) else {
                continue;
            };
            revisions
                .entry(preset_type.to_api_id().to_owned())
                .or_default()
                .insert(name, revision);
        }

        if !legacy_migrated {
            for preset_type in &ALL_PRESET_TYPES {
                let legacy_dir = self.user_dir.join(preset_type.directory_name());
                let legacy_files = load_named_preset_files(&legacy_dir).await?;
                if legacy_files.is_empty() {
                    continue;
                }
                let api_bucket = revisions
                    .entry(preset_type.to_api_id().to_owned())
                    .or_default();
                for file in legacy_files {
                    api_bucket.entry(file.name).or_insert(0);
                }
            }
        }

        Ok(revisions)
    }

    async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError> {
        let (sqlite_rows, legacy_migrated) = self
            .library
            .read_async(Self::read_sqlite_presets_snapshot_on_conn)
            .await?;

        let mut legacy_rows = Vec::new();
        if !legacy_migrated {
            for preset_type in &ALL_PRESET_TYPES {
                let legacy_dir = self.user_dir.join(preset_type.directory_name());
                let legacy_files = load_named_preset_files(&legacy_dir).await?;
                for file in legacy_files {
                    legacy_rows.push((preset_type.clone(), file.name, file.raw_content));
                }
            }
        }

        Ok(Self::build_presets_snapshot(sqlite_rows, legacy_rows))
    }

    async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
        self.library
            .read_async(|conn| {
                list_sorted_world_names(
                    conn,
                    [
                        "Prepare get_world_names",
                        "Query get_world_names",
                        "Collect get_world_names",
                    ],
                )
            })
            .await
    }

    async fn load_native_json(&self, key: &str) -> Result<Option<String>, DomainError> {
        self.library
            .read_raw_json_async(
                "SELECT raw_json FROM native_settings WHERE key = ?1",
                key,
                "Failed to load native setting",
            )
            .await
    }

    async fn save_native_json(&self, key: &str, raw_json: &str) -> Result<(), DomainError> {
        self.library
            .upsert_raw_json_async(
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                key.to_owned(),
                raw_json.to_owned(),
                "Failed to save native setting",
            )
            .await
    }

    async fn update_global_worldbooks(
        &self,
        names: Vec<String>,
    ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError> {
        let defaults = Arc::clone(&self.default_sections);
        self.library
            .tx_async(move |tx| {
                let mut stored = Self::read_stored_texts(tx)?;
                let default_files = defaults.files()?;
                let now = now_epoch_ms();
                let mut baseline_texts = stored.clone();
                let (core_bytes, mut core_doc) = Self::load_or_init_section(
                    tx,
                    CORE_INDEX,
                    &stored[CORE_INDEX],
                    &default_files[CORE_INDEX],
                    now,
                )?;
                if baseline_texts[CORE_INDEX].is_empty() {
                    baseline_texts[CORE_INDEX] = core_bytes.clone();
                }
                let previous = Self::compute_revision(&baseline_texts);
                let value = Value::Array(names.iter().cloned().map(Value::String).collect());
                core_doc
                    .object_entry(&["world_info_settings", "world_info"])
                    .map_err(|e| {
                        DomainError::InvalidData(format!("Invalid world_info_settings: {e}"))
                    })?
                    .set("globalSelect", &value);
                // Clean up any legacy flat `world_info.globalSelect` key if present.
                if let Some(flat_wi) = core_doc
                    .object_mut(&["world_info"])
                    .map_err(|e| DomainError::InvalidData(format!("Invalid world_info: {e}")))?
                {
                    flat_wi.remove("globalSelect");
                }
                let next_bytes = core_doc.to_vec();
                if next_bytes != core_bytes {
                    Self::persist_section_in_tx(tx, SECTION_KEYS[CORE_INDEX], &next_bytes, now)?;
                }
                stored[CORE_INDEX] = next_bytes;
                let current = Self::compute_revision(&stored);
                Ok((names, SettingsRevisionTransition { previous, current }))
            })
            .await
    }
}

pub fn list_sorted_world_names(
    conn: &rusqlite::Connection,
    contexts: [&str; 3],
) -> Result<Vec<String>, DomainError> {
    let mut names = query_vec(
        conn,
        "SELECT name FROM world_books",
        [],
        |row| row.get(0),
        contexts,
    )?;
    sort_strings_sillytavern_name(&mut names);
    Ok(names)
}

fn collect_fs_sig(
    user_dir: &Path,
    dir_name: &str,
    json_only: bool,
    out: &mut Vec<(String, u64, u128)>,
) -> Result<(), DomainError> {
    let dir = user_dir.join(dir_name);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read directory {}: {e}",
                dir.display()
            )));
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if json_only && path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        out.push((
            format!("{dir_name}/{}", entry.file_name().to_string_lossy()),
            meta.len(),
            mtime,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::sqlite_config_repositories::{
        SqliteExtensionStoreRepository, SqliteGroupRepository, SqliteSecretRepository,
        SqliteThemeRepository,
    };
    use tt_contracts::extension_store::{EntryKind, WriteOperation};
    use tt_domain::models::group::Group;
    use tt_domain::models::theme::Theme;
    use tt_ports::repositories::extension_store_repository::ExtensionStoreRepository;
    use tt_ports::repositories::group_repository::GroupRepository;
    use tt_ports::repositories::secret_repository::SecretRepository;
    use tt_ports::repositories::theme_repository::ThemeRepository;

    #[tokio::test]
    async fn settings_preserves_key_order_enforces_revision_conflict_and_caps_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let default_doc = JsonDocument::parse(
            br#"{"power_user":{"theme":"Default"},"extension_settings":{"disabledExtensions":[]}}"#,
        )
        .unwrap();
        let repo = SqliteSettingsRepository::new(
            Arc::clone(&library),
            temp.path().join("default-user"),
            default_doc,
            TauriTavernSettings::default(),
            Arc::default(),
            1024 * 1024,
        );

        let initial = repo.load_user_settings().await.unwrap();
        let payload =
            br#"{"z_custom_field":1,"a_custom_field":2,"power_user":{"theme":"Midnight"}}"#;

        // First commit with matching revision succeeds.
        let begin = repo
            .begin_commit(Some(initial.revision.clone()))
            .await
            .unwrap();
        repo.append_commit(&begin.session_id, 0, payload)
            .await
            .unwrap();
        let commit1 = repo
            .finish_commit(&begin.session_id, payload.len() as u64)
            .await
            .unwrap();
        assert_ne!(commit1.revision, initial.revision);

        // Stale revision fails fast with DomainError::Conflict (HTTP 409).
        let begin_stale = repo.begin_commit(Some(initial.revision)).await.unwrap();
        repo.append_commit(&begin_stale.session_id, 0, payload)
            .await
            .unwrap();
        let err = repo
            .finish_commit(&begin_stale.session_id, payload.len() as u64)
            .await;
        assert!(matches!(err, Err(DomainError::Conflict(_))));

        // Key order preserved in loaded settings.
        let reloaded = repo.load_user_settings().await.unwrap();
        let text = String::from_utf8(reloaded.settings.to_vec()).unwrap();
        let z_pos = text.find("z_custom_field").unwrap();
        let a_pos = text.find("a_custom_field").unwrap();
        assert!(
            z_pos < a_pos,
            "JsonDocument key order must be preserved: {text}"
        );

        // Snapshot retention capped at 50 (deterministic, no sleep).
        for i in 0..53 {
            let doc = JsonDocument::parse(format!(r#"{{"snap":{i}}}"#).as_bytes()).unwrap();
            let _ = repo.create_snapshot(doc).await.unwrap();
        }
        let snaps = repo.get_snapshots().await.unwrap();
        assert_eq!(snaps.len(), 50);
    }

    #[tokio::test]
    async fn sqlite_config_repos_support_secrets_groups_themes_and_extension_store() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();

        // Concurrent secrets writes preserve every entry.
        let secrets = Arc::new(SqliteSecretRepository::new(Arc::clone(&library)));
        let mut tasks = Vec::new();
        for i in 0..6 {
            let s = Arc::clone(&secrets);
            tasks.push(tokio::spawn(async move {
                s.write_secret(&format!("key_{i}"), &format!("val_{i}"), "lbl")
                    .await
                    .unwrap()
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        for i in 0..6 {
            assert_eq!(
                secrets
                    .read_secret(&format!("key_{i}"), None)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(format!("val_{i}").as_str())
            );
        }

        // Theme saved to SQLite shows up in SettingsRepository::get_themes().
        let themes = SqliteThemeRepository::new(Arc::clone(&library));
        themes
            .save_theme(&Theme {
                name: "Aurora".to_string(),
                data: JsonDocument::parse(br##"{"name":"Aurora","main_text_color":"#fff"}"##)
                    .unwrap(),
            })
            .await
            .unwrap();
        let settings = SqliteSettingsRepository::new(
            Arc::clone(&library),
            temp.path().join("default-user"),
            JsonDocument::parse(b"{}").unwrap(),
            TauriTavernSettings::default(),
            Arc::default(),
            1024 * 1024,
        );
        assert_eq!(settings.get_themes().await.unwrap().len(), 1);

        // ExtensionStore JSON shallow-merge preserves key order & Blob streams on disk.
        let ext = SqliteExtensionStoreRepository::new(
            Arc::clone(&library),
            temp.path().join("_tauritavern/extension-store"),
            temp.path().join("_tauritavern/.staging/ext"),
            Arc::default(),
            1024 * 1024,
        );
        let b1 = ext
            .begin_commit("ns1", "tbl1", "k1", WriteOperation::SetJson)
            .await
            .unwrap();
        ext.append_commit(&b1.session_id, 0, br#"{"z":1,"a":2}"#)
            .await
            .unwrap();
        ext.finish_commit(&b1.session_id, 13).await.unwrap();
        let b2 = ext
            .begin_commit("ns1", "tbl1", "k1", WriteOperation::UpdateJson)
            .await
            .unwrap();
        ext.append_commit(&b2.session_id, 0, br#"{"b":3}"#)
            .await
            .unwrap();
        ext.finish_commit(&b2.session_id, 7).await.unwrap();
        let mut reader = ext
            .open_entry("ns1", "tbl1", "k1", EntryKind::Json)
            .await
            .unwrap()
            .unwrap();
        let bytes = reader.read_chunk(1024).await.unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.find("\"z\"").unwrap() < text.find("\"a\"").unwrap());
        assert!(text.contains("\"b\":3"));

        // Group repository aggregates group chats from SQLite & cascades delete.
        library
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO chats (kind, owner_key, file_name, header_raw, byte_size, created_at_ms, updated_at_ms)
                     VALUES ('group', '', 'gchat1', '{}', 512, 1000, 2000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert group chat", e))?;
                Ok(())
            })
            .unwrap();
        let groups = SqliteGroupRepository::new(Arc::clone(&library));
        let g: Group = serde_json::from_value(serde_json::json!({
            "id": "g1",
            "name": "Party",
            "chats": ["gchat1"]
        }))
        .unwrap();
        groups.create_group(&g).await.unwrap();
        let loaded = groups.get_group("g1").await.unwrap().unwrap();
        assert_eq!(loaded.chat_size, Some(512));
        assert_eq!(loaded.date_last_chat, Some(2000));
        groups.delete_group("g1").await.unwrap();
        let rem: i64 = library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM chats WHERE kind = 'group' AND file_name = 'gchat1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count remaining group chats", e))
            })
            .unwrap();
        assert_eq!(rem, 0);
    }

    #[tokio::test]
    async fn sqlite_presets_take_precedence_merge_legacy_fs_and_invalidate_signature() {
        use crate::repositories::SqlitePresetRepository;
        use tt_ports::repositories::preset_repository::PresetRepository;

        let temp = tempfile::tempdir().unwrap();
        let user_dir = temp.path().join("default-user");
        let openai_dir = user_dir.join(PresetType::OpenAI.directory_name());
        let instruct_dir = user_dir.join(PresetType::Instruct.directory_name());
        tokio::fs::create_dir_all(&openai_dir).await.unwrap();
        tokio::fs::create_dir_all(&instruct_dir).await.unwrap();

        // Seed legacy filesystem fixtures: one overlapping name ("Shared") and one legacy-only name.
        tokio::fs::write(
            openai_dir.join("Shared.json"),
            r#"{"name":"Shared","temperature":0.2}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            openai_dir.join("LegacyOnly.json"),
            r#"{"name":"LegacyOnly","temperature":0.3}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            instruct_dir.join("Alpaca.json"),
            r#"{"name":"Alpaca","input_sequence":"FS_ALPACA"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            instruct_dir.join("LegacyInstruct.json"),
            r#"{"name":"LegacyInstruct","input_sequence":"FS_LEGACY"}"#,
        )
        .await
        .unwrap();

        let library = SqliteLibrary::open(temp.path()).unwrap();
        let preset_repo = SqlitePresetRepository::new(Arc::clone(&library));
        let settings_repo = SqliteSettingsRepository::new(
            Arc::clone(&library),
            user_dir.clone(),
            JsonDocument::parse(b"{}").unwrap(),
            TauriTavernSettings::default(),
            Arc::default(),
            1024 * 1024,
        );

        let sig_before = settings_repo
            .get_sillytavern_settings_signature()
            .await
            .unwrap();

        // Write live SQLite presets without touching disk: overrides "Shared" & "Alpaca", adds "SqliteOnly" & "ChatML".
        preset_repo
            .save_preset(
                "Shared",
                &PresetType::OpenAI,
                JsonDocument::parse(br#"{"temperature":1.3}"#).unwrap(),
            )
            .await
            .unwrap();
        preset_repo
            .save_preset(
                "SqliteOnly",
                &PresetType::OpenAI,
                JsonDocument::parse(br#"{"temperature":0.9}"#).unwrap(),
            )
            .await
            .unwrap();
        preset_repo
            .save_preset(
                "Alpaca",
                &PresetType::Instruct,
                JsonDocument::parse(br#"{"input_sequence":"SQLITE_ALPACA"}"#).unwrap(),
            )
            .await
            .unwrap();
        preset_repo
            .save_preset(
                "ChatML",
                &PresetType::Instruct,
                JsonDocument::parse(br#"{"input_sequence":"<|im_start|>"}"#).unwrap(),
            )
            .await
            .unwrap();

        // 1. Signature immediately invalidates upon SQLite preset insert and upon update/delete.
        let sig_after_insert = settings_repo
            .get_sillytavern_settings_signature()
            .await
            .unwrap();
        assert_ne!(sig_before, sig_after_insert);

        // 2. OpenAI settings return SQLite-authoritative values merged with unmigrated FS files in ST name order.
        let (openai_raws, openai_names) = settings_repo.get_openai_settings().await.unwrap();
        assert_eq!(openai_names, vec!["LegacyOnly", "Shared", "SqliteOnly"]);
        let shared_idx = openai_names.iter().position(|n| n == "Shared").unwrap();
        let shared_val: Value = serde_json::from_str(&openai_raws[shared_idx]).unwrap();
        assert_eq!(shared_val["temperature"], 1.3);
        let legacy_idx = openai_names.iter().position(|n| n == "LegacyOnly").unwrap();
        let legacy_val: Value = serde_json::from_str(&openai_raws[legacy_idx]).unwrap();
        assert_eq!(legacy_val["temperature"], 0.3);
        let sqlite_only_idx = openai_names.iter().position(|n| n == "SqliteOnly").unwrap();
        let sqlite_only_val: Value = serde_json::from_str(&openai_raws[sqlite_only_idx]).unwrap();
        assert_eq!(sqlite_only_val["temperature"], 0.9);

        // 3. Instruct presets return RawValue objects sorted in JS default order with SQLite precedence.
        let instruct = settings_repo.get_instruct_presets().await.unwrap();
        let parsed_instruct: Vec<Value> = instruct
            .iter()
            .map(|raw| serde_json::from_str(raw.get()).unwrap())
            .collect();
        let instruct_names: Vec<&str> = parsed_instruct
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert_eq!(instruct_names, vec!["Alpaca", "ChatML", "LegacyInstruct"]);
        assert_eq!(parsed_instruct[0]["input_sequence"], "SQLITE_ALPACA");
        assert_eq!(parsed_instruct[1]["input_sequence"], "<|im_start|>");
        assert_eq!(parsed_instruct[2]["input_sequence"], "FS_LEGACY");

        // 4. Preset revisions expose authoritative monotonic SQLite revisions plus `0` for unmigrated legacy files.
        let snapshot_before = settings_repo.get_presets_snapshot().await.unwrap();
        let revisions_before = settings_repo.get_preset_revisions().await.unwrap();
        assert_eq!(snapshot_before.preset_revisions, revisions_before);
        assert_eq!(
            snapshot_before.openai_setting_names,
            vec!["LegacyOnly", "Shared", "SqliteOnly"]
        );
        let shared_rev_1 = revisions_before
            .get("openai")
            .and_then(|map| map.get("Shared"))
            .copied()
            .expect("Shared revision present");
        let sqlite_only_rev = revisions_before
            .get("openai")
            .and_then(|map| map.get("SqliteOnly"))
            .copied()
            .expect("SqliteOnly revision present");
        let alpaca_rev = revisions_before
            .get("instruct")
            .and_then(|map| map.get("Alpaca"))
            .copied()
            .expect("Alpaca revision present");
        assert_eq!(shared_rev_1, 1);
        assert_eq!(sqlite_only_rev, 2);
        assert_eq!(alpaca_rev, 3);
        assert_eq!(
            revisions_before
                .get("openai")
                .and_then(|map| map.get("LegacyOnly"))
                .copied(),
            Some(0)
        );
        assert_eq!(
            revisions_before
                .get("instruct")
                .and_then(|map| map.get("LegacyInstruct"))
                .copied(),
            Some(0)
        );

        // 5. Updating an existing SQLite preset invalidates signature again and advances revision monotonically.
        preset_repo
            .save_preset(
                "Shared",
                &PresetType::OpenAI,
                JsonDocument::parse(br#"{"temperature":1.5}"#).unwrap(),
            )
            .await
            .unwrap();
        let sig_after_update = settings_repo
            .get_sillytavern_settings_signature()
            .await
            .unwrap();
        assert_ne!(sig_after_insert, sig_after_update);
        let revisions_after_update = settings_repo.get_preset_revisions().await.unwrap();
        assert_eq!(
            revisions_after_update
                .get("openai")
                .and_then(|map| map.get("Shared"))
                .copied(),
            Some(5)
        );

        // 6. Deleting a SQLite-only preset removes it and invalidates signature again.
        preset_repo
            .delete_preset("SqliteOnly", &PresetType::OpenAI)
            .await
            .unwrap();
        let sig_after_delete = settings_repo
            .get_sillytavern_settings_signature()
            .await
            .unwrap();
        assert_ne!(sig_after_update, sig_after_delete);
        let (_, remaining_openai_names) = settings_repo.get_openai_settings().await.unwrap();
        assert_eq!(remaining_openai_names, vec!["LegacyOnly", "Shared"]);
        let revisions_after_delete = settings_repo.get_preset_revisions().await.unwrap();
        assert_eq!(
            revisions_after_delete
                .get("openai")
                .and_then(|map| map.get("SqliteOnly"))
                .copied(),
            None
        );
    }

    #[tokio::test]
    async fn presets_single_snapshot_returns_matching_body_and_revision_under_interleaved_writes() {
        use crate::repositories::SqlitePresetRepository;
        use std::sync::Barrier;
        use tt_ports::repositories::preset_repository::PresetRepository;

        let temp = tempfile::tempdir().unwrap();
        let user_dir = temp.path().join("default-user");
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let preset_repo = Arc::new(SqlitePresetRepository::new(Arc::clone(&library)));
        let settings_repo = Arc::new(SqliteSettingsRepository::new(
            Arc::clone(&library),
            user_dir,
            JsonDocument::parse(b"{}").unwrap(),
            TauriTavernSettings::default(),
            Arc::default(),
            1024 * 1024,
        ));

        // Seed two presets across distinct APIs with body version tags matching their exact revisions.
        let shared_rev1 = preset_repo
            .save_preset_with_revision(
                "Shared",
                &PresetType::OpenAI,
                JsonDocument::parse(br#"{"marker":"v1","version":1}"#).unwrap(),
                Some(0),
            )
            .await
            .unwrap();
        let alpaca_rev1 = preset_repo
            .save_preset_with_revision(
                "Alpaca",
                &PresetType::Instruct,
                JsonDocument::parse(br#"{"input_sequence":"v1","version":2}"#).unwrap(),
                Some(0),
            )
            .await
            .unwrap();
        assert_eq!(shared_rev1, 1);
        assert_eq!(alpaca_rev1, 2);

        // Part 1 (Deterministic): Open a DEFERRED WAL read snapshot at v1, commit external v2
        // writes on a background thread while the snapshot is active, and verify the snapshot
        // reader still observes consistent (v1 body, v1 revision) pairs — never (v1 body, v2 rev).
        let snapshot_acquired = Arc::new(Barrier::new(2));
        let write_committed = Arc::new(Barrier::new(2));
        let writer_lib = Arc::clone(&library);
        let writer_acq = Arc::clone(&snapshot_acquired);
        let writer_done = Arc::clone(&write_committed);
        let writer_thread = std::thread::spawn(move || {
            writer_acq.wait();
            writer_lib
                .with_tx(|tx| {
                    tx.execute(
                        "UPDATE presets SET raw_json = ?1, revision = 3 WHERE preset_type = ?2 AND name = 'Shared'",
                        params![
                            r#"{"name":"Shared","marker":"v2","version":3}"#,
                            preset_type_db_key(&PresetType::OpenAI)
                        ],
                    )
                    .map_err(|e| map_sqlite_error("update Shared to v2", e))?;
                    tx.execute(
                        "UPDATE presets SET raw_json = ?1, revision = 4 WHERE preset_type = ?2 AND name = 'Alpaca'",
                        params![
                            r#"{"name":"Alpaca","input_sequence":"v2","version":4}"#,
                            preset_type_db_key(&PresetType::Instruct)
                        ],
                    )
                    .map_err(|e| map_sqlite_error("update Alpaca to v2", e))?;
                    tx.execute(
                        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, '4')",
                        [crate::sqlite::PRESETS_REVISION_WATERMARK_KEY],
                    )
                    .map_err(|e| map_sqlite_error("advance preset watermark", e))?;
                    Ok(())
                })
                .expect("external commit succeeds");
            writer_done.wait();
        });

        let snapshot_v1 = library
            .with_read(|conn| {
                // Force DEFERRED transaction to acquire its WAL read snapshot at v1.
                let _: i64 = conn
                    .query_row("SELECT COUNT(*) FROM presets", [], |row| row.get(0))
                    .map_err(|e| map_sqlite_error("acquire snapshot", e))?;
                snapshot_acquired.wait();
                write_committed.wait();
                let (rows, _) =
                    SqliteSettingsRepository::read_sqlite_presets_snapshot_on_conn(conn)?;
                Ok(SqliteSettingsRepository::build_presets_snapshot(
                    rows,
                    Vec::new(),
                ))
            })
            .expect("single-snapshot read succeeds");
        writer_thread.join().expect("join writer thread");

        let shared_idx_v1 = snapshot_v1
            .openai_setting_names
            .iter()
            .position(|n| n == "Shared")
            .unwrap();
        let shared_body_v1: Value =
            serde_json::from_str(&snapshot_v1.openai_settings[shared_idx_v1]).unwrap();
        assert_eq!(shared_body_v1["marker"], "v1");
        assert_eq!(shared_body_v1["version"], 1);
        assert_eq!(
            snapshot_v1.preset_revisions["openai"]["Shared"], 1,
            "snapshot must pair v1 OpenAI body with revision 1"
        );
        let alpaca_body_v1: Value =
            serde_json::from_str(snapshot_v1.instruct_presets[0].get()).unwrap();
        assert_eq!(alpaca_body_v1["input_sequence"], "v1");
        assert_eq!(alpaca_body_v1["version"], 2);
        assert_eq!(
            snapshot_v1.preset_revisions["instruct"]["Alpaca"], 2,
            "snapshot must pair v1 Instruct body with revision 2"
        );

        // Fresh snapshot now observes consistent (v2 body, v2 revision) pairs.
        let snapshot_v2 = settings_repo.get_presets_snapshot().await.unwrap();
        let shared_idx_v2 = snapshot_v2
            .openai_setting_names
            .iter()
            .position(|n| n == "Shared")
            .unwrap();
        let shared_body_v2: Value =
            serde_json::from_str(&snapshot_v2.openai_settings[shared_idx_v2]).unwrap();
        assert_eq!(shared_body_v2["marker"], "v2");
        assert_eq!(shared_body_v2["version"], 3);
        assert_eq!(snapshot_v2.preset_revisions["openai"]["Shared"], 3);

        // Part 2 (Concurrent): Interleave 30 preset writes with 50 concurrent snapshot reads and
        // assert every preset body's version tag ALWAYS equals its snapshot revision.
        let writer_presets = Arc::clone(&preset_repo);
        let writer = tokio::spawn(async move {
            let mut shared_rev = 3_i64;
            let mut alpaca_rev = 4_i64;
            for (step, next_expected_rev) in (0..30).zip(5_i64..) {
                if step % 2 == 0 {
                    let body = format!(r#"{{"version":{next_expected_rev},"step":{step}}}"#);
                    let actual = writer_presets
                        .save_preset_with_revision(
                            "Shared",
                            &PresetType::OpenAI,
                            JsonDocument::parse(body.as_bytes()).unwrap(),
                            Some(shared_rev),
                        )
                        .await
                        .expect("sequential Shared update");
                    assert_eq!(actual, next_expected_rev);
                    shared_rev = actual;
                } else {
                    let body = format!(r#"{{"version":{next_expected_rev},"step":{step}}}"#);
                    let actual = writer_presets
                        .save_preset_with_revision(
                            "Alpaca",
                            &PresetType::Instruct,
                            JsonDocument::parse(body.as_bytes()).unwrap(),
                            Some(alpaca_rev),
                        )
                        .await
                        .expect("sequential Alpaca update");
                    assert_eq!(actual, next_expected_rev);
                    alpaca_rev = actual;
                }
            }
        });

        let reader_settings = Arc::clone(&settings_repo);
        let reader = tokio::spawn(async move {
            for _ in 0..50 {
                let snap = reader_settings.get_presets_snapshot().await.unwrap();
                let shared_idx = snap
                    .openai_setting_names
                    .iter()
                    .position(|n| n == "Shared")
                    .expect("Shared present");
                let shared_body: Value =
                    serde_json::from_str(&snap.openai_settings[shared_idx]).unwrap();
                assert_eq!(
                    shared_body["version"].as_i64(),
                    Some(snap.preset_revisions["openai"]["Shared"]),
                    "OpenAI body version must match snapshot revision"
                );

                let alpaca_body: Value =
                    serde_json::from_str(snap.instruct_presets[0].get()).unwrap();
                assert_eq!(
                    alpaca_body["version"].as_i64(),
                    Some(snap.preset_revisions["instruct"]["Alpaca"]),
                    "Instruct body version must match snapshot revision"
                );
            }
        });

        writer.await.unwrap();
        reader.await.unwrap();
    }
}
