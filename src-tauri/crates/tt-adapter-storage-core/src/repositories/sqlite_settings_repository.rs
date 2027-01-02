use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use super::cleanup_verified_legacy_json_files;
use crate::commit_stage::{CommitSessions, PageGeneration};
use crate::file_system::list_files_with_extension_blocking;
use crate::preset_file_naming::load_named_preset_files;
use crate::repositories::settings_fields::{
    UserSettingsSections, read_legacy_flat_tauritavern_settings,
};
use crate::repositories::sqlite_preset_repository::{
    ALL_PRESET_TYPES, META_LEGACY_PRESETS_MIGRATED, preset_type_db_key, preset_type_from_db_key,
    validate_preset_name,
};
use crate::sillytavern_sorting::{
    compare_js_default, compare_sillytavern_name, sort_strings_sillytavern_name,
};
use crate::sqlite::migration::{file_mtime_ms, finalize_sha256_hex, sha256_hex};
use crate::sqlite::{
    SqliteLibrary, exec, map_sqlite_error, now_epoch_ms, query_optional, query_vec,
};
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
    ChatBackupSettings, DynamicThemeSettings, RequestProxySettings, SettingsSnapshot,
    TauriTavernSettings,
};
use tt_ports::database::SQLITE_IMPORT_STATE_FILE;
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

pub const META_LEGACY_MOVING_UI_MIGRATED: &str = "moving_ui_legacy_files_migrated_v9";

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
    /// Snapshot cache keyed by `SqliteLibrary::mutation_epoch()` so repeated reads within the
    /// same compile/request share an `Arc<StoredUserSettings>` without redundant 5-section JSON
    /// parse/merge/repair/hash work or deep clones, while strictly invalidating after any SQLite
    /// write or reopen.
    user_settings_cache: Mutex<Option<(u64, Arc<StoredUserSettings>)>>,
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
            user_settings_cache: Mutex::new(None),
        }
    }

    fn cached_user_settings(&self, epoch: u64) -> Option<Arc<StoredUserSettings>> {
        let mut guard = self
            .user_settings_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_ref() {
            Some((cached_epoch, stored)) if *cached_epoch == epoch => Some(Arc::clone(stored)),
            Some((cached_epoch, _)) if *cached_epoch < epoch => {
                // Release stale settings snapshot immediately when a newer epoch is observed.
                *guard = None;
                None
            }
            _ => None,
        }
    }

    fn store_cached_user_settings(&self, epoch: u64, stored: &Arc<StoredUserSettings>) {
        let mut guard = self
            .user_settings_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_epoch, _)) = guard.as_ref()
            && *cached_epoch > epoch
        {
            return;
        }
        if self.library.mutation_epoch() != epoch {
            return;
        }
        *guard = Some((epoch, Arc::clone(stored)));
    }

    pub fn clear_user_settings_cache(&self) {
        let mut guard = self
            .user_settings_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    pub async fn cleanup_orphaned_commit_staging(&self) {
        self.commit_sessions.cleanup_orphans().await;
    }

    pub const GLOBAL_VARIABLES_NATIVE_KEY: &'static str = "global_variables_v1";

    fn section_index(name: &str) -> Option<usize> {
        SECTION_KEYS.iter().position(|&key| key == name)
    }

    fn digests_from_texts(texts: &[Vec<u8>; 5]) -> [[u8; 32]; 5] {
        std::array::from_fn(|idx| Sha256::digest(&texts[idx]).into())
    }

    fn compute_revision_from_digests(digests: &[[u8; 32]; 5]) -> UserSettingsRevision {
        let mut hasher = Sha256::new();
        for digest in digests {
            hasher.update(digest);
        }
        UserSettingsRevision {
            hash_algorithm: REVISION_ALGORITHM.into(),
            settings_hash: finalize_sha256_hex(hasher),
        }
    }

    fn compute_section_hashes_from_digests(digests: &[[u8; 32]; 5]) -> BTreeMap<String, String> {
        SECTION_KEYS
            .iter()
            .zip(digests)
            .map(|(key, digest)| ((*key).to_string(), encode_sha256_hex(digest)))
            .collect()
    }

    #[cfg(test)]
    fn compute_revision(texts: &[Vec<u8>; 5]) -> UserSettingsRevision {
        Self::compute_revision_from_digests(&Self::digests_from_texts(texts))
    }

    #[cfg(test)]
    fn compute_section_hashes(texts: &[Vec<u8>; 5]) -> BTreeMap<String, String> {
        Self::compute_section_hashes_from_digests(&Self::digests_from_texts(texts))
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

    fn read_stored_section_digests(
        conn: &rusqlite::Connection,
    ) -> Result<[[u8; 32]; 5], DomainError> {
        let empty_digest: [u8; 32] = Sha256::digest(b"").into();
        let mut digests = [empty_digest; 5];
        let mut fallback_sections = Vec::<(usize, String)>::new();
        {
            let mut stmt = conn
                .prepare_cached("SELECT section, sha256 FROM settings_sections")
                .map_err(|e| map_sqlite_error("Prepare read settings_sections digests", e))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| map_sqlite_error("Query settings_sections digests", e))?;
            for row in rows {
                let (section, stored_sha) =
                    row.map_err(|e| map_sqlite_error("Read settings_section digest row", e))?;
                let Some(idx) = Self::section_index(&section) else {
                    continue;
                };
                if let Some(parsed) = decode_sha256_hex(&stored_sha) {
                    digests[idx] = parsed;
                } else {
                    fallback_sections.push((idx, section));
                }
            }
        }
        for (idx, section) in fallback_sections {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT raw_json FROM settings_sections WHERE section = ?1",
                    [&section],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| map_sqlite_error("Fallback read settings_section raw_json", e))?;
            if let Some(raw) = raw {
                digests[idx] = Sha256::digest(raw.as_bytes()).into();
            }
        }
        Ok(digests)
    }

    fn persist_section_with_digest_in_tx(
        tx: &rusqlite::Transaction<'_>,
        section_key: &str,
        bytes: &[u8],
        digest: &[u8; 32],
        now: i64,
    ) -> Result<(), DomainError> {
        let text = std::str::from_utf8(bytes).map_err(|e| {
            DomainError::InvalidData(format!("Settings section invalid UTF-8: {e}"))
        })?;
        let digest_hex = encode_sha256_hex(digest);
        tx.execute(
            "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![section_key, text, digest_hex, now],
        )
        .map_err(|e| map_sqlite_error("Persist settings_section", e))?;
        Ok(())
    }

    fn persist_section_in_tx(
        tx: &rusqlite::Transaction<'_>,
        section_key: &str,
        bytes: &[u8],
        now: i64,
    ) -> Result<(), DomainError> {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        Self::persist_section_with_digest_in_tx(tx, section_key, bytes, &digest, now)
    }

    pub fn write_global_variables_in_tx(
        tx: &rusqlite::Transaction<'_>,
        update: GlobalVariablesUpdate,
        now: i64,
    ) -> Result<GlobalVariablesWriteResult, DomainError> {
        let digests = Self::read_stored_section_digests(tx)?;
        let revision = Self::compute_revision_from_digests(&digests);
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

    fn has_legacy_template_globals(conn: &rusqlite::Connection) -> Result<bool, DomainError> {
        conn.query_row(
            "SELECT 1 FROM native_settings WHERE key = ?1",
            [LEGACY_TEMPLATE_GLOBAL_VARS_KEY],
            |_| Ok(()),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Check legacy global variables", e))
        .map(|row| row.is_some())
    }

    fn core_has_global_variables_key(core: &mut JsonDocument) -> Result<bool, DomainError> {
        if !core
            .get_raw("extension_settings")
            .is_some_and(|raw| raw.get().contains("\"variables\""))
        {
            return Ok(false);
        }
        Ok(core
            .object_mut(&["extension_settings", "variables"])
            .map_err(|e| DomainError::InvalidData(format!("Invalid variable settings: {e}")))?
            .is_some_and(|vars| vars.get_raw("global").is_some()))
    }

    fn assemble_stored_user_settings(
        texts: &[Vec<u8>; 5],
        split_sections: [JsonDocument; 5],
        authoritative_globals: Option<&GlobalVariablesMap>,
    ) -> Result<StoredUserSettings, DomainError> {
        let digests = Self::digests_from_texts(texts);
        let revision = Self::compute_revision_from_digests(&digests);
        let section_hashes = Self::compute_section_hashes_from_digests(&digests);
        let mut merged = UserSettingsSections::from_files(split_sections)
            .into_settings()
            .map_err(|e| DomainError::InvalidData(format!("Invalid settings merge: {e}")))?;
        if let Some(vars) = authoritative_globals {
            Self::merge_global_variables_into_doc(&mut merged, vars)?;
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
    }

    fn try_load_user_settings_read_only(
        conn: &rusqlite::Connection,
    ) -> Result<Option<StoredUserSettings>, DomainError> {
        let stored = Self::read_stored_texts(conn)?;
        if stored.iter().any(Vec::is_empty) {
            return Ok(None);
        }
        let Ok(core_doc) = JsonDocument::parse(&stored[CORE_INDEX]) else {
            return Ok(None);
        };
        let mut split_sections = UserSettingsSections::split(core_doc)
            .map_err(|e| DomainError::InvalidData(format!("Invalid settings core: {e}")))?
            .into_files();
        for idx in 0..CORE_INDEX {
            if !split_sections[idx].is_empty() {
                return Ok(None);
            }
            let Ok(doc) = JsonDocument::parse(&stored[idx]) else {
                return Ok(None);
            };
            split_sections[idx] = doc;
        }

        let decoupled_globals =
            Self::read_global_variables_entry_on_conn(conn)?.map(|(vars, _)| vars);
        if Self::has_legacy_template_globals(conn)?
            || Self::core_has_global_variables_key(&mut split_sections[CORE_INDEX])?
        {
            return Ok(None);
        }

        Self::assemble_stored_user_settings(&stored, split_sections, decoupled_globals.as_ref())
            .map(Some)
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
        let mut current_digests = Self::read_stored_section_digests(tx)?;
        if let Some(expected_rev) = expected {
            let current_rev = Self::compute_revision_from_digests(&current_digests);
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
            let next_digest: [u8; 32] = Sha256::digest(&next_bytes).into();
            if next_digest != current_digests[idx] {
                Self::persist_section_with_digest_in_tx(
                    tx,
                    SECTION_KEYS[idx],
                    &next_bytes,
                    &next_digest,
                    now,
                )?;
                current_digests[idx] = next_digest;
            }
        }

        Ok(SettingsCommitResult {
            revision: Self::compute_revision_from_digests(&current_digests),
            section_hashes: Self::compute_section_hashes_from_digests(&current_digests),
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

        let mut current_digests = Self::read_stored_section_digests(tx)?;
        let current_section_hashes = Self::compute_section_hashes_from_digests(&current_digests);
        let current_revision = Self::compute_revision_from_digests(&current_digests);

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
            let next_digest: [u8; 32] = Sha256::digest(&next_bytes).into();
            if next_digest != current_digests[idx] {
                Self::persist_section_with_digest_in_tx(
                    tx,
                    SECTION_KEYS[idx],
                    &next_bytes,
                    &next_digest,
                    now,
                )?;
                current_digests[idx] = next_digest;
            }
        }

        Ok(SettingsCommitResult {
            revision: Self::compute_revision_from_digests(&current_digests),
            section_hashes: Self::compute_section_hashes_from_digests(&current_digests),
            personas,
        })
    }

    /// Idempotently imports legacy on-disk `<user_dir>/movingUI/*.json` presets into
    /// SQLite `moving_ui_presets`, records `META_LEGACY_MOVING_UI_MIGRATED = "1"` in the
    /// same transaction, and post-commit removes ONLY those verified-migrated regular JSON
    /// files whose exact content is stored in SQLite (leaving corrupt, non-JSON, and
    /// divergent files untouched).
    pub async fn migrate_legacy_moving_ui_files(&self) -> Result<usize, DomainError> {
        let already_migrated = self
            .library
            .read_async(|conn| {
                let marker: Option<String> = query_optional(
                    conn,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_LEGACY_MOVING_UI_MIGRATED],
                    |row| row.get(0),
                    "Check legacy movingUI migration marker",
                )?;
                Ok(marker.as_deref() == Some("1"))
            })
            .await?;
        if already_migrated {
            super::recover_interrupted_legacy_json_claims(self.user_dir.clone()).await;
            return Ok(0);
        }

        struct StagedMovingUiFile {
            name: String,
            raw_json: String,
            mtime_ms: i64,
            path: PathBuf,
            byte_len: u64,
            sha256: String,
            eligible_for_cleanup: bool,
        }

        let dir = self.user_dir.join("movingUI");
        let root_for_scan = self.user_dir.clone();
        let staged = tokio::task::spawn_blocking(move || -> Result<Vec<StagedMovingUiFile>, DomainError> {
            let dir_is_symlink = match std::fs::symlink_metadata(&dir) {
                Ok(meta) => meta.file_type().is_symlink(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(error) => {
                    return Err(DomainError::InternalError(format!(
                        "Failed to inspect movingUI directory '{}': {error}",
                        dir.display()
                    )));
                }
            };
            match std::fs::metadata(&dir) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    return Err(DomainError::InternalError(format!(
                        "MovingUI directory path '{}' exists but is not a directory",
                        dir.display()
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(error) => {
                    return Err(DomainError::InternalError(format!(
                        "Failed to inspect movingUI directory '{}': {error}",
                        dir.display()
                    )));
                }
            }
            let canon_root = std::fs::canonicalize(&root_for_scan).ok();

            let entries = std::fs::read_dir(&dir).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to read movingUI directory '{}': {error}",
                    dir.display()
                ))
            })?;
            let mut paths = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to enumerate movingUI directory '{}': {error}",
                        dir.display()
                    ))
                })?;
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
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
                                "Failed to resolve symlink movingUI preset '{}': {error}",
                                path.display()
                            ))
                        })?
                        .is_file()
                } else {
                    false
                };
                if is_file {
                    let eligible_for_cleanup = !dir_is_symlink
                        && file_type.is_file()
                        && !file_type.is_symlink()
                        && canon_root.as_deref().is_some_and(|cr| {
                            super::is_verified_contained_regular_file(&root_for_scan, cr, &path)
                        });
                    paths.push((path, eligible_for_cleanup));
                }
            }
            paths.sort_by(|a, b| a.0.cmp(&b.0));

            let mut out = Vec::with_capacity(paths.len());
            for (path, eligible_for_cleanup) in paths {
                let Some(stem) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.trim().is_empty())
                else {
                    tracing::warn!(
                        path = %path.display(),
                        "Skipped legacy movingUI preset with invalid filename during SQLite migration"
                    );
                    continue;
                };
                let bytes = std::fs::read(&path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to read legacy movingUI preset '{}': {error}",
                        path.display()
                    ))
                })?;
                let Ok(raw_json) = String::from_utf8(bytes) else {
                    tracing::warn!(
                        path = %path.display(),
                        "Skipped non-UTF-8 legacy movingUI preset during SQLite migration"
                    );
                    continue;
                };
                let is_valid_object = raw_json.trim_start().starts_with('{')
                    && serde_json::from_str::<serde::de::IgnoredAny>(&raw_json).is_ok();
                if !is_valid_object {
                    tracing::warn!(
                        path = %path.display(),
                        "Skipped invalid legacy movingUI preset JSON during SQLite migration"
                    );
                    continue;
                }
                let byte_len = raw_json.len() as u64;
                let digest = sha256_hex(raw_json.as_bytes());
                let mtime_ms = file_mtime_ms(&path);
                out.push(StagedMovingUiFile {
                    name: stem.to_owned(),
                    raw_json,
                    mtime_ms,
                    path,
                    byte_len,
                    sha256: digest,
                    eligible_for_cleanup,
                });
            }
            Ok(out)
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("MovingUI legacy migration scan failed: {error}"))
        })??;

        let (imported, cleanup_candidates) = self
            .library
            .tx_async(move |tx| {
                let marker: Option<String> = query_optional(
                    tx,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [META_LEGACY_MOVING_UI_MIGRATED],
                    |row| row.get(0),
                    "Check legacy movingUI migration marker inside transaction",
                )?;
                if marker.as_deref() == Some("1") {
                    return Ok((0usize, Vec::new()));
                }

                let mut imported = 0usize;
                let mut cleanup_candidates: Vec<(PathBuf, u64, String)> = Vec::new();
                for item in staged {
                    let affected = exec(
                        tx,
                        "INSERT OR IGNORE INTO moving_ui_presets (name, raw_json, updated_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![&item.name, &item.raw_json, item.mtime_ms],
                        "Import legacy movingUI preset into SQLite",
                    )?;
                    imported += affected;

                    let stored_raw: Option<String> = query_optional(
                        tx,
                        "SELECT raw_json FROM moving_ui_presets WHERE name = ?1",
                        [&item.name],
                        |row| row.get(0),
                        "Verify migrated movingUI preset in SQLite",
                    )?;
                    if item.eligible_for_cleanup
                        && stored_raw.as_deref() == Some(item.raw_json.as_str())
                    {
                        cleanup_candidates.push((item.path, item.byte_len, item.sha256));
                    }
                }

                exec(
                    tx,
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, '1')",
                    [META_LEGACY_MOVING_UI_MIGRATED],
                    "Record legacy movingUI migration marker",
                )?;
                Ok((imported, cleanup_candidates))
            })
            .await?;

        cleanup_verified_legacy_json_files(self.user_dir.clone(), cleanup_candidates).await;
        Ok(imported)
    }

    /// Inserts a bundled default movingUI preset row into SQLite `moving_ui_presets`
    /// if no row with `name` already exists (`INSERT OR IGNORE`), preserving any
    /// existing user edits.
    pub async fn seed_moving_ui_preset_if_absent_in_library(
        library: &Arc<SqliteLibrary>,
        name: &str,
        raw_json: &str,
    ) -> Result<bool, DomainError> {
        let name = validate_preset_name(name)?.to_owned();
        JsonDocument::parse(raw_json.as_bytes()).map_err(|error| {
            DomainError::InvalidData(format!(
                "Invalid default movingUI preset JSON for '{name}': {error}"
            ))
        })?;
        let raw_json = raw_json.to_owned();
        let now = now_epoch_ms();
        let affected = library
            .tx_async(move |tx| {
                tx.execute(
                    "INSERT OR IGNORE INTO moving_ui_presets (name, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![name, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Seed default movingUI preset into SQLite", e))
            })
            .await?;
        Ok(affected > 0)
    }

    fn raw_objects_from_named_rows(mut items: Vec<(String, String)>) -> Vec<Box<RawValue>> {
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
        out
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
            PresetType::OpenAI => 0,
            PresetType::Reasoning => 1,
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
        let mut buckets: [Vec<(String, String, i64)>; 2] = Default::default();
        let mut seen: [HashSet<String>; 2] = Default::default();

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

        let [openai_items, reasoning_items] = buckets;

        let (openai_settings, openai_setting_names) = split_ai(openai_items);

        PresetsSettingsSnapshot {
            openai_settings,
            openai_setting_names,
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
                let items: Vec<(String, String)> = query_vec(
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
                Ok(Self::raw_objects_from_named_rows(items))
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

/// Lightweight strictly read-only lookup of `request_proxy` used before window creation.
///
/// Guarantees:
/// - Never creates `_tauritavern/` or `library.db`.
/// - Never opens a SQLite write connection, runs schema migrations, executes `VACUUM`,
///   or performs interrupted archive-import recovery.
/// - Safely returns `RequestProxySettings::default()` when no settings exist yet or when
///   `native_settings` has not been created yet.
pub fn read_request_proxy_readonly(data_root: &Path) -> Result<RequestProxySettings, DomainError> {
    let db_path = crate::sqlite::library_db_path(data_root);
    if db_path
        .parent()
        .is_some_and(|private_root| private_root.join(SQLITE_IMPORT_STATE_FILE).exists())
    {
        return Ok(RequestProxySettings::default());
    }

    if !db_path.is_file() {
        return read_legacy_flat_request_proxy(&data_root.join("default-user"));
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&db_path, flags).map_err(|error| {
        map_sqlite_error(
            &format!("Open read-only SQLite settings at {}", db_path.display()),
            error,
        )
    })?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")
        .map_err(|error| map_sqlite_error("Configure read-only SQLite settings PRAGMAs", error))?;

    let flat_migration_completed = if sqlite_table_exists(&conn, "schema_meta")? {
        let state: Option<String> = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                [crate::sqlite::migration::META_FLAT_MIGRATION_STATE],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| map_sqlite_error("Read schema_meta flat migration state", error))?;
        state.as_deref() == Some(crate::sqlite::migration::MIGRATION_STATE_COMPLETED)
    } else {
        false
    };

    if !flat_migration_completed && crate::sqlite::migration::has_legacy_flat_data(data_root)? {
        return read_legacy_flat_request_proxy(&data_root.join("default-user"));
    }

    if !sqlite_table_exists(&conn, "native_settings")? {
        return Ok(RequestProxySettings::default());
    }

    let stored_core: Option<String> = conn
        .query_row(
            "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| map_sqlite_error("Read native tauritavern settings (read-only)", error))?;

    match stored_core {
        Some(text) => parse_request_proxy_from_native_json(&text, "SQLite native_settings"),
        None => Ok(RequestProxySettings::default()),
    }
}

fn sqlite_table_exists(conn: &Connection, table_name: &str) -> Result<bool, DomainError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| map_sqlite_error("Inspect sqlite_master table existence", error))?;
    Ok(exists.is_some())
}

fn read_legacy_flat_request_proxy(
    settings_dir: &Path,
) -> Result<RequestProxySettings, DomainError> {
    let path = settings_dir.join("tauritavern-settings.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => parse_request_proxy_from_native_json(&text, &path.display().to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(RequestProxySettings::default())
        }
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to read {}: {error}",
            path.display()
        ))),
    }
}

fn parse_request_proxy_from_native_json(
    text: &str,
    source: &str,
) -> Result<RequestProxySettings, DomainError> {
    #[derive(serde::Deserialize)]
    struct RequestProxyOnly {
        #[serde(default)]
        request_proxy: RequestProxySettings,
    }

    let parsed: RequestProxyOnly = serde_json::from_str(text).map_err(|error| {
        DomainError::InvalidData(format!(
            "Invalid request proxy settings in {source}: {error}"
        ))
    })?;
    Ok(parsed.request_proxy)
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

    async fn load_shared_user_settings(&self) -> Result<Arc<StoredUserSettings>, DomainError> {
        let epoch_before = self.library.mutation_epoch();
        if let Some(cached) = self.cached_user_settings(epoch_before) {
            return Ok(cached);
        }

        if let Some(loaded) = self
            .library
            .read_async(Self::try_load_user_settings_read_only)
            .await?
        {
            let shared = Arc::new(loaded);
            self.store_cached_user_settings(epoch_before, &shared);
            return Ok(shared);
        }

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
                        if !stored[idx].is_empty()
                            && let Ok(mut existing) = JsonDocument::parse(&stored[idx])
                        {
                            existing
                                .merge(std::mem::take(&mut split_sections[idx]))
                                .map_err(|e| {
                                    DomainError::InvalidData(format!(
                                        "Invalid settings section {}: {e}",
                                        SECTION_KEYS[idx]
                                    ))
                                })?;
                            split_sections[idx] = existing;
                        }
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
                let has_legacy_template = Self::has_legacy_template_globals(tx)?;

                let core = &mut split_sections[CORE_INDEX];
                if Self::core_has_global_variables_key(core)? {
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

                Self::assemble_stored_user_settings(
                    &texts,
                    split_sections,
                    authoritative_globals.as_ref(),
                )
            })
            .await
            .map(Arc::new)
    }

    async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
        let shared = self.load_shared_user_settings().await?;
        Ok(Arc::try_unwrap(shared).unwrap_or_else(|arc| (*arc).clone()))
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
                let digests = Self::read_stored_section_digests(conn)?;
                Ok((vars, Self::compute_revision_from_digests(&digests)))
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
                    "SELECT name, raw_json, updated_at_ms FROM moving_ui_presets ORDER BY name ASC",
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
                // Once legacy flat presets and movingUI presets are migrated into SQLite,
                // ZERO preset directories are scanned on disk (only `User Avatars` remains).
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
                let moving_ui_migrated = conn
                    .query_row(
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        [META_LEGACY_MOVING_UI_MIGRATED],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check legacy movingUI migration marker", e))?
                    .as_deref()
                    == Some("1");
                let mut fs_entries: Vec<(String, u64, u128)> = Vec::new();
                if !legacy_migrated {
                    for preset_type in &ALL_PRESET_TYPES {
                        collect_fs_sig(
                            &user_dir,
                            preset_type.directory_name(),
                            true,
                            &mut fs_entries,
                        )?;
                    }
                }
                if !moving_ui_migrated {
                    collect_fs_sig(&user_dir, "movingUI", true, &mut fs_entries)?;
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
        let (mut items, moving_ui_migrated): (Vec<(String, String)>, bool) = self
            .library
            .read_async(|conn| {
                let rows = query_vec(
                    conn,
                    "SELECT name, raw_json FROM moving_ui_presets",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                    [
                        "Prepare read moving_ui_presets",
                        "Query moving_ui_presets",
                        "Collect moving_ui_presets",
                    ],
                )?;
                let migrated: Option<String> = conn
                    .query_row(
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        [META_LEGACY_MOVING_UI_MIGRATED],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check legacy movingUI migration marker", e))?;
                Ok((rows, migrated.as_deref() == Some("1")))
            })
            .await?;

        if moving_ui_migrated {
            // Once startup migration has completed, SQLite `moving_ui_presets` is strictly
            // authoritative: zero disk scan and deleted presets never resurrect.
            return Ok(Self::raw_objects_from_named_rows(items));
        }

        let mut seen_names: HashSet<String> = items.iter().map(|(name, _)| name.clone()).collect();
        let dir = self.user_dir.join("movingUI");
        let legacy_files = tokio::task::spawn_blocking(move || {
            let paths = list_files_with_extension_blocking(&dir, "json")?;
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                let Some(stem) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.trim().is_empty())
                else {
                    continue;
                };
                match std::fs::read_to_string(&path) {
                    Ok(text) => {
                        if RawValue::from_string(text.clone())
                            .is_ok_and(|raw| raw.get().trim_start().starts_with('{'))
                        {
                            out.push((stem.to_owned(), text));
                        }
                    }
                    Err(e) => tracing::warn!(
                        "Failed to read legacy movingUI preset {}: {e}",
                        path.display()
                    ),
                }
            }
            Ok::<_, DomainError>(out)
        })
        .await
        .map_err(|e| {
            DomainError::InternalError(format!("MovingUI preset read task failed: {e}"))
        })??;

        for (name, text) in legacy_files {
            if seen_names.insert(name.clone()) {
                items.push((name, text));
            }
        }
        Ok(Self::raw_objects_from_named_rows(items))
    }

    async fn get_quick_reply_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_table_raw_objects("quick_replies").await
    }

    async fn get_reasoning_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError> {
        self.read_presets_raw_objects(&PresetType::Reasoning).await
    }

    async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        self.read_ai_settings(&PresetType::OpenAI).await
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
                let mut digests = Self::read_stored_section_digests(tx)?;
                let stored_core = query_optional(
                    tx,
                    "SELECT raw_json FROM settings_sections WHERE section = ?1",
                    [SECTION_KEYS[CORE_INDEX]],
                    |row| row.get::<_, String>(0),
                    "Read core settings section",
                )?
                .map(String::into_bytes)
                .unwrap_or_default();
                let default_files = defaults.files()?;
                let now = now_epoch_ms();
                let mut baseline_digests = digests;
                let (core_bytes, mut core_doc) = Self::load_or_init_section(
                    tx,
                    CORE_INDEX,
                    &stored_core,
                    &default_files[CORE_INDEX],
                    now,
                )?;
                if stored_core.is_empty() {
                    baseline_digests[CORE_INDEX] = Sha256::digest(&core_bytes).into();
                }
                let previous = Self::compute_revision_from_digests(&baseline_digests);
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
                let next_digest: [u8; 32] = Sha256::digest(&next_bytes).into();
                if next_bytes != core_bytes {
                    Self::persist_section_with_digest_in_tx(
                        tx,
                        SECTION_KEYS[CORE_INDEX],
                        &next_bytes,
                        &next_digest,
                        now,
                    )?;
                }
                digests[CORE_INDEX] = next_digest;
                let current = Self::compute_revision_from_digests(&digests);
                Ok((names, SettingsRevisionTransition { previous, current }))
            })
            .await
    }
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, pair) in out.iter_mut().zip(pairs) {
        let hi = decode_hex_nibble(pair[0])?;
        let lo = decode_hex_nibble(pair[1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn encode_sha256_hex(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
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
    async fn extension_store_namespace_usage_aggregates_and_deletes_only_the_target() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let blobs = temp.path().join("extension-store");
        let repo = SqliteExtensionStoreRepository::new(
            Arc::clone(&library),
            blobs.clone(),
            temp.path().join("staging"),
            Arc::default(),
            4096,
        );

        for (namespace, json) in [("small", "{}"), ("large", r#"{"long":"0123456789"}"#)] {
            let commit = repo
                .begin_commit(namespace, "main", "settings", WriteOperation::SetJson)
                .await
                .unwrap();
            repo.append_commit(&commit.session_id, 0, json.as_bytes())
                .await
                .unwrap();
            repo.finish_commit(&commit.session_id, json.len() as u64)
                .await
                .unwrap();
        }
        let blob = repo
            .begin_commit("small", "main", "asset", WriteOperation::SetBlob)
            .await
            .unwrap();
        repo.append_commit(&blob.session_id, 0, b"blob-data")
            .await
            .unwrap();
        repo.finish_commit(&blob.session_id, 9).await.unwrap();

        let internal = blobs.join(".tauritavern").join("blobs").join("main");
        std::fs::create_dir_all(&internal).unwrap();
        std::fs::write(internal.join("hidden"), b"secret").unwrap();
        let usage = repo.list_namespaces().await.unwrap();
        assert_eq!(
            usage
                .iter()
                .map(|item| item.namespace.as_str())
                .collect::<Vec<_>>(),
            vec!["large", "small"]
        );
        assert_eq!(usage[0].json_entries, 1);
        assert_eq!(usage[1].blob_entries, 1);
        assert_eq!(usage[1].total_bytes, 11);

        assert!(repo.delete_namespace("small").await.unwrap());
        assert!(!repo.delete_namespace("small").await.unwrap());
        assert_eq!(
            repo.list_namespaces()
                .await
                .unwrap()
                .iter()
                .map(|item| item.namespace.as_str())
                .collect::<Vec<_>>(),
            vec!["large"]
        );
        assert!(repo.delete_namespace(".tauritavern").await.is_err());
        assert!(repo.delete_namespace("bad/name").await.is_err());
        assert!(internal.join("hidden").is_file());

        let empty_namespace = blobs.join("empty");
        std::fs::create_dir_all(empty_namespace.join("blobs")).unwrap();
        assert!(repo.delete_namespace("empty").await.unwrap());
        assert!(!empty_namespace.exists());
    }

    #[tokio::test]
    async fn extension_store_namespace_delete_restores_blobs_when_sqlite_delete_fails() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let blobs = temp.path().join("extension-store");
        let repo = SqliteExtensionStoreRepository::new(
            Arc::clone(&library),
            blobs.clone(),
            temp.path().join("staging"),
            Arc::default(),
            4096,
        );
        let commit = repo
            .begin_commit("rollback", "main", "asset", WriteOperation::SetBlob)
            .await
            .unwrap();
        repo.append_commit(&commit.session_id, 0, b"preserve-this-blob")
            .await
            .unwrap();
        repo.finish_commit(&commit.session_id, 18).await.unwrap();
        let json = repo
            .begin_commit("rollback", "main", "settings", WriteOperation::SetJson)
            .await
            .unwrap();
        repo.append_commit(&json.session_id, 0, b"{}")
            .await
            .unwrap();
        repo.finish_commit(&json.session_id, 2).await.unwrap();

        library
            .write_async(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER reject_extension_kv_delete BEFORE DELETE ON extension_kv
                     BEGIN SELECT RAISE(ABORT, 'delete blocked for test'); END;",
                )
                .map_err(|error| map_sqlite_error("Create deletion failure trigger", error))
            })
            .await
            .unwrap();

        assert!(repo.delete_namespace("rollback").await.is_err());
        assert_eq!(
            std::fs::read(blobs.join("rollback/blobs/main/asset")).unwrap(),
            b"preserve-this-blob"
        );
        let namespace = blobs.join("rollback");
        let names = std::fs::read_dir(&namespace)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["blobs"]);
    }

    #[tokio::test]
    async fn extension_store_blob_scan_skips_non_directory_blob_roots_and_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let blobs = temp.path().join("extension-store");
        let repo = SqliteExtensionStoreRepository::new(
            Arc::clone(&library),
            blobs.clone(),
            temp.path().join("staging"),
            Arc::default(),
            4096,
        );
        std::fs::create_dir_all(blobs.join("regular-file")).unwrap();
        std::fs::write(blobs.join("regular-file").join("blobs"), b"not a directory").unwrap();
        #[cfg(unix)]
        {
            let external = temp.path().join("external");
            std::fs::create_dir_all(external.join("main")).unwrap();
            std::fs::write(external.join("main").join("asset"), b"outside").unwrap();
            let namespace = blobs.join("linked");
            std::fs::create_dir_all(&namespace).unwrap();
            std::os::unix::fs::symlink(&external, namespace.join("blobs")).unwrap();
            assert!(repo.delete_namespace("linked").await.is_err());
            assert!(external.join("main").join("asset").is_file());
        }
        assert!(repo.list_namespaces().await.unwrap().is_empty());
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
        let reasoning_dir = user_dir.join(PresetType::Reasoning.directory_name());
        tokio::fs::create_dir_all(&openai_dir).await.unwrap();
        tokio::fs::create_dir_all(&reasoning_dir).await.unwrap();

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
            reasoning_dir.join("AlphaReason.json"),
            r#"{"name":"AlphaReason","prefix":"FS_ALPHA"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            reasoning_dir.join("LegacyReasoning.json"),
            r#"{"name":"LegacyReasoning","prefix":"FS_LEGACY"}"#,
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

        // Write live SQLite presets without touching disk: overrides "Shared" & "AlphaReason", adds "SqliteOnly" & "BetaReason".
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
                "AlphaReason",
                &PresetType::Reasoning,
                JsonDocument::parse(br#"{"prefix":"SQLITE_ALPHA"}"#).unwrap(),
            )
            .await
            .unwrap();
        preset_repo
            .save_preset(
                "BetaReason",
                &PresetType::Reasoning,
                JsonDocument::parse(br#"{"prefix":"<think>"}"#).unwrap(),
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

        // 3. Reasoning presets return RawValue objects sorted in JS default order with SQLite precedence.
        let reasoning = settings_repo.get_reasoning_presets().await.unwrap();
        let parsed_reasoning: Vec<Value> = reasoning
            .iter()
            .map(|raw| serde_json::from_str(raw.get()).unwrap())
            .collect();
        let reasoning_names: Vec<&str> = parsed_reasoning
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            reasoning_names,
            vec!["AlphaReason", "BetaReason", "LegacyReasoning"]
        );
        assert_eq!(parsed_reasoning[0]["prefix"], "SQLITE_ALPHA");
        assert_eq!(parsed_reasoning[1]["prefix"], "<think>");
        assert_eq!(parsed_reasoning[2]["prefix"], "FS_LEGACY");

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
        let alpha_rev = revisions_before
            .get("reasoning")
            .and_then(|map| map.get("AlphaReason"))
            .copied()
            .expect("AlphaReason revision present");
        assert_eq!(shared_rev_1, 1);
        assert_eq!(sqlite_only_rev, 2);
        assert_eq!(alpha_rev, 3);
        assert_eq!(
            revisions_before
                .get("openai")
                .and_then(|map| map.get("LegacyOnly"))
                .copied(),
            Some(0)
        );
        assert_eq!(
            revisions_before
                .get("reasoning")
                .and_then(|map| map.get("LegacyReasoning"))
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
        let deepseek_rev1 = preset_repo
            .save_preset_with_revision(
                "DeepSeek",
                &PresetType::Reasoning,
                JsonDocument::parse(br#"{"prefix":"v1","version":2}"#).unwrap(),
                Some(0),
            )
            .await
            .unwrap();
        assert_eq!(shared_rev1, 1);
        assert_eq!(deepseek_rev1, 2);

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
                        "UPDATE presets SET raw_json = ?1, revision = 4 WHERE preset_type = ?2 AND name = 'DeepSeek'",
                        params![
                            r#"{"name":"DeepSeek","prefix":"v2","version":4}"#,
                            preset_type_db_key(&PresetType::Reasoning)
                        ],
                    )
                    .map_err(|e| map_sqlite_error("update DeepSeek to v2", e))?;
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
        let deepseek_body_v1: Value =
            serde_json::from_str(snapshot_v1.reasoning_presets[0].get()).unwrap();
        assert_eq!(deepseek_body_v1["prefix"], "v1");
        assert_eq!(deepseek_body_v1["version"], 2);
        assert_eq!(
            snapshot_v1.preset_revisions["reasoning"]["DeepSeek"], 2,
            "snapshot must pair v1 Reasoning body with revision 2"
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
            let mut deepseek_rev = 4_i64;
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
                            "DeepSeek",
                            &PresetType::Reasoning,
                            JsonDocument::parse(body.as_bytes()).unwrap(),
                            Some(deepseek_rev),
                        )
                        .await
                        .expect("sequential DeepSeek update");
                    assert_eq!(actual, next_expected_rev);
                    deepseek_rev = actual;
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

                let deepseek_body: Value =
                    serde_json::from_str(snap.reasoning_presets[0].get()).unwrap();
                assert_eq!(
                    deepseek_body["version"].as_i64(),
                    Some(snap.preset_revisions["reasoning"]["DeepSeek"]),
                    "Reasoning body version must match snapshot revision"
                );
            }
        });

        writer.await.unwrap();
        reader.await.unwrap();
    }

    #[tokio::test]
    async fn migrates_legacy_moving_ui_files_cleans_up_verified_serves_sqlite_and_invalidates_signature()
     {
        let temp = tempfile::tempdir().unwrap();
        let user_dir = temp.path().join("default-user");
        let moving_ui_dir = user_dir.join("movingUI");
        tokio::fs::create_dir_all(&moving_ui_dir).await.unwrap();

        tokio::fs::write(
            moving_ui_dir.join("Compact.json"),
            r#"{"name":"Compact","movingUIState":{"left":10}}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            moving_ui_dir.join("Existing.json"),
            r#"{"name":"Existing","movingUIState":{"source":"disk"}}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(moving_ui_dir.join("Corrupt.json"), "{broken-json")
            .await
            .unwrap();
        tokio::fs::write(moving_ui_dir.join("NotAnObject.json"), "[1, 2, 3]")
            .await
            .unwrap();
        tokio::fs::write(moving_ui_dir.join("readme.txt"), "keep non-json")
            .await
            .unwrap();

        let library = SqliteLibrary::open(temp.path()).unwrap();
        // Pre-seed a newer SQLite edit for "Existing" to verify INSERT OR IGNORE wins.
        library
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO moving_ui_presets (name, raw_json, updated_at_ms)
                     VALUES ('Existing', '{\"name\":\"Existing\",\"movingUIState\":{\"source\":\"sqlite\"}}', 1000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed existing moving_ui_preset", e))?;
                Ok(())
            })
            .unwrap();

        let settings_repo = SqliteSettingsRepository::new(
            Arc::clone(&library),
            user_dir.clone(),
            JsonDocument::parse(b"{}").unwrap(),
            TauriTavernSettings::default(),
            Arc::default(),
            1024 * 1024,
        );

        // Before migration, get_moving_ui_presets merges SQLite (winning on "Existing") with unmigrated disk ("Compact").
        let pre_migration = settings_repo.get_moving_ui_presets().await.unwrap();
        let pre_values: Vec<Value> = pre_migration
            .iter()
            .map(|r| serde_json::from_str(r.get()).unwrap())
            .collect();
        assert_eq!(pre_values.len(), 2);
        assert_eq!(pre_values[0]["name"], "Compact");
        assert_eq!(pre_values[1]["name"], "Existing");
        assert_eq!(pre_values[1]["movingUIState"]["source"], "sqlite");

        // Run migration: imports "Compact", preserves SQLite "Existing", sets marker, and cleans up ONLY verified imported file.
        let imported = settings_repo
            .migrate_legacy_moving_ui_files()
            .await
            .expect("migrate legacy movingUI");
        assert_eq!(imported, 1);
        assert_eq!(
            library
                .get_meta(META_LEGACY_MOVING_UI_MIGRATED)
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert!(
            !moving_ui_dir.join("Compact.json").exists(),
            "verified imported Compact.json should be cleaned up post-commit"
        );
        assert!(
            moving_ui_dir.join("Existing.json").exists(),
            "divergent legacy file Existing.json must remain untouched"
        );
        assert!(
            moving_ui_dir.join("Corrupt.json").exists(),
            "corrupt JSON file must remain untouched"
        );
        assert!(
            moving_ui_dir.join("NotAnObject.json").exists(),
            "non-object JSON file must remain untouched"
        );
        assert!(
            moving_ui_dir.join("readme.txt").exists(),
            "non-JSON file must remain untouched"
        );

        // Second migration is an idempotent no-op.
        assert_eq!(
            settings_repo
                .migrate_legacy_moving_ui_files()
                .await
                .unwrap(),
            0
        );

        // Deleting "Compact" from SQLite must NEVER resurrect even if a flat file reappears on disk.
        let sig_before_delete = settings_repo
            .get_sillytavern_settings_signature()
            .await
            .unwrap();
        library
            .with_write(|conn| {
                conn.execute("DELETE FROM moving_ui_presets WHERE name = 'Compact'", [])
                    .map_err(|e| map_sqlite_error("delete Compact moving_ui_preset", e))?;
                Ok(())
            })
            .unwrap();
        tokio::fs::write(
            moving_ui_dir.join("Compact.json"),
            r#"{"name":"Compact","movingUIState":{"resurrected":true}}"#,
        )
        .await
        .unwrap();

        let post_delete = settings_repo.get_moving_ui_presets().await.unwrap();
        assert_eq!(post_delete.len(), 1);
        let remaining: Value = serde_json::from_str(post_delete[0].get()).unwrap();
        assert_eq!(remaining["name"], "Existing");
        assert_eq!(remaining["movingUIState"]["source"], "sqlite");

        // Aggregate signature reflects SQLite `moving_ui_presets` deletion and edits, and ignores post-migration disk churn.
        let sig_after_delete = settings_repo
            .get_sillytavern_settings_signature()
            .await
            .unwrap();
        assert_ne!(sig_before_delete, sig_after_delete);

        tokio::fs::write(
            moving_ui_dir.join("IgnoredGhost.json"),
            r#"{"name":"IgnoredGhost","movingUIState":{}}"#,
        )
        .await
        .unwrap();
        let sig_after_disk_churn = settings_repo
            .get_sillytavern_settings_signature()
            .await
            .unwrap();
        assert_eq!(
            sig_after_delete, sig_after_disk_churn,
            "post-migration disk files under movingUI must not affect aggregate signature"
        );

        library
            .with_write(|conn| {
                conn.execute(
                    "UPDATE moving_ui_presets SET raw_json = ?1, updated_at_ms = 2000 WHERE name = 'Existing'",
                    [r#"{"name":"Existing","movingUIState":{"source":"sqlite-v2"}}"#],
                )
                .map_err(|e| map_sqlite_error("update Existing moving_ui_preset", e))?;
                Ok(())
            })
            .unwrap();
        let sig_after_sqlite_update = settings_repo
            .get_sillytavern_settings_signature()
            .await
            .unwrap();
        assert_ne!(sig_after_disk_churn, sig_after_sqlite_update);
    }

    #[tokio::test]
    async fn moving_ui_migration_never_deletes_files_through_parent_symlink() {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_root = temp.path().join("data");
        let user_dir = data_root.join("default-user");
        let external_dir = temp.path().join("external-moving-ui");
        tokio::fs::create_dir_all(&user_dir).await.unwrap();
        tokio::fs::create_dir_all(&external_dir).await.unwrap();

        let external_file = external_dir.join("ExternalLayout.json");
        let payload = r#"{"name":"ExternalLayout","movingUIState":{"external":true}}"#;
        tokio::fs::write(&external_file, payload).await.unwrap();

        let symlink_moving_ui = user_dir.join("movingUI");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external_dir, &symlink_moving_ui).expect("symlink dir");
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&external_dir, &symlink_moving_ui).expect("symlink dir");

        let library = SqliteLibrary::open(&data_root).expect("open sqlite");
        let settings_repo = SqliteSettingsRepository::new(
            Arc::clone(&library),
            user_dir.clone(),
            JsonDocument::parse(b"{}").unwrap(),
            TauriTavernSettings::default(),
            Arc::default(),
            1024 * 1024,
        );

        let migrated = settings_repo
            .migrate_legacy_moving_ui_files()
            .await
            .expect("migration succeeds");
        assert_eq!(migrated, 1, "should import valid preset from symlinked dir");
        assert!(
            external_file.is_file(),
            "external file outside protected root MUST NOT be deleted via symlinked movingUI dir"
        );
        assert_eq!(
            tokio::fs::read_to_string(&external_file).await.unwrap(),
            payload
        );

        let presets = settings_repo.get_moving_ui_presets().await.unwrap();
        assert_eq!(presets.len(), 1);
    }

    #[test]
    fn stored_digest_revision_matches_raw_text_hash_and_falls_back_on_non_hex_sha() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        // 1. All 5 sections missing.
        library
            .with_read(|conn| {
                let texts = SqliteSettingsRepository::read_stored_texts(conn)?;
                let digests = SqliteSettingsRepository::read_stored_section_digests(conn)?;
                assert_eq!(
                    SqliteSettingsRepository::compute_revision_from_digests(&digests),
                    SqliteSettingsRepository::compute_revision(&texts)
                );
                assert_eq!(
                    SqliteSettingsRepository::compute_section_hashes_from_digests(&digests),
                    SqliteSettingsRepository::compute_section_hashes(&texts)
                );
                Ok(())
            })
            .expect("empty sections check");

        // 2. Mixed: some populated with valid lowercase/uppercase hex sha256, others missing.
        let appearance_raw = r#"{"power_user":{"theme":"Night"}}"#;
        let core_raw = r#"{"extension_settings":{"foo":"bar"}}"#;
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('appearance', ?1, ?2, 100), ('core', ?3, ?4, 100)",
                    params![
                        appearance_raw,
                        sha256_hex(appearance_raw.as_bytes()),
                        core_raw,
                        sha256_hex(core_raw.as_bytes()).to_uppercase(),
                    ],
                )
                .map_err(|e| map_sqlite_error("seed mixed sections", e))?;
                Ok(())
            })
            .expect("seed mixed");

        library
            .with_read(|conn| {
                let texts = SqliteSettingsRepository::read_stored_texts(conn)?;
                let digests = SqliteSettingsRepository::read_stored_section_digests(conn)?;
                assert_eq!(
                    SqliteSettingsRepository::compute_revision_from_digests(&digests),
                    SqliteSettingsRepository::compute_revision(&texts)
                );
                assert_eq!(
                    SqliteSettingsRepository::compute_section_hashes_from_digests(&digests),
                    SqliteSettingsRepository::compute_section_hashes(&texts)
                );
                Ok(())
            })
            .expect("mixed sections check");

        // 3. All 5 populated, including corrupt / empty / wrong-length sha256 columns that
        // must fall back to hashing raw_json for only those sections.
        assert!(decode_sha256_hex("").is_none());
        assert!(decode_sha256_hex("fixed-sha").is_none());
        assert!(decode_sha256_hex(&"z".repeat(64)).is_none());

        let presets_raw = r#"{"preset_settings_openai":"Default"}"#;
        let layout_raw = r#"{"firstRun":false}"#;
        let persona_raw = r#"{"persona_selected":"default.png"}"#;
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('presets', ?1, 'fixed-sha', 200),
                            ('layout', ?2, '', 200),
                            ('persona_state', ?3, ?4, 200)",
                    params![
                        presets_raw,
                        layout_raw,
                        persona_raw,
                        sha256_hex(persona_raw.as_bytes()),
                    ],
                )
                .map_err(|e| map_sqlite_error("seed fallback sections", e))?;
                Ok(())
            })
            .expect("seed fallback");

        library
            .with_read(|conn| {
                let texts = SqliteSettingsRepository::read_stored_texts(conn)?;
                let digests = SqliteSettingsRepository::read_stored_section_digests(conn)?;
                assert_eq!(
                    SqliteSettingsRepository::compute_revision_from_digests(&digests),
                    SqliteSettingsRepository::compute_revision(&texts)
                );
                assert_eq!(
                    SqliteSettingsRepository::compute_section_hashes_from_digests(&digests),
                    SqliteSettingsRepository::compute_section_hashes(&texts)
                );
                Ok(())
            })
            .expect("fallback sections check");
    }

    #[tokio::test]
    async fn load_user_settings_uses_lock_free_read_fast_path_when_already_migrated() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");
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

        // First load initializes missing sections via the write transaction path.
        let initial = repo.load_user_settings().await.expect("initial load");
        let epoch_after_init = library.mutation_epoch();

        // Second load with no decoupled global_variables_v1 row must take the lock-free read
        // fast-path (no writer acquisition, mutation_epoch unchanged) and return identical output.
        let second = repo
            .load_user_settings()
            .await
            .expect("steady-state load without globals");
        assert_eq!(library.mutation_epoch(), epoch_after_init);
        assert_eq!(second.revision, initial.revision);
        assert_eq!(second.section_hashes, initial.section_hashes);
        assert_eq!(second.settings.to_vec(), initial.settings.to_vec());

        // Persist decoupled global variables and verify steady-state load with globals uses
        // lock-free read_async even when writes are quarantined.
        let mut globals = serde_json::Map::new();
        globals.insert("day".to_string(), serde_json::json!(7));
        let gv_result = library
            .with_tx(|tx| {
                SqliteSettingsRepository::write_global_variables_in_tx(
                    tx,
                    GlobalVariablesUpdate::ReplaceAll(globals),
                    1234,
                )
            })
            .expect("write global variables");
        assert_eq!(gv_result.transition.previous, initial.revision);
        assert_eq!(gv_result.transition.current, initial.revision);

        let epoch_before_quarantine = library.mutation_epoch();
        let expected_with_globals = repo
            .load_user_settings()
            .await
            .expect("load with decoupled globals");
        assert_eq!(library.mutation_epoch(), epoch_before_quarantine);

        // Clear the in-memory settings cache before quarantining writes so the assertion below
        // genuinely exercises the cold SQLite `read_async` path without acquiring the writer lock.
        repo.clear_user_settings_cache();
        library.quarantine_writes("verify-lock-free-read-fast-path");
        let loaded_quarantined = repo
            .load_user_settings()
            .await
            .expect("already-migrated load_user_settings must bypass writer lock");
        assert_eq!(loaded_quarantined.revision, expected_with_globals.revision);
        assert_eq!(
            loaded_quarantined.section_hashes,
            expected_with_globals.section_hashes
        );
        assert_eq!(
            loaded_quarantined.settings.to_vec(),
            expected_with_globals.settings.to_vec()
        );
        assert_eq!(
            loaded_quarantined
                .settings
                .get::<i64>(&["extension_settings", "variables", "global", "day"])
                .unwrap(),
            Some(7)
        );
    }

    #[tokio::test]
    async fn user_settings_cache_shares_arc_evicts_stale_and_rejects_epoch_regression() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let defaults = JsonDocument::parse(br#"{"active_character":"a"}"#).expect("defaults");
        let repo = SqliteSettingsRepository::new(
            Arc::clone(&library),
            temp.path().join("default-user"),
            defaults,
            TauriTavernSettings::default(),
            Arc::new(PageGeneration::default()),
            4 * 1024 * 1024,
        );

        let _init = repo.load_shared_user_settings().await.expect("init load");
        let first = repo
            .load_shared_user_settings()
            .await
            .expect("steady-state load");
        let epoch_v1 = library.mutation_epoch();
        let second = repo.load_shared_user_settings().await.expect("cached hit");
        assert!(Arc::ptr_eq(&first, &second));

        // Advance SQLite mutation_epoch with a decoupled global write and verify stale epoch
        // cache entry is dropped immediately on lookup and a delayed write for epoch_v1 cannot
        // regress the cache.
        let mut globals = serde_json::Map::new();
        globals.insert("turn".to_string(), serde_json::json!(2));
        library
            .with_tx(|tx| {
                SqliteSettingsRepository::write_global_variables_in_tx(
                    tx,
                    GlobalVariablesUpdate::ReplaceAll(globals),
                    2345,
                )
            })
            .expect("write globals");
        assert!(
            repo.cached_user_settings(library.mutation_epoch())
                .is_none()
        );
        assert!(repo.user_settings_cache.lock().unwrap().is_none());

        let v2 = repo.load_shared_user_settings().await.expect("load v2");
        assert!(!Arc::ptr_eq(&first, &v2));
        assert_eq!(
            v2.settings
                .get::<i64>(&["extension_settings", "variables", "global", "turn"])
                .unwrap(),
            Some(2)
        );

        repo.store_cached_user_settings(epoch_v1, &first);
        let after_stale = repo.load_shared_user_settings().await.expect("still v2");
        assert!(Arc::ptr_eq(&v2, &after_stale));
    }

    #[tokio::test]
    async fn partial_legacy_fields_in_core_merge_without_wiping_existing_presets_section() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        let presets_raw = r#"{
            "oai_settings": {
                "custom_url": "https://custom-relay.example/v1",
                "chat_completion_source": "custom",
                "custom_model": "gpt-4o"
            },
            "extension_settings": {
                "connectionManager": {
                    "selectedProfile": "old-prof",
                    "selectedItem": "keep-item"
                }
            }
        }"#;
        let core_raw = r#"{
            "main_api": "openai",
            "extension_settings": {
                "connectionManager": {
                    "selectedProfile": "prof-1"
                },
                "disabledExtensions": []
            }
        }"#;
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('presets', ?1, ?2, 100), ('core', ?3, ?4, 100)",
                    params![
                        presets_raw,
                        sha256_hex(presets_raw.as_bytes()),
                        core_raw,
                        sha256_hex(core_raw.as_bytes()),
                    ],
                )
                .map_err(|e| map_sqlite_error("seed presets and partial legacy core", e))?;
                Ok(())
            })
            .expect("seed sections");

        let repo = SqliteSettingsRepository::new(
            Arc::clone(&library),
            temp.path().join("default-user"),
            JsonDocument::parse(b"{}").unwrap(),
            TauriTavernSettings::default(),
            Arc::default(),
            1024 * 1024,
        );

        let loaded = repo.load_user_settings().await.expect("load user settings");
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["oai_settings", "custom_url"])
                .unwrap()
                .as_deref(),
            Some("https://custom-relay.example/v1")
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["oai_settings", "chat_completion_source"])
                .unwrap()
                .as_deref(),
            Some("custom")
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["oai_settings", "custom_model"])
                .unwrap()
                .as_deref(),
            Some("gpt-4o")
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["main_api"])
                .unwrap()
                .as_deref(),
            Some("openai")
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["extension_settings", "connectionManager", "selectedProfile"])
                .unwrap()
                .as_deref(),
            Some("prof-1")
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["extension_settings", "connectionManager", "selectedItem"])
                .unwrap()
                .as_deref(),
            Some("keep-item")
        );

        let (persisted_core_raw, persisted_presets_raw) = library
            .with_read(|conn| {
                let core: String = conn
                    .query_row(
                        "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read migrated core", e))?;
                let presets: String = conn
                    .query_row(
                        "SELECT raw_json FROM settings_sections WHERE section = 'presets'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read migrated presets", e))?;
                Ok((core, presets))
            })
            .expect("read persisted sections");

        let persisted_core = JsonDocument::parse(persisted_core_raw.as_bytes()).unwrap();
        assert!(persisted_core.get_raw("main_api").is_none());
        assert_eq!(
            persisted_core
                .get::<String>(&["extension_settings", "connectionManager", "selectedProfile"])
                .unwrap(),
            None
        );
        assert!(
            UserSettingsSections::split(persisted_core)
                .unwrap()
                .presets
                .is_empty()
        );

        let persisted_presets = JsonDocument::parse(persisted_presets_raw.as_bytes()).unwrap();
        assert_eq!(
            persisted_presets
                .get::<String>(&["oai_settings", "custom_url"])
                .unwrap()
                .as_deref(),
            Some("https://custom-relay.example/v1")
        );
        assert_eq!(
            persisted_presets
                .get::<String>(&["extension_settings", "connectionManager", "selectedProfile"])
                .unwrap()
                .as_deref(),
            Some("prof-1")
        );

        // Subsequent reads stay on the clean read-only path with migrated fields preserved.
        repo.clear_user_settings_cache();
        let epoch_after_migration = library.mutation_epoch();
        let reloaded = repo
            .load_user_settings()
            .await
            .expect("subsequent read after migration");
        assert_eq!(library.mutation_epoch(), epoch_after_migration);
        assert_eq!(
            reloaded
                .settings
                .get::<String>(&["oai_settings", "custom_url"])
                .unwrap()
                .as_deref(),
            Some("https://custom-relay.example/v1")
        );
        assert_eq!(
            reloaded
                .settings
                .get::<String>(&["oai_settings", "chat_completion_source"])
                .unwrap()
                .as_deref(),
            Some("custom")
        );
        assert_eq!(
            reloaded
                .settings
                .get::<String>(&["extension_settings", "connectionManager", "selectedProfile"])
                .unwrap()
                .as_deref(),
            Some("prof-1")
        );
    }

    #[tokio::test]
    async fn legacy_flat_core_fields_override_existing_presets_while_preserving_unmentioned_keys() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

        let presets_raw = r#"{
            "amount_gen": 512,
            "oai_settings": {
                "custom_url": "https://old-relay.example/v1",
                "chat_completion_source": "custom",
                "custom_model": "gpt-4o",
                "reverse_proxy": "https://keep-proxy.example/v1"
            }
        }"#;
        let core_raw = r#"{
            "main_api": "openai",
            "oai_settings": {
                "custom_url": "https://flat-override.example/v1",
                "chat_completion_source": "custom"
            },
            "extension_settings": {
                "disabledExtensions": []
            }
        }"#;
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('presets', ?1, ?2, 100), ('core', ?3, ?4, 100)",
                    params![
                        presets_raw,
                        sha256_hex(presets_raw.as_bytes()),
                        core_raw,
                        sha256_hex(core_raw.as_bytes()),
                    ],
                )
                .map_err(|e| map_sqlite_error("seed presets and legacy flat core", e))?;
                Ok(())
            })
            .expect("seed sections");

        let repo = SqliteSettingsRepository::new(
            Arc::clone(&library),
            temp.path().join("default-user"),
            JsonDocument::parse(b"{}").unwrap(),
            TauriTavernSettings::default(),
            Arc::default(),
            1024 * 1024,
        );

        let loaded = repo.load_user_settings().await.expect("load user settings");
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["oai_settings", "custom_url"])
                .unwrap()
                .as_deref(),
            Some("https://flat-override.example/v1")
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["oai_settings", "chat_completion_source"])
                .unwrap()
                .as_deref(),
            Some("custom")
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["oai_settings", "custom_model"])
                .unwrap()
                .as_deref(),
            Some("gpt-4o")
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["oai_settings", "reverse_proxy"])
                .unwrap()
                .as_deref(),
            Some("https://keep-proxy.example/v1")
        );
        assert_eq!(
            loaded.settings.get::<i64>(&["amount_gen"]).unwrap(),
            Some(512)
        );
        assert_eq!(
            loaded
                .settings
                .get::<String>(&["main_api"])
                .unwrap()
                .as_deref(),
            Some("openai")
        );

        let persisted_core_raw = library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|e| map_sqlite_error("read migrated core", e))
            })
            .expect("read persisted core");
        let persisted_core = JsonDocument::parse(persisted_core_raw.as_bytes()).unwrap();
        assert!(persisted_core.get_raw("oai_settings").is_none());
        assert!(persisted_core.get_raw("main_api").is_none());
    }

    #[test]
    fn read_request_proxy_readonly_reads_old_schema_without_migrating_or_mutating() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("create seed library");
        library
            .with_tx(|tx| {
                let raw = serde_json::json!({
                    "request_proxy": {
                        "enabled": true,
                        "url": "http://127.0.0.1:7890",
                        "bypass": ["localhost", "192.168.*"]
                    }
                })
                .to_string();
                write_native_setting(tx, "tauritavern", &raw, now_epoch_ms(), "seed proxy")?;
                tx.pragma_update(None, "user_version", 4i64)
                    .map_err(|e| map_sqlite_error("downgrade user_version", e))?;
                Ok(())
            })
            .expect("seed old schema database");
        library.close_all_connections().expect("close seed library");
        drop(library);

        let db_path = crate::sqlite::library_db_path(temp.path());
        let before_bytes = std::fs::read(&db_path).expect("read db before");

        let proxy = read_request_proxy_readonly(temp.path()).expect("read request proxy read-only");
        assert!(proxy.enabled);
        assert_eq!(proxy.url, "http://127.0.0.1:7890");
        assert_eq!(proxy.bypass, ["localhost", "192.168.*"]);

        let after_bytes = std::fs::read(&db_path).expect("read db after");
        assert_eq!(
            before_bytes, after_bytes,
            "library.db bytes must not change"
        );

        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("reopen read-only");
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("query user_version");
        assert_eq!(version, 4, "user_version must remain untouched");
    }

    #[test]
    fn read_request_proxy_readonly_handles_empty_dir_missing_table_and_legacy_flat() {
        let empty = tempfile::tempdir().expect("create empty temp dir");
        let default_proxy =
            read_request_proxy_readonly(empty.path()).expect("read from empty data root");
        assert!(!default_proxy.enabled);
        assert!(!crate::sqlite::library_db_path(empty.path()).exists());
        assert!(!empty.path().join("_tauritavern").exists());

        // Legacy flat file without library.db
        let default_user = empty.path().join("default-user");
        std::fs::create_dir_all(&default_user).expect("create default-user");
        std::fs::write(
            default_user.join("tauritavern-settings.json"),
            r#"{"request_proxy":{"enabled":true,"url":"socks5://127.0.0.1:1080","bypass":["example.com"]}}"#,
        )
        .expect("write legacy flat settings");
        let flat_proxy = read_request_proxy_readonly(empty.path()).expect("read legacy flat proxy");
        assert!(flat_proxy.enabled);
        assert_eq!(flat_proxy.url, "socks5://127.0.0.1:1080");
        assert_eq!(flat_proxy.bypass, ["example.com"]);
        assert!(!crate::sqlite::library_db_path(empty.path()).exists());

        // Database without native_settings table
        let bare = tempfile::tempdir().expect("create bare db dir");
        let db_path = crate::sqlite::library_db_path(bare.path());
        std::fs::create_dir_all(db_path.parent().unwrap()).expect("create private dir");
        let conn = Connection::open(&db_path).expect("create bare sqlite file");
        conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
            .expect("create unrelated table");
        drop(conn);

        let missing_table_proxy =
            read_request_proxy_readonly(bare.path()).expect("read db without native_settings");
        assert!(!missing_table_proxy.enabled);
    }
}
