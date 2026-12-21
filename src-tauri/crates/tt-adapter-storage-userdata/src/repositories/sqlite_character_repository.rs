use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::fs;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::png_card_metadata::{
    is_png_bytes, read_character_data_from_png, read_character_data_from_png_file,
    write_character_data_to_png,
};
use crate::repositories::character_card_codec::{
    CharacterImportMode, ImportedCharacterCard, PLACEHOLDER_AVATAR_PNG, decode_character,
    decode_character_png, file_ctime_millis, file_modified_millis, normalize_character_file_stem,
    normalize_preserved_file_stem, parse_imported_character_json, prepare_imported_card,
    prepare_imported_character_for_storage, resolve_import_base_stem,
};
use tt_adapter_storage_core::chat_directory_identity::sanitize_chat_dir_key;
use tt_adapter_storage_core::file_system::{
    list_files_with_extension, replace_file, unique_temp_path,
};
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, TransactionBehavior, params};
use tt_adapter_storage_core::sqlite::{
    SqliteLibrary, character_replace_quarantine_key, exec, map_sqlite_error, now_epoch_ms,
    query_optional, query_vec,
};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::character::Character;
use tt_domain::models::script::{ScriptScopeKind, normalize_script_owner};
use tt_ports::avatar_images::{AvatarImageProcessor, ImageCrop};
use tt_ports::repositories::character_repository::{
    CHARACTER_CREATE_WARNING_AVATAR_IMPORT_FAILED, CharacterChat, CharacterCreateResult,
    CharacterCreateWarning, CharacterRepository,
};

const DEFAULT_HOT_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_HOT_CACHE_MAX_ENTRIES: usize = 64;

#[derive(Clone)]
struct HotCacheEntry {
    png_size: i64,
    png_mtime_ms: i64,
    chat_size: u64,
    date_last_chat: i64,
    character: Arc<Character>,
    serialized_json: Option<Arc<String>>,
    approx_bytes: usize,
    seq: u64,
}

struct CharacterHotCache {
    entries: HashMap<String, HotCacheEntry>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    next_seq: u64,
}

impl CharacterHotCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries,
            max_bytes,
            total_bytes: 0,
            next_seq: 0,
        }
    }

    fn estimate_character_bytes(character: &Character) -> usize {
        let json_len = character.json_data.as_ref().map_or(0, String::len);
        let book_len = character
            .data
            .character_book
            .as_ref()
            .map_or(0, |b| b.get().len());
        512 + json_len + book_len + character.description.len() + character.first_mes.len()
    }

    fn get(
        &mut self,
        name: &str,
        png_size: i64,
        png_mtime_ms: i64,
        chat_size: u64,
        date_last_chat: i64,
    ) -> Option<(Arc<Character>, Option<Arc<String>>)> {
        let seq = {
            self.next_seq = self.next_seq.wrapping_add(1);
            self.next_seq
        };
        let entry = self.entries.get_mut(name)?;
        if entry.png_size != png_size
            || entry.png_mtime_ms != png_mtime_ms
            || entry.chat_size != chat_size
            || entry.date_last_chat != date_last_chat
        {
            return None;
        }
        entry.seq = seq;
        Some((Arc::clone(&entry.character), entry.serialized_json.clone()))
    }

    fn insert(
        &mut self,
        name: String,
        png_size: i64,
        png_mtime_ms: i64,
        chat_size: u64,
        date_last_chat: i64,
        character: Arc<Character>,
    ) {
        self.remove(&name);
        let approx_bytes = Self::estimate_character_bytes(&character);
        if approx_bytes > self.max_bytes {
            return;
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        let entry = HotCacheEntry {
            png_size,
            png_mtime_ms,
            chat_size,
            date_last_chat,
            character,
            serialized_json: None,
            approx_bytes,
            seq: self.next_seq,
        };
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.insert(name, entry);
        self.evict_if_needed();
    }

    fn attach_json(
        &mut self,
        name: &str,
        character: &Arc<Character>,
        serialized_json: Arc<String>,
    ) -> bool {
        let json_bytes = serialized_json.len();
        let Some(entry) = self.entries.get(name) else {
            return false;
        };
        if !Arc::ptr_eq(&entry.character, character) {
            return false;
        }
        let prev_json_bytes = entry.serialized_json.as_ref().map_or(0, |s| s.len());
        let new_entry_bytes = entry
            .approx_bytes
            .saturating_sub(prev_json_bytes)
            .saturating_add(json_bytes);
        if new_entry_bytes > self.max_bytes {
            return false;
        }
        let delta_added = json_bytes.saturating_sub(prev_json_bytes);
        let delta_removed = prev_json_bytes.saturating_sub(json_bytes);
        if let Some(entry) = self.entries.get_mut(name) {
            entry.serialized_json = Some(serialized_json);
            entry.approx_bytes = new_entry_bytes;
            self.next_seq = self.next_seq.wrapping_add(1);
            entry.seq = self.next_seq;
        }
        self.total_bytes = self
            .total_bytes
            .saturating_add(delta_added)
            .saturating_sub(delta_removed);
        self.evict_if_needed();
        self.entries
            .get(name)
            .is_some_and(|e| Arc::ptr_eq(&e.character, character) && e.serialized_json.is_some())
    }

    fn remove(&mut self, name: &str) {
        if let Some(removed) = self.entries.remove(name) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn evict_if_needed(&mut self) {
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.remove(&oldest_key);
        }
    }
}

struct CreateAvatarCarrier {
    image_data: Vec<u8>,
    can_fallback_to_default: bool,
    warnings: Vec<CharacterCreateWarning>,
}

pub(crate) struct CharacterDbRow {
    pub(crate) avatar: String,
    pub(crate) name: String,
    pub(crate) chat_stem: Option<String>,
    pub(crate) shallow_json: String,
    pub(crate) full_card_json: String,
    pub(crate) png_size: i64,
    pub(crate) png_mtime_ms: i64,
    pub(crate) png_ctime_ms: i64,
}

struct DiskPngStat {
    stem: String,
    avatar: String,
    path: PathBuf,
    png_size: i64,
    png_mtime_ms: i64,
    png_ctime_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CharacterWriteMode {
    /// Updating card JSON/avatar for an already-existing character.
    UpdateExisting,
    /// Creating a brand-new character (`import_character` New, `create_with_avatar`, `duplicate`):
    /// atomically verifies inside SQLite Immediate tx that no prior character row, replace
    /// quarantine marker, orphaned character script/approval, or script seed state occupies
    /// `stem` (P1-R10-08).
    NewAsset,
    /// Replacing an existing character: atomically upserts the row AND wipes prior character
    /// scripts, approvals, seed state, and replace quarantine marker in one Immediate tx.
    Replace,
}

fn avatar_import_warning(message: impl Into<String>) -> CharacterCreateWarning {
    CharacterCreateWarning {
        code: CHARACTER_CREATE_WARNING_AVATAR_IMPORT_FAILED.to_string(),
        message: message.into(),
    }
}

/// SQLite-indexed character repository.
///
/// Physical PNG avatar files remain in `default-user/characters/*.png` so native
/// `<img src="/characters/...">` requests stay zero-copy, while all shallow/full
/// metadata indexes and chat statistics queries are served from `SqliteLibrary`
/// without any cross-repository coupling to `ChatRepository`.
pub struct SqliteCharacterRepository {
    library: Arc<SqliteLibrary>,
    #[cfg(test)]
    pub(super) blocked_rename_source: Option<PathBuf>,
    characters_dir: PathBuf,
    default_avatar_path: PathBuf,
    avatar_images: Arc<dyn AvatarImageProcessor>,
    hot_cache: Arc<Mutex<CharacterHotCache>>,
    /// Per-stem async mutex synchronizing replace, quarantine reconciliation, rename, delete,
    /// and reads so a concurrent reader can NEVER clear an in-flight replace quarantine marker
    /// before the replacement PNG lands on disk (P1-R8-08, P1-R8-09).
    stem_locks: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl SqliteCharacterRepository {
    pub fn new(
        library: Arc<SqliteLibrary>,
        characters_dir: PathBuf,
        default_avatar_path: PathBuf,
        avatar_images: Arc<dyn AvatarImageProcessor>,
    ) -> Self {
        Self {
            library,
            #[cfg(test)]
            blocked_rename_source: None,
            characters_dir,
            default_avatar_path,
            avatar_images,
            hot_cache: Arc::new(Mutex::new(CharacterHotCache::new(
                DEFAULT_HOT_CACHE_MAX_ENTRIES,
                DEFAULT_HOT_CACHE_MAX_BYTES,
            ))),
            stem_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    fn canonical_script_owner(stem: &str) -> String {
        normalize_script_owner(ScriptScopeKind::Character, stem)
    }

    fn canonical_lock_key(stem: &str) -> String {
        let owner = Self::canonical_script_owner(stem);
        if owner.is_empty() {
            stem.to_owned()
        } else {
            owner
        }
    }

    async fn lock_stem(&self, stem: &str) -> OwnedMutexGuard<()> {
        let key = Self::canonical_lock_key(stem);
        let mutex = {
            let mut map = self
                .stem_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
        };
        mutex.lock_owned().await
    }

    fn try_lock_stem(&self, stem: &str) -> Option<OwnedMutexGuard<()>> {
        let key = Self::canonical_lock_key(stem);
        let mutex = {
            let mut map = self
                .stem_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
        };
        mutex.try_lock_owned().ok()
    }

    /// Checks whether `stem` has ANY existing ownership state in SQLite — including character row,
    /// unresolved replace quarantine marker, OR orphaned character-scope scripts/approvals/seed
    /// state — normalizing owner identities identically to `SqliteScriptRepository`
    /// (`normalize_script_owner`) so no filename variant can inherit prior approvals
    /// (P1-R9-07, P1-R10-08).
    fn is_stem_occupied_in_conn(conn: &Connection, stem: &str) -> Result<bool, DomainError> {
        let canonical_owner = Self::canonical_script_owner(stem);
        let avatar = format!("{stem}.png");
        let canonical_avatar = format!("{canonical_owner}.png");
        let marker_key = character_replace_quarantine_key(stem);
        let canonical_marker_key = character_replace_quarantine_key(&canonical_owner);
        let row_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM characters WHERE avatar = ?1 OR avatar = ?2",
                params![&avatar, &canonical_avatar],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Check character row existence", e))?;
        if row_count > 0 {
            return Ok(true);
        }
        let marker_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_meta WHERE key = ?1 OR key = ?2",
                params![&marker_key, &canonical_marker_key],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Check character quarantine existence", e))?;
        if marker_count > 0 {
            return Ok(true);
        }
        let script_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM scripts
                 WHERE scope_kind = 'character' AND (owner_id = ?1 OR owner_id = ?2)",
                params![stem, &canonical_owner],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Check orphaned character scripts existence", e))?;
        if script_count > 0 {
            return Ok(true);
        }
        let seed_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM script_scope_seed_state
                 WHERE scope_kind = 'character' AND (owner_id = ?1 OR owner_id = ?2)",
                params![stem, &canonical_owner],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Check orphaned character script seed state", e))?;
        Ok(seed_count > 0)
    }

    async fn is_stem_occupied_in_db(&self, stem: &str) -> Result<bool, DomainError> {
        let stem_owned = stem.to_owned();
        self.library
            .read_async(move |conn| Self::is_stem_occupied_in_conn(conn, &stem_owned))
            .await
    }

    async fn lock_stems_ordered(
        &self,
        a: &str,
        b: &str,
    ) -> (OwnedMutexGuard<()>, Option<OwnedMutexGuard<()>>) {
        let key_a = Self::canonical_lock_key(a);
        let key_b = Self::canonical_lock_key(b);
        if key_a == key_b {
            return (self.lock_stem(&key_a).await, None);
        }
        let (first, second) = if key_a < key_b {
            (key_a, key_b)
        } else {
            (key_b, key_a)
        };
        let g1 = self.lock_stem(&first).await;
        let g2 = self.lock_stem(&second).await;
        (g1, Some(g2))
    }

    pub fn with_max_cache_bytes(mut self, max_bytes: usize) -> Self {
        self.hot_cache = Arc::new(Mutex::new(CharacterHotCache::new(
            DEFAULT_HOT_CACHE_MAX_ENTRIES,
            max_bytes,
        )));
        self
    }

    pub async fn cached_memory_bytes(&self) -> usize {
        self.hot_cache.lock().await.total_bytes
    }

    fn get_character_path(&self, stem: &str) -> Result<PathBuf, DomainError> {
        if stem.is_empty()
            || stem.contains('/')
            || stem.contains('\\')
            || stem.contains('\0')
            || stem.chars().any(char::is_control)
            || !validate_path_segment(stem)
        {
            return Err(DomainError::InvalidData(format!(
                "Invalid character storage identifier: `{stem}`"
            )));
        }
        let file_name = format!("{stem}.png");
        let mut comps = Path::new(&file_name).components();
        match (comps.next(), comps.next()) {
            (Some(std::path::Component::Normal(_)), None) => {}
            _ => {
                return Err(DomainError::InvalidData(format!(
                    "Character storage filename escapes directory boundary: `{stem}`"
                )));
            }
        }
        let path = self.characters_dir.join(&file_name);
        if path.parent() != Some(self.characters_dir.as_path()) {
            return Err(DomainError::InvalidData(format!(
                "Character path escaped characters directory: `{stem}`"
            )));
        }
        Ok(path)
    }

    fn owner_key(stem: &str) -> String {
        sanitize_chat_dir_key(stem, "character")
    }

    async fn ensure_directory_exists(&self) -> Result<(), DomainError> {
        if !self.characters_dir.exists() {
            fs::create_dir_all(&self.characters_dir)
                .await
                .map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to create characters directory: {e}"
                    ))
                })?;
        }
        Ok(())
    }

    async fn replace_character_png_file(
        file_path: &Path,
        image_data: &[u8],
    ) -> Result<(), DomainError> {
        let temp_path = unique_temp_path(file_path);
        fs::write(&temp_path, image_data).await.map_err(|error| {
            DomainError::InternalError(format!("Failed to write character temp file: {error}"))
        })?;
        replace_file(&temp_path, file_path).await
    }

    async fn read_default_avatar(&self) -> Result<Vec<u8>, DomainError> {
        match fs::read(&self.default_avatar_path).await {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(PLACEHOLDER_AVATAR_PNG.to_vec())
            }
            Err(error) => Err(DomainError::InternalError(format!(
                "Failed to read default avatar: {error}"
            ))),
        }
    }

    async fn stat_png(path: &Path) -> Result<(i64, i64, i64), DomainError> {
        let metadata = fs::metadata(path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                DomainError::NotFound(format!("Character not found: {}", path.display()))
            } else {
                DomainError::InternalError(format!("Failed to read file metadata: {e}"))
            }
        })?;
        let png_size = metadata.len() as i64;
        let png_mtime_ms = file_modified_millis(&metadata);
        let png_ctime_ms = file_ctime_millis(&metadata)
            .or_else(|| (png_mtime_ms > 0).then_some(png_mtime_ms))
            .unwrap_or(0);
        Ok((png_size, png_mtime_ms, png_ctime_ms))
    }

    fn apply_file_and_chat_facts(
        mut character: Character,
        stem: &str,
        avatar: &str,
        png_ctime_ms: i64,
        png_mtime_ms: i64,
        chat_size: u64,
        date_last_chat: i64,
    ) -> Character {
        let date_added = if png_ctime_ms > 0 {
            png_ctime_ms
        } else {
            png_mtime_ms
        };
        if date_added > 0 {
            character.date_added = date_added;
        }
        character.avatar = avatar.to_owned();
        character.file_name = Some(stem.to_owned());
        character.chat_size = chat_size;
        character.date_last_chat = date_last_chat;
        character
    }

    fn build_db_row(
        character: &Character,
        card_json: &str,
        avatar: &str,
        png_size: i64,
        png_mtime_ms: i64,
        png_ctime_ms: i64,
    ) -> Result<CharacterDbRow, DomainError> {
        let shallow = character.clone().into_shallow();
        let shallow_json = serde_json::to_string(&shallow).map_err(|e| {
            DomainError::InternalError(format!("Failed to serialize shallow character: {e}"))
        })?;
        Ok(CharacterDbRow {
            avatar: avatar.to_owned(),
            name: character.name.clone(),
            chat_stem: (!character.chat.is_empty()).then(|| character.chat.clone()),
            shallow_json,
            full_card_json: card_json.to_owned(),
            png_size,
            png_mtime_ms,
            png_ctime_ms,
        })
    }

    pub(crate) fn upsert_row_in_conn(
        conn: &Connection,
        row: &CharacterDbRow,
    ) -> Result<(), DomainError> {
        let now = now_epoch_ms();
        exec(
            conn,
            "INSERT OR REPLACE INTO characters (
                avatar, name, chat_stem, shallow_json, full_card_json,
                png_size, png_mtime_ms, png_ctime_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.avatar,
                row.name,
                row.chat_stem,
                row.shallow_json,
                row.full_card_json,
                row.png_size,
                row.png_mtime_ms,
                row.png_ctime_ms,
                now,
            ],
            "Upsert character row",
        )?;
        Ok(())
    }

    fn query_owner_chat_stats(
        conn: &Connection,
        owner_key: &str,
    ) -> Result<(u64, i64), DomainError> {
        conn.query_row(
            "SELECT COALESCE(SUM(byte_size), 0), COALESCE(MAX(last_message_epoch_ms), 0)
             FROM chats
             WHERE kind = 'character' AND owner_key = ?1",
            [owner_key],
            |r| Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get::<_, i64>(1)?)),
        )
        .map_err(|e| map_sqlite_error("Query character chat stats", e))
    }

    fn query_all_chat_stats(conn: &Connection) -> Result<HashMap<String, (u64, i64)>, DomainError> {
        Ok(query_vec(
            conn,
            "SELECT owner_key, COALESCE(SUM(byte_size), 0), COALESCE(MAX(last_message_epoch_ms), 0)
             FROM chats
             WHERE kind = 'character'
             GROUP BY owner_key",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, i64>(1)?.max(0) as u64, r.get::<_, i64>(2)?),
                ))
            },
            [
                "Prepare all character chat stats",
                "Query all character chat stats",
                "Read character chat stat row",
            ],
        )?
        .into_iter()
        .collect())
    }

    async fn upsert_character_after_disk_write(
        &self,
        stem: &str,
        character: Character,
        card_json: String,
    ) -> Result<Character, DomainError> {
        self.upsert_character_after_disk_write_inner(
            stem,
            character,
            card_json,
            CharacterWriteMode::UpdateExisting,
        )
        .await
    }

    async fn upsert_character_after_disk_write_inner(
        &self,
        stem: &str,
        mut character: Character,
        card_json: String,
        write_mode: CharacterWriteMode,
    ) -> Result<Character, DomainError> {
        let avatar = format!("{stem}.png");
        let path = self.get_character_path(stem)?;
        let (png_size, png_mtime_ms, png_ctime_ms) = Self::stat_png(&path).await?;
        let owner_key = Self::owner_key(stem);

        let (chat_size, date_last_chat) = self
            .library
            .read_async(move |conn| Self::query_owner_chat_stats(conn, &owner_key))
            .await?;

        character = Self::apply_file_and_chat_facts(
            character,
            stem,
            &avatar,
            png_ctime_ms,
            png_mtime_ms,
            chat_size,
            date_last_chat,
        );
        let db_row = Self::build_db_row(
            &character,
            &card_json,
            &avatar,
            png_size,
            png_mtime_ms,
            png_ctime_ms,
        )?;
        let stem_for_scripts = stem.to_owned();

        self.library
            .write_async(move |conn| match write_mode {
                CharacterWriteMode::UpdateExisting => Self::upsert_row_in_conn(conn, &db_row),
                CharacterWriteMode::NewAsset => {
                    // Enforce ownership non-inheritance inside the exclusive SQLite write tx
                    // so a brand-new character row can NEVER land on a stem that already owns
                    // characters, quarantine markers, or orphaned script approvals/seed state
                    // (P1-R9-07, P1-R10-08).
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(|e| map_sqlite_error("Begin atomic character create tx", e))?;
                    if Self::is_stem_occupied_in_conn(&tx, &stem_for_scripts)? {
                        return Err(DomainError::Conflict(format!(
                            "Character stem `{stem_for_scripts}` already has existing character or script ownership state"
                        )));
                    }
                    Self::upsert_row_in_conn(&tx, &db_row)?;
                    tx.commit()
                        .map_err(|e| map_sqlite_error("Commit atomic character create tx", e))?;
                    Ok(())
                }
                CharacterWriteMode::Replace => {
                    // Atomically commit the replaced character row AND wipe prior character scripts,
                    // approvals, and seed markers in ONE SQLite Immediate transaction (P1-R6-09):
                    // - on rollback, prior scripts/approvals stay intact;
                    // - on commit, replaced card can NEVER inherit prior approvals, with zero crash window.
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(|e| map_sqlite_error("Begin atomic character replace tx", e))?;
                    Self::upsert_row_in_conn(&tx, &db_row)?;
                    let canonical_owner = Self::canonical_script_owner(&stem_for_scripts);
                    tx.execute(
                        "DELETE FROM scripts
                         WHERE scope_kind = 'character' AND (owner_id = ?1 OR owner_id = ?2)",
                        params![&stem_for_scripts, &canonical_owner],
                    )
                    .map_err(|e| map_sqlite_error("Wipe character scripts on replace", e))?;
                    tx.execute(
                        "DELETE FROM script_scope_seed_state
                         WHERE scope_kind = 'character' AND (owner_id = ?1 OR owner_id = ?2)",
                        params![&stem_for_scripts, &canonical_owner],
                    )
                    .map_err(|e| map_sqlite_error("Wipe character script seed state on replace", e))?;
                    tx.execute(
                        "DELETE FROM schema_meta WHERE key = ?1 OR key = ?2",
                        params![
                            character_replace_quarantine_key(&stem_for_scripts),
                            character_replace_quarantine_key(&canonical_owner),
                        ],
                    )
                    .map_err(|e| map_sqlite_error("Clear character replace quarantine marker", e))?;
                    tx.commit()
                        .map_err(|e| map_sqlite_error("Commit atomic character replace tx", e))?;
                    Ok(())
                }
            })
            .await?;

        self.hot_cache.lock().await.insert(
            stem.to_owned(),
            png_size,
            png_mtime_ms,
            chat_size,
            date_last_chat,
            Arc::new(character.clone()),
        );
        Ok(character)
    }

    /// Reconciles any crash-interrupted character replacement quarantine marker (`P1-R7-10`):
    /// - If the disk PNG still matches the pre-replace SHA-256, clears the marker safely (old card
    ///   and old approvals stay intact);
    /// - If the disk PNG already holds the new replaced card, atomically upserts the new character
    ///   row, wipes old scripts/approvals/seed state, and clears the marker in ONE SQLite tx.
    async fn reconcile_replace_quarantine_if_present(
        &self,
        stem: &str,
        png_path: &Path,
    ) -> Result<(), DomainError> {
        let marker_key = character_replace_quarantine_key(stem);
        let marker_key_read = marker_key.clone();
        let prev_sha: Option<String> = self
            .library
            .read_async(move |conn| {
                query_optional(
                    conn,
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [&marker_key_read],
                    |r| r.get(0),
                    "Read character replace quarantine marker",
                )
            })
            .await?;
        let Some(prev_sha) = prev_sha else {
            return Ok(());
        };
        let disk_bytes = fs::read(png_path).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read character PNG during quarantine recovery for `{stem}`: {error}"
            ))
        })?;
        let disk_sha = sha256_hex(&disk_bytes);
        if disk_sha == prev_sha {
            let marker_key_clear = marker_key;
            self.library
                .write_async(move |conn| {
                    conn.execute(
                        "DELETE FROM schema_meta WHERE key = ?1",
                        params![marker_key_clear],
                    )
                    .map_err(|e| {
                        map_sqlite_error("Clear verified character replace quarantine marker", e)
                    })?;
                    Ok(())
                })
                .await?;
            return Ok(());
        }
        // Disk PNG changed (process crashed after PNG write and before SQLite commit): complete
        // the atomic character upsert + prior script/approval wipe + marker removal now!
        let card_json = read_character_data_from_png(&disk_bytes)?;
        let decoded = decode_character(card_json.clone())?;
        self.hot_cache.lock().await.remove(stem);
        self.upsert_character_after_disk_write_inner(
            stem,
            decoded,
            card_json,
            CharacterWriteMode::Replace,
        )
        .await?;
        Ok(())
    }

    fn ensure_unique_file_stem(&self, base: &str) -> Result<String, DomainError> {
        let mut candidate = base.to_string();
        let mut suffix = 1usize;
        while self.get_character_path(&candidate)?.exists() {
            candidate = format!("{base}{suffix}");
            suffix = suffix.checked_add(1).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Character unique filename suffix overflow for `{base}`"
                ))
            })?;
        }
        Ok(candidate)
    }

    fn duplicate_stem_base_and_start(
        source_file_stem: &str,
    ) -> Result<(String, usize), DomainError> {
        let source_file_stem = normalize_character_file_stem(source_file_stem)?;
        if let Some((base, suffix)) = source_file_stem.rsplit_once('_')
            && !base.is_empty()
            && let Ok(value) = suffix.parse::<usize>()
        {
            let next_suffix = value.checked_add(1).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Character duplicate suffix overflow for `{source_file_stem}`"
                ))
            })?;
            return Ok((base.to_string(), next_suffix));
        }
        Ok((source_file_stem, 1))
    }

    async fn resolve_renamed_file_stem_safe(
        &self,
        requested_name: &str,
    ) -> Result<String, DomainError> {
        let base = normalize_character_file_stem(requested_name)?;
        let occupied_owners: HashSet<String> = self
            .library
            .read_async(|conn| {
                let mut set = HashSet::new();
                for sql in [
                    "SELECT DISTINCT owner_key FROM chats WHERE kind = 'character'",
                    "SELECT DISTINCT owner_key FROM chat_store_kv WHERE scope_kind = 'character'",
                ] {
                    set.extend(query_vec(
                        conn,
                        sql,
                        [],
                        |r| r.get::<_, String>(0),
                        [
                            "Prepare occupied owners query",
                            "Query occupied owners",
                            "Read occupied owner",
                        ],
                    )?);
                }
                Ok(set)
            })
            .await?;

        let mut candidate = base.clone();
        let mut suffix = 1usize;
        while self.get_character_path(&candidate)?.exists()
            || occupied_owners.contains(&Self::owner_key(&candidate))
        {
            candidate = format!("{base}{suffix}");
            suffix = suffix.checked_add(1).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Character rename filename suffix overflow for `{base}`"
                ))
            })?;
        }
        Ok(candidate)
    }

    async fn default_create_avatar_carrier(&self) -> Result<CreateAvatarCarrier, DomainError> {
        Ok(CreateAvatarCarrier {
            image_data: self.read_default_avatar().await?,
            can_fallback_to_default: false,
            warnings: Vec::new(),
        })
    }

    async fn resolve_create_avatar_carrier(
        &self,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<CreateAvatarCarrier, DomainError> {
        let Some(path) = avatar_path else {
            return self.default_create_avatar_carrier().await;
        };

        let file_data = match fs::read(path).await {
            Ok(file_data) => file_data,
            Err(error) => {
                tracing::warn!(
                    "Failed to read avatar file for character create {}: {}. Using default avatar.",
                    path.display(),
                    error
                );
                let mut carrier = self.default_create_avatar_carrier().await?;
                carrier.warnings.push(avatar_import_warning(
                    "Uploaded avatar could not be read; default avatar was used.",
                ));
                return Ok(carrier);
            }
        };

        let raw_png_candidate = is_png_bytes(&file_data).then(|| file_data.clone());
        match self.avatar_images.process(file_data, crop).await {
            Ok(image_data) => Ok(CreateAvatarCarrier {
                image_data,
                can_fallback_to_default: true,
                warnings: Vec::new(),
            }),
            Err(error) => {
                let Some(image_data) = raw_png_candidate else {
                    tracing::warn!(
                        "Failed to process avatar file for character create {}: {}. Using default avatar.",
                        path.display(),
                        error
                    );
                    let mut carrier = self.default_create_avatar_carrier().await?;
                    carrier.warnings.push(avatar_import_warning(
                        "Uploaded avatar could not be processed; default avatar was used.",
                    ));
                    return Ok(carrier);
                };
                Ok(CreateAvatarCarrier {
                    image_data,
                    can_fallback_to_default: true,
                    warnings: vec![avatar_import_warning(
                        "Uploaded avatar could not be processed; original PNG bytes were used.",
                    )],
                })
            }
        }
    }

    async fn write_create_character_png(
        &self,
        mut carrier: CreateAvatarCarrier,
        json_data: &str,
    ) -> Result<(Vec<u8>, Vec<CharacterCreateWarning>), DomainError> {
        match write_character_data_to_png(&carrier.image_data, json_data) {
            Ok(image_data) => Ok((image_data, carrier.warnings)),
            Err(error) if carrier.can_fallback_to_default => {
                tracing::warn!(
                    "Failed to write character metadata to uploaded avatar: {}. Using default avatar.",
                    error
                );
                let default_avatar = self.read_default_avatar().await?;
                carrier.warnings.push(avatar_import_warning(
                    "Uploaded avatar could not store character data; default avatar was used.",
                ));
                let image_data = write_character_data_to_png(&default_avatar, json_data)?;
                Ok((image_data, carrier.warnings))
            }
            Err(error) => Err(error),
        }
    }

    async fn import_character_file(
        &self,
        file_path: &Path,
        mode: CharacterImportMode<'_>,
    ) -> Result<Character, DomainError> {
        let file_data = fs::read(file_path).await.map_err(|error| {
            DomainError::InternalError(format!("Failed to read character import file: {error}"))
        })?;

        let ext = file_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();

        let (base_image_data, card_json) = match ext.as_str() {
            "png" => {
                let card_json = read_character_data_from_png(&file_data)?;
                (file_data, card_json)
            }
            "json" => {
                let card_json = String::from_utf8(file_data).map_err(|e| {
                    DomainError::InvalidData(format!("Failed to decode JSON character file: {e}"))
                })?;
                let default_avatar = self.read_default_avatar().await?;
                (default_avatar, card_json)
            }
            other => {
                return Err(DomainError::InvalidData(format!(
                    "Unsupported file format: {other}"
                )));
            }
        };

        let ImportedCharacterCard {
            mut character,
            mut card,
        } = parse_imported_character_json(&card_json)?;

        let is_replace = matches!(mode, CharacterImportMode::Replace { .. });
        // Always hold the repository-level per-stem mutex for BOTH `New` and `Replace` imports:
        // - In `New` mode with explicit `preserve_file_name`, reject any existing disk PNG,
        //   character row, or quarantine marker under lock with `Conflict` so ordinary imports
        //   can NEVER silently overwrite an existing character and bypass Replace script-approval
        //   quarantine/wipe (P1-R9-07).
        // - In `New` mode with auto-assigned stem, re-verify availability under lock to eliminate
        //   concurrent import collisions.
        // - In `Replace` mode, serialize against concurrent reads, renames, deletes, and prior
        //   quarantine recovery (P1-R8-08, P1-R8-09).
        let (file_stem, target_path, _stem_guard) = match mode {
            CharacterImportMode::New { preserve_file_name } => match preserve_file_name {
                Some(raw) => {
                    let stem = normalize_preserved_file_stem(raw)?;
                    let path = self.get_character_path(&stem)?;
                    let guard = self.lock_stem(&stem).await;
                    if path.exists() || self.is_stem_occupied_in_db(&stem).await? {
                        return Err(DomainError::Conflict(format!(
                            "Cannot import new character with preserved filename `{stem}`: character already exists; use replace_character instead"
                        )));
                    }
                    (stem, path, guard)
                }
                None => {
                    let base = resolve_import_base_stem(&character, file_path)?;
                    let mut chosen = None;
                    for suffix in 0..64usize {
                        let candidate = if suffix == 0 {
                            self.ensure_unique_file_stem(&base)?
                        } else {
                            format!("{base}{suffix}")
                        };
                        let path = self.get_character_path(&candidate)?;
                        let guard = self.lock_stem(&candidate).await;
                        if !path.exists() && !self.is_stem_occupied_in_db(&candidate).await? {
                            chosen = Some((candidate, path, guard));
                            break;
                        }
                    }
                    chosen.ok_or_else(|| {
                        DomainError::Conflict(format!(
                            "Unable to allocate unique character filename stem for `{base}`"
                        ))
                    })?
                }
            },
            CharacterImportMode::Replace { file_stem, .. } => {
                let stem = file_stem.to_owned();
                let path = self.get_character_path(&stem)?;
                let guard = self.lock_stem(&stem).await;
                (stem, path, guard)
            }
        };

        prepare_imported_character_for_storage(&mut character, &file_stem);
        prepare_imported_card(&mut card, &character, mode)?;

        let final_card_json = card.to_string();
        let image_data = write_character_data_to_png(&base_image_data, &final_card_json)?;
        let decoded = decode_character_png(&image_data)?;
        let previous_png_bytes = if is_replace {
            self.reconcile_replace_quarantine_if_present(&file_stem, &target_path)
                .await?;
            let prev = fs::read(&target_path).await.map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to snapshot existing character PNG before replace: {error}"
                ))
            })?;
            // Persist durable pre-disk quarantine marker in SQLite BEFORE touching disk PNG
            // using strict INSERT (NEVER `INSERT OR REPLACE`) so an existing unresolved marker
            // can NEVER be silently overwritten (P1-R7-10, P1-R8-09).
            let marker_key = character_replace_quarantine_key(&file_stem);
            let prev_sha = sha256_hex(&prev);
            let stem_for_err = file_stem.clone();
            self.library
                .write_async(move |conn| {
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(|e| {
                            map_sqlite_error("Begin character replace quarantine tx", e)
                        })?;
                    let existing: Option<String> = query_optional(
                        &tx,
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        [&marker_key],
                        |r| r.get(0),
                        "Check existing character replace quarantine marker",
                    )?;
                    if existing.is_some() {
                        return Err(DomainError::Conflict(format!(
                            "Character `{stem_for_err}` already has an unresolved replace quarantine marker"
                        )));
                    }
                    tx.execute(
                        "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)",
                        params![marker_key, prev_sha],
                    )
                    .map_err(|e| {
                        map_sqlite_error("Persist pre-disk character replace quarantine marker", e)
                    })?;
                    tx.commit().map_err(|e| {
                        map_sqlite_error("Commit character replace quarantine tx", e)
                    })?;
                    Ok(())
                })
                .await?;
            Some(prev)
        } else {
            None
        };
        self.hot_cache.lock().await.remove(&file_stem);
        if let Err(disk_err) = Self::replace_character_png_file(&target_path, &image_data).await {
            if is_replace {
                // Disk write failed before replacing target (or check disk hash on recovery); clear
                // marker only if disk still matches original bytes.
                if let Some(prev) = previous_png_bytes.as_ref()
                    && let Ok(cur) = fs::read(&target_path).await
                    && sha256_hex(&cur) == sha256_hex(prev)
                {
                    let marker_key = character_replace_quarantine_key(&file_stem);
                    let _ = self
                        .library
                        .write_async(move |conn| {
                            conn.execute(
                                "DELETE FROM schema_meta WHERE key = ?1",
                                params![marker_key],
                            )
                            .map_err(|e| {
                                map_sqlite_error("Clear quarantine after disk error", e)
                            })?;
                            Ok(())
                        })
                        .await;
                }
            }
            return Err(disk_err);
        }

        match self
            .upsert_character_after_disk_write_inner(
                &file_stem,
                decoded,
                final_card_json,
                if is_replace {
                    CharacterWriteMode::Replace
                } else {
                    CharacterWriteMode::NewAsset
                },
            )
            .await
        {
            Ok(character) => Ok(character),
            Err(db_err) => {
                if let Some(prev_bytes) = previous_png_bytes {
                    // SQLite transaction rolled back (old row + old scripts intact). Restore the
                    // original PNG bytes so disk and SQLite stay consistent (P1-R6-09, P1-R7-10).
                    if let Err(restore_err) =
                        Self::replace_character_png_file(&target_path, &prev_bytes).await
                    {
                        // Fail-closed: disk still has the new PNG, so wipe old approvals AND check
                        // the wipe result (NEVER ignore failure; keep quarantine marker intact if
                        // wipe also fails so old approvals remain blocked, P1-R7-10).
                        let stem_wipe = file_stem.clone();
                        let canonical_wipe = Self::canonical_script_owner(&file_stem);
                        let marker_key = character_replace_quarantine_key(&file_stem);
                        let canonical_marker_key =
                            character_replace_quarantine_key(&canonical_wipe);
                        let wipe_res = self
                            .library
                            .write_async(move |conn| {
                                let tx = conn
                                    .transaction_with_behavior(TransactionBehavior::Immediate)
                                    .map_err(|e| {
                                        map_sqlite_error("Begin fail-closed script wipe tx", e)
                                    })?;
                                tx.execute(
                                    "DELETE FROM scripts
                                     WHERE scope_kind = 'character' AND (owner_id = ?1 OR owner_id = ?2)",
                                    params![&stem_wipe, &canonical_wipe],
                                )
                                .map_err(|e| map_sqlite_error("Fail-closed wipe scripts", e))?;
                                tx.execute(
                                    "DELETE FROM script_scope_seed_state
                                     WHERE scope_kind = 'character' AND (owner_id = ?1 OR owner_id = ?2)",
                                    params![&stem_wipe, &canonical_wipe],
                                )
                                .map_err(|e| map_sqlite_error("Fail-closed wipe seed state", e))?;
                                tx.execute(
                                    "DELETE FROM schema_meta WHERE key = ?1 OR key = ?2",
                                    params![&marker_key, &canonical_marker_key],
                                )
                                .map_err(|e| {
                                    map_sqlite_error("Clear quarantine after fail-closed wipe", e)
                                })?;
                                tx.commit()
                                    .map_err(|e| map_sqlite_error("Commit fail-closed wipe tx", e))?;
                                Ok(())
                            })
                            .await;
                        return match wipe_res {
                            Ok(()) => Err(DomainError::InternalError(format!(
                                "Character replace DB commit failed ({db_err}); restoring previous PNG also failed ({restore_err}); prior script approvals were wiped fail-closed"
                            ))),
                            Err(wipe_err) => Err(DomainError::InternalError(format!(
                                "Character replace DB commit failed ({db_err}); restoring previous PNG failed ({restore_err}); fail-closed script wipe also failed ({wipe_err}); character remains quarantined so prior approvals cannot execute"
                            ))),
                        };
                    }
                    // Original PNG restored byte-for-byte; clear the quarantine marker now.
                    let marker_key = character_replace_quarantine_key(&file_stem);
                    let _ = self
                        .library
                        .write_async(move |conn| {
                            conn.execute(
                                "DELETE FROM schema_meta WHERE key = ?1",
                                params![marker_key],
                            )
                            .map_err(|e| {
                                map_sqlite_error("Clear quarantine after PNG rollback", e)
                            })?;
                            Ok(())
                        })
                        .await;
                    self.hot_cache.lock().await.remove(&file_stem);
                } else {
                    // New import DB commit failed: remove the newly created PNG so no orphaned
                    // file remains on disk.
                    let _ = fs::remove_file(&target_path).await;
                    self.hot_cache.lock().await.remove(&file_stem);
                }
                Err(db_err)
            }
        }
    }

    async fn remove_rename_source(&self, path: &Path) -> std::io::Result<()> {
        #[cfg(test)]
        if self.blocked_rename_source.as_deref() == Some(path) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        fs::remove_file(path).await
    }

    async fn rename_inner(
        &self,
        old_name: &str,
        new_name: &str,
        exact_target_stem: Option<&str>,
    ) -> Result<Character, DomainError> {
        self.ensure_directory_exists().await?;

        let old_path = self.get_character_path(old_name)?;
        let new_name = new_name.trim();

        const MAX_AUTO_STEM_RETRIES: usize = 4;
        let mut attempt = 0usize;
        let (target_file_stem, new_path, _stem_guards) = loop {
            attempt += 1;
            let candidate_stem = match exact_target_stem {
                Some(exact) => {
                    let trimmed = exact.trim();
                    if !validate_path_segment(trimmed) {
                        return Err(DomainError::InvalidData(format!(
                            "Invalid exact target character stem: `{trimmed}`"
                        )));
                    }
                    trimmed.to_owned()
                }
                None => self.resolve_renamed_file_stem_safe(new_name).await?,
            };
            let candidate_path = self.get_character_path(&candidate_stem)?;
            let guards = self.lock_stems_ordered(old_name, &candidate_stem).await;
            if exact_target_stem.is_none() {
                let rechecked = self.resolve_renamed_file_stem_safe(new_name).await?;
                if rechecked != candidate_stem {
                    if attempt < MAX_AUTO_STEM_RETRIES {
                        continue;
                    }
                    return Err(DomainError::Conflict(format!(
                        "Rename target stem for `{new_name}` changed concurrently from `{candidate_stem}` to `{rechecked}`"
                    )));
                }
            } else if old_path != candidate_path && candidate_path.exists() {
                return Err(DomainError::Conflict(format!(
                    "Cannot rename character `{old_name}` to `{candidate_stem}`: target PNG already exists"
                )));
            }
            break (candidate_stem, candidate_path, guards);
        };

        if !old_path.exists() {
            return Err(DomainError::NotFound(format!(
                "Character not found: {old_name}"
            )));
        }

        // Reconcile any crash-interrupted replacement quarantine on `old_name` BEFORE reading
        // or migrating the character so stale approvals from a replaced card can NEVER be
        // carried over under a renamed owner (P1-R8-09).
        self.reconcile_replace_quarantine_if_present(old_name, &old_path)
            .await?;

        let old_image_data = fs::read(&old_path).await.map_err(|e| {
            DomainError::InternalError(format!("Failed to read character file: {e}"))
        })?;

        let card_json = read_character_data_from_png(&old_image_data)?;
        let invalid_card = |error: serde_json::Error| {
            DomainError::InvalidData(format!("Failed to parse character data: {error}"))
        };
        let mut card = JsonDocument::parse(card_json.as_bytes()).map_err(invalid_card)?;
        let name_val = Value::from(new_name);
        card.set("name", &name_val);
        card.object_entry(&["data"])
            .map_err(invalid_card)?
            .set("name", &name_val);

        let updated_card_json = card.to_string();
        let new_image_data = write_character_data_to_png(&old_image_data, &updated_card_json)?;
        let decoded = decode_character_png(&new_image_data)?;

        // Publish the new PNG while keeping the original `old_path` intact on disk until the
        // single SQLite transaction succeeds, so any failure restores the original file cleanly.
        Self::replace_character_png_file(&new_path, &new_image_data).await?;
        let (png_size, png_mtime_ms, png_ctime_ms) = match Self::stat_png(&new_path).await {
            Ok(stat) => stat,
            Err(error) => {
                if old_path != new_path {
                    let _ = fs::remove_file(&new_path).await;
                } else {
                    let _ = Self::replace_character_png_file(&old_path, &old_image_data).await;
                }
                return Err(error);
            }
        };

        let old_avatar = format!("{old_name}.png");
        let new_avatar = format!("{target_file_stem}.png");
        let old_owner = Self::owner_key(old_name);
        let new_owner = Self::owner_key(&target_file_stem);

        let tx_old_avatar = old_avatar.clone();
        let tx_new_avatar = new_avatar.clone();
        let tx_old_owner = old_owner.clone();
        let tx_new_owner = new_owner.clone();
        let tx_target_stem = target_file_stem.clone();
        let tx_card_json = updated_card_json.clone();
        let tx_old_quarantine = character_replace_quarantine_key(old_name);
        let tx_new_quarantine = character_replace_quarantine_key(&target_file_stem);

        let sql_result = self
            .library
            .tx_async(move |tx| {
                // Defense-in-depth inside the exclusive SQLite write tx: refuse renaming if either
                // source or target still carries an active replace quarantine marker (P1-R8-09).
                let quarantined_count: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM schema_meta WHERE key = ?1 OR key = ?2",
                        params![tx_old_quarantine, tx_new_quarantine],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Check replace quarantine on rename", e))?;
                if quarantined_count > 0 {
                    return Err(DomainError::Conflict(format!(
                        "Cannot rename character to '{}': an unresolved replace quarantine marker is active",
                        tx_target_stem
                    )));
                }
                if tx_old_avatar != tx_new_avatar {
                    let target_char_exists: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM characters WHERE avatar = ?1",
                            [&tx_new_avatar],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Check target character row on rename", e))?;
                    if target_char_exists > 0 {
                        return Err(DomainError::Conflict(format!(
                            "Cannot rename character to '{}': target character already exists",
                            tx_target_stem
                        )));
                    }
                }
                if tx_old_owner != tx_new_owner {
                    let target_count: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM chats WHERE kind = 'character' AND owner_key = ?1",
                            [&tx_new_owner],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Check target chats on rename", e))?;
                    let target_store_count: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM chat_store_kv
                             WHERE scope_kind = 'character' AND owner_key = ?1",
                            [&tx_new_owner],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Check target chat_store_kv on rename", e))?;
                    if target_count > 0 || target_store_count > 0 {
                        return Err(DomainError::Conflict(format!(
                            "Cannot rename character to '{}': target chat scope already has retained chats or store data",
                            tx_new_owner
                        )));
                    }
                    tx.execute(
                        "UPDATE chats SET owner_key = ?1 WHERE kind = 'character' AND owner_key = ?2",
                        params![tx_new_owner, tx_old_owner],
                    )
                    .map_err(|e| map_sqlite_error("Move character chats on rename", e))?;
                    tx.execute(
                        "UPDATE chat_store_kv
                         SET owner_key = ?1
                         WHERE scope_kind = 'character' AND owner_key = ?2",
                        params![tx_new_owner, tx_old_owner],
                    )
                    .map_err(|e| map_sqlite_error("Move character chat_store_kv on rename", e))?;
                }
                if tx_old_avatar != tx_new_avatar {
                    tx.execute(
                        "DELETE FROM characters WHERE avatar = ?1",
                        [&tx_old_avatar],
                    )
                    .map_err(|e| map_sqlite_error("Delete old character row on rename", e))?;
                }

                let (chat_size, date_last_chat) =
                    Self::query_owner_chat_stats(tx, &tx_new_owner)?;
                let character = Self::apply_file_and_chat_facts(
                    decoded,
                    &tx_target_stem,
                    &tx_new_avatar,
                    png_ctime_ms,
                    png_mtime_ms,
                    chat_size,
                    date_last_chat,
                );
                let db_row = Self::build_db_row(
                    &character,
                    &tx_card_json,
                    &tx_new_avatar,
                    png_size,
                    png_mtime_ms,
                    png_ctime_ms,
                )?;
                Self::upsert_row_in_conn(tx, &db_row)?;
                Ok((character, chat_size, date_last_chat))
            })
            .await;

        let (character, chat_size, date_last_chat) = match sql_result {
            Ok(res) => res,
            Err(error) => {
                let rollback_err = if old_path != new_path {
                    match fs::remove_file(&new_path).await {
                        Ok(()) => None,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => Some(format!(
                            "removing staged PNG {} failed: {e}",
                            new_path.display()
                        )),
                    }
                } else {
                    Self::replace_character_png_file(&old_path, &old_image_data)
                        .await
                        .err()
                        .map(|e| format!("restoring PNG {} failed: {e}", old_path.display()))
                };
                if let Some(rb) = rollback_err {
                    return Err(DomainError::InternalError(format!(
                        "Character rename SQL failed: {error}; additionally PNG rollback failed: {rb}"
                    )));
                }
                return Err(error);
            }
        };

        if old_path != new_path
            && let Err(remove_err) = self.remove_rename_source(&old_path).await
        {
            // Roll back both the newly created PNG and SQL state, propagating any rollback errors.
            let mut rollback_errors = Vec::<String>::new();
            if let Err(e) = fs::remove_file(&new_path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                rollback_errors.push(format!(
                    "removing new character PNG {} failed: {e}",
                    new_path.display()
                ));
            }
            let restore_old_stat = match Self::stat_png(&old_path).await {
                Ok(stat) => Some(stat),
                Err(e) => {
                    rollback_errors.push(format!(
                        "stat old character PNG {} during rollback failed: {e}",
                        old_path.display()
                    ));
                    None
                }
            };
            let restore_decoded = match decode_character_png(&old_image_data) {
                Ok(dec) => Some(dec),
                Err(e) => {
                    rollback_errors.push(format!(
                        "decode old character PNG during rollback failed: {e}"
                    ));
                    None
                }
            };
            let restore_old_name = old_name.to_owned();
            if let Err(tx_err) = self
                .library
                .tx_async(move |tx| {
                    if old_owner != new_owner {
                        tx.execute(
                            "UPDATE chats SET owner_key = ?1 WHERE kind = 'character' AND owner_key = ?2",
                            params![old_owner, new_owner],
                        )
                        .map_err(|e| map_sqlite_error("Rollback character chats on rename", e))?;
                        tx.execute(
                            "UPDATE chat_store_kv SET owner_key = ?1 WHERE scope_kind = 'character' AND owner_key = ?2",
                            params![old_owner, new_owner],
                        )
                        .map_err(|e| map_sqlite_error("Rollback character chat_store_kv on rename", e))?;
                    }
                    tx.execute("DELETE FROM characters WHERE avatar = ?1", [&new_avatar])
                        .map_err(|e| map_sqlite_error("Rollback new character row on rename", e))?;
                    if let (Some((sz, mt, ct)), Some(dec)) = (restore_old_stat, restore_decoded) {
                        let (cs, dl) = Self::query_owner_chat_stats(tx, &old_owner)?;
                        let ch = Self::apply_file_and_chat_facts(
                            dec,
                            &restore_old_name,
                            &old_avatar,
                            ct,
                            mt,
                            cs,
                            dl,
                        );
                        let row = Self::build_db_row(&ch, &card_json, &old_avatar, sz, mt, ct)?;
                        Self::upsert_row_in_conn(tx, &row)?;
                    }
                    Ok(())
                })
                .await
            {
                rollback_errors.push(format!("SQL compensation transaction failed: {tx_err}"));
            }
            if !rollback_errors.is_empty() {
                return Err(DomainError::InternalError(format!(
                    "Failed to delete old character file {} during rename: {remove_err}; additionally rollback failed ({}); original PNG remains at {}",
                    old_path.display(),
                    rollback_errors.join("; "),
                    old_path.display()
                )));
            }
            return Err(DomainError::InternalError(format!(
                "Failed to delete old character file during rename: {remove_err}"
            )));
        }

        let mut cache = self.hot_cache.lock().await;
        cache.remove(old_name);
        cache.insert(
            target_file_stem,
            png_size,
            png_mtime_ms,
            chat_size,
            date_last_chat,
            Arc::new(character.clone()),
        );
        Ok(character)
    }
}

#[async_trait]
impl CharacterRepository for SqliteCharacterRepository {
    async fn find_by_name(&self, name: &str) -> Result<Character, DomainError> {
        self.find_shared_by_name(name).await.map(|c| (*c).clone())
    }

    async fn find_shared_by_name(&self, name: &str) -> Result<Arc<Character>, DomainError> {
        self.find_shared_with_cached_json(name)
            .await
            .map(|(character, _)| character)
    }

    async fn find_shared_with_cached_json(
        &self,
        name: &str,
    ) -> Result<(Arc<Character>, Option<Arc<String>>), DomainError> {
        let path = self.get_character_path(name)?;
        // Synchronize with in-flight replace/rename/delete on this stem so quarantine
        // reconciliation NEVER races an active pre-disk replacement marker (P1-R8-08).
        let _stem_guard = self.lock_stem(name).await;
        let avatar = format!("{name}.png");
        let (png_size, png_mtime_ms, png_ctime_ms) = match Self::stat_png(&path).await {
            Ok(stat) => stat,
            Err(DomainError::NotFound(_)) => {
                self.hot_cache.lock().await.remove(name);
                let _ = self
                    .library
                    .delete_row_async(
                        "DELETE FROM characters WHERE avatar = ?1",
                        avatar,
                        "Prune missing character",
                        None,
                    )
                    .await;
                return Err(DomainError::NotFound(format!(
                    "Character not found: {name}"
                )));
            }
            Err(error) => return Err(error),
        };
        // Reconcile any crash-interrupted replacement quarantine BEFORE serving cached or
        // disk-resynced character data (P1-R7-10).
        self.reconcile_replace_quarantine_if_present(name, &path)
            .await?;

        let owner_key = Self::owner_key(name);
        let avatar_q = avatar.clone();
        let (db_hit, (chat_size, date_last_chat)) = self
            .library
            .read_async(move |conn| {
                let row: Option<(String, i64, i64)> = query_optional(
                    conn,
                    "SELECT full_card_json, png_size, png_mtime_ms FROM characters WHERE avatar = ?1",
                    [&avatar_q],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Load character row",
                )?;
                let stats = Self::query_owner_chat_stats(conn, &owner_key)?;
                Ok((row, stats))
            })
            .await?;

        if let Some(hit) =
            self.hot_cache
                .lock()
                .await
                .get(name, png_size, png_mtime_ms, chat_size, date_last_chat)
        {
            return Ok(hit);
        }

        let (character, needs_db_upsert, card_json_for_upsert) =
            if let Some((full_card_json, db_size, db_mtime)) = db_hit
                && db_size == png_size
                && db_mtime == png_mtime_ms
                && let Ok(decoded) = decode_character(full_card_json)
            {
                (decoded, false, None)
            } else {
                let card_json = read_character_data_from_png_file(&path).await?;
                let decoded = decode_character(card_json.clone())?;
                (decoded, true, Some(card_json))
            };

        let character = Self::apply_file_and_chat_facts(
            character,
            name,
            &avatar,
            png_ctime_ms,
            png_mtime_ms,
            chat_size,
            date_last_chat,
        );

        if needs_db_upsert && let Some(card_json) = card_json_for_upsert {
            let db_row = Self::build_db_row(
                &character,
                &card_json,
                &avatar,
                png_size,
                png_mtime_ms,
                png_ctime_ms,
            )?;
            self.library
                .write_async(move |conn| Self::upsert_row_in_conn(conn, &db_row))
                .await?;
        }

        let shared = Arc::new(character);
        self.hot_cache.lock().await.insert(
            name.to_owned(),
            png_size,
            png_mtime_ms,
            chat_size,
            date_last_chat,
            Arc::clone(&shared),
        );
        Ok((shared, None))
    }

    async fn cache_serialized_json(
        &self,
        name: &str,
        character: &Arc<Character>,
        serialized_json: Arc<String>,
    ) -> bool {
        self.hot_cache
            .lock()
            .await
            .attach_json(name, character, serialized_json)
    }

    async fn find_all(&self, shallow: bool) -> Result<Vec<Character>, DomainError> {
        self.ensure_directory_exists().await?;
        // If any character has a crash-interrupted replace quarantine marker, reconcile it under
        // its non-blocking per-stem lock BEFORE listing/syncing rows so `find_all()` neither races
        // an active replace/rename nor updates `characters` while leaving stale scripts/approvals
        // intact (P1-R8-08, P2-R9-03).
        let quarantined_keys: Vec<String> = self
            .library
            .read_async(|conn| {
                query_vec(
                    conn,
                    "SELECT key FROM schema_meta WHERE key LIKE 'character_replace_in_progress:%'",
                    [],
                    |r| r.get::<_, String>(0),
                    [
                        "Prepare list quarantine markers",
                        "Query quarantine markers",
                        "Read quarantine marker key",
                    ],
                )
            })
            .await?;
        for marker_key in quarantined_keys {
            if let Some(stem) = marker_key.strip_prefix("character_replace_in_progress:")
                && let Ok(path) = self.get_character_path(stem)
                && path.exists()
                && let Some(_stem_guard) = self.try_lock_stem(stem)
            {
                let _ = self
                    .reconcile_replace_quarantine_if_present(stem, &path)
                    .await;
            }
        }

        let png_paths = list_files_with_extension(&self.characters_dir, "png").await?;

        let mut disk_entries = Vec::with_capacity(png_paths.len());
        let mut disk_avatars = HashSet::with_capacity(png_paths.len());
        for path in png_paths {
            let (Some(stem), Some(avatar)) = (
                path.file_stem().and_then(|s| s.to_str()),
                path.file_name().and_then(|s| s.to_str()),
            ) else {
                continue;
            };
            let Ok((png_size, png_mtime_ms, png_ctime_ms)) = Self::stat_png(&path).await else {
                continue;
            };
            disk_avatars.insert(avatar.to_owned());
            disk_entries.push(DiskPngStat {
                stem: stem.to_owned(),
                avatar: avatar.to_owned(),
                path,
                png_size,
                png_mtime_ms,
                png_ctime_ms,
            });
        }

        let (db_rows, chat_stats) = self
            .library
            .read_async(move |conn| {
                // Only load `shallow_json` when listing shallow cards so heavy
                // `full_card_json` blobs (multi-MB character books / greetings)
                // are never read from SQLite during startup or list views.
                let sql = if shallow {
                    "SELECT avatar, shallow_json, png_size, png_mtime_ms FROM characters"
                } else {
                    "SELECT avatar, full_card_json, png_size, png_mtime_ms FROM characters"
                };
                let map: HashMap<_, _> = query_vec(
                    conn,
                    sql,
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            (
                                r.get::<_, String>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, i64>(3)?,
                            ),
                        ))
                    },
                    [
                        "Prepare list characters",
                        "Query list characters",
                        "Read character row",
                    ],
                )?
                .into_iter()
                .collect();
                let stats = Self::query_all_chat_stats(conn)?;
                Ok((map, stats))
            })
            .await?;

        let stale_avatars: Vec<String> = db_rows
            .keys()
            .filter(|avatar| !disk_avatars.contains(*avatar))
            .cloned()
            .collect();

        let mut characters = Vec::with_capacity(disk_entries.len());
        let mut upserts = Vec::new();

        for entry in disk_entries {
            let owner_key = Self::owner_key(&entry.stem);
            let (chat_size, date_last_chat) = chat_stats.get(&owner_key).copied().unwrap_or((0, 0));

            if let Some((payload_json, db_size, db_mtime)) = db_rows.get(&entry.avatar)
                && *db_size == entry.png_size
                && *db_mtime == entry.png_mtime_ms
            {
                if shallow
                    && let Ok(mut cached_shallow) = serde_json::from_str::<Character>(payload_json)
                {
                    // `Character::shallow` is `#[serde(skip)]`, so restore the
                    // shallow projection marker explicitly after deserializing.
                    cached_shallow.shallow = true;
                    cached_shallow.chat_size = chat_size;
                    cached_shallow.date_last_chat = date_last_chat;
                    cached_shallow.avatar = entry.avatar;
                    cached_shallow.file_name = Some(entry.stem);
                    characters.push(cached_shallow);
                    continue;
                }
                if !shallow && let Ok(decoded) = decode_character(payload_json.clone()) {
                    characters.push(Self::apply_file_and_chat_facts(
                        decoded,
                        &entry.stem,
                        &entry.avatar,
                        entry.png_ctime_ms,
                        entry.png_mtime_ms,
                        chat_size,
                        date_last_chat,
                    ));
                    continue;
                }
            }

            match read_character_data_from_png_file(&entry.path)
                .await
                .and_then(|card_json| {
                    let decoded = decode_character(card_json.clone())?;
                    Ok((decoded, card_json))
                }) {
                Ok((decoded, card_json)) => {
                    let full = Self::apply_file_and_chat_facts(
                        decoded,
                        &entry.stem,
                        &entry.avatar,
                        entry.png_ctime_ms,
                        entry.png_mtime_ms,
                        chat_size,
                        date_last_chat,
                    );
                    if let Ok(db_row) = Self::build_db_row(
                        &full,
                        &card_json,
                        &entry.avatar,
                        entry.png_size,
                        entry.png_mtime_ms,
                        entry.png_ctime_ms,
                    ) {
                        upserts.push((
                            entry.stem.clone(),
                            entry.path.clone(),
                            entry.png_size,
                            entry.png_mtime_ms,
                            db_row,
                        ));
                    }
                    characters.push(if shallow { full.into_shallow() } else { full });
                }
                Err(error) => {
                    tracing::error!(
                        target: tt_contracts::observability::USER_VISIBLE_ERROR,
                        "Failed to process character {}: {}",
                        entry.stem,
                        error
                    );
                }
            }
        }

        // Write back stale prunes and scanned upserts strictly under per-stem `try_lock_stem` +
        // re-verified disk facts so `find_all()` can NEVER race an in-flight rename/replace/delete,
        // pre-insert a rename target row, or overwrite newer rows with stale scan results (P2-R9-03).
        for avatar in stale_avatars {
            let Some(stem) = avatar
                .strip_suffix(".png")
                .or_else(|| avatar.strip_suffix(".PNG"))
            else {
                continue;
            };
            let Some(_stem_guard) = self.try_lock_stem(stem) else {
                continue;
            };
            let Ok(path) = self.get_character_path(stem) else {
                continue;
            };
            if path.exists() {
                continue;
            }
            let marker_key = character_replace_quarantine_key(stem);
            let avatar_del = avatar.clone();
            let _ = self
                .library
                .tx_async(move |tx| {
                    let quarantined: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                            [&marker_key],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Check quarantine before stale prune", e))?;
                    if quarantined == 0 {
                        exec(
                            tx,
                            "DELETE FROM characters WHERE avatar = ?1",
                            [&avatar_del],
                            "Prune deleted character row",
                        )?;
                    }
                    Ok(())
                })
                .await;
        }
        for (stem, path, scanned_size, scanned_mtime_ms, db_row) in upserts {
            let Some(_stem_guard) = self.try_lock_stem(&stem) else {
                continue;
            };
            let Ok((cur_size, cur_mtime_ms, _)) = Self::stat_png(&path).await else {
                continue;
            };
            if cur_size != scanned_size || cur_mtime_ms != scanned_mtime_ms {
                continue;
            }
            let marker_key = character_replace_quarantine_key(&stem);
            let _ = self
                .library
                .tx_async(move |tx| {
                    let quarantined: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                            [&marker_key],
                            |r| r.get(0),
                        )
                        .map_err(|e| {
                            map_sqlite_error("Check quarantine before find_all upsert", e)
                        })?;
                    if quarantined == 0 {
                        Self::upsert_row_in_conn(tx, &db_row)?;
                    }
                    Ok(())
                })
                .await;
        }

        Ok(characters)
    }

    async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
        self.ensure_directory_exists().await?;
        let character_files = list_files_with_extension(&self.characters_dir, "png").await?;
        let mut avatars = Vec::with_capacity(character_files.len());
        for path in character_files {
            if let Some(file_name) = path.file_name().and_then(|s| s.to_str()) {
                avatars.push(file_name.to_owned());
            }
        }
        Ok(avatars)
    }

    async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError> {
        let file_path = self.get_character_path(name)?;
        let _stem_guard = self.lock_stem(name).await;
        if !file_path.exists() {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        }

        // Stage the PNG removal aside so a failed SQL transaction restores the file intact.
        let staged_path = unique_temp_path(&file_path);
        fs::rename(&file_path, &staged_path).await.map_err(|e| {
            DomainError::InternalError(format!("Failed to stage character file deletion: {e}"))
        })?;

        let avatar = format!("{name}.png");
        let owner_key = Self::owner_key(name);
        let stem_for_scripts = name.to_owned();
        let canonical_owner = Self::canonical_script_owner(name);
        let marker_key = character_replace_quarantine_key(name);
        let canonical_marker_key = character_replace_quarantine_key(&canonical_owner);
        let sql_result = self
            .library
            .tx_async(move |tx| {
                exec(
                    tx,
                    "DELETE FROM characters WHERE avatar = ?1",
                    [&avatar],
                    "Delete character row",
                )?;
                // Atomically delete character scripts, seed state, and any replace quarantine
                // marker in the SAME SQLite transaction as the character row so a DB failure
                // rolls back cleanly and preserves original scripts/approvals intact (P1-R7-11).
                exec(
                    tx,
                    "DELETE FROM scripts
                     WHERE scope_kind = 'character' AND (owner_id = ?1 OR owner_id = ?2)",
                    params![&stem_for_scripts, &canonical_owner],
                    "Delete character scripts",
                )?;
                exec(
                    tx,
                    "DELETE FROM script_scope_seed_state
                     WHERE scope_kind = 'character' AND (owner_id = ?1 OR owner_id = ?2)",
                    params![&stem_for_scripts, &canonical_owner],
                    "Delete character script seed state",
                )?;
                exec(
                    tx,
                    "DELETE FROM schema_meta WHERE key = ?1 OR key = ?2",
                    params![&marker_key, &canonical_marker_key],
                    "Delete character replace quarantine marker",
                )?;
                if delete_chats {
                    exec(
                        tx,
                        "DELETE FROM chats WHERE kind = 'character' AND owner_key = ?1",
                        [&owner_key],
                        "Delete character chats",
                    )?;
                    exec(
                        tx,
                        "DELETE FROM chat_store_kv WHERE scope_kind = 'character' AND owner_key = ?1",
                        [&owner_key],
                        "Delete character chat_store_kv",
                    )?;
                }
                Ok(())
            })
            .await;

        if let Err(error) = sql_result {
            if let Err(rollback_err) = fs::rename(&staged_path, &file_path).await {
                return Err(DomainError::InternalError(format!(
                    "Character delete SQL failed ({error}); additionally restoring staged PNG from {} to {} failed ({rollback_err})",
                    staged_path.display(),
                    file_path.display()
                )));
            }
            return Err(error);
        }

        let _ = fs::remove_file(&staged_path).await;
        self.hot_cache.lock().await.remove(name);
        Ok(())
    }

    async fn write_character_card_json(
        &self,
        name: &str,
        character_card_json: &str,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<Character, DomainError> {
        let file_path = self.get_character_path(name)?;
        let _stem_guard = self.lock_stem(name).await;
        if !file_path.exists() {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        }
        self.reconcile_replace_quarantine_if_present(name, &file_path)
            .await?;

        let replaced_avatar = avatar_path.is_some();
        let image_data = if let Some(avatar_path) = avatar_path {
            let file_data = fs::read(avatar_path).await.map_err(|e| {
                DomainError::InternalError(format!("Failed to read avatar file: {e}"))
            })?;
            self.avatar_images.process(file_data, crop).await?
        } else {
            fs::read(&file_path).await.map_err(|e| {
                DomainError::InternalError(format!("Failed to read character file: {e}"))
            })?
        };

        let new_image_data = write_character_data_to_png(&image_data, character_card_json)?;
        let decoded = decode_character_png(&new_image_data)?;
        if (replaced_avatar || new_image_data != image_data)
            && let Err(error) = Self::replace_character_png_file(&file_path, &new_image_data).await
        {
            self.hot_cache.lock().await.remove(name);
            return Err(error);
        }

        self.upsert_character_after_disk_write(name, decoded, character_card_json.to_owned())
            .await
    }

    async fn resolve_rename_target_stem(
        &self,
        requested_name: &str,
    ) -> Result<String, DomainError> {
        self.ensure_directory_exists().await?;
        self.resolve_renamed_file_stem_safe(requested_name.trim())
            .await
    }

    async fn rename(&self, old_name: &str, new_name: &str) -> Result<Character, DomainError> {
        self.rename_inner(old_name, new_name, None).await
    }

    async fn rename_to_exact_stem(
        &self,
        old_name: &str,
        new_display_name: &str,
        exact_target_stem: &str,
    ) -> Result<Character, DomainError> {
        self.rename_inner(old_name, new_display_name, Some(exact_target_stem))
            .await
    }

    async fn duplicate(&self, name: &str) -> Result<Character, DomainError> {
        self.ensure_directory_exists().await?;

        let source_file_stem = normalize_character_file_stem(name)?;
        let source_path = self.get_character_path(&source_file_stem)?;
        let (base, mut suffix) = Self::duplicate_stem_base_and_start(&source_file_stem)?;

        // Advance `suffix` monotonically past BOTH on-disk files AND SQLite-occupied stems
        // (character rows, quarantine markers, orphaned scripts/seed state) so an orphaned DB
        // entry on `Alice_1` cleanly skips to `Alice_2` instead of looping on `Alice_1` (P2-R10-03).
        let mut chosen = None;
        for _ in 0..64 {
            while self
                .get_character_path(&format!("{base}_{suffix}"))?
                .exists()
            {
                suffix = suffix.checked_add(1).ok_or_else(|| {
                    DomainError::InvalidData(format!(
                        "Character duplicate suffix overflow for `{source_file_stem}`"
                    ))
                })?;
            }
            let candidate_stem = format!("{base}_{suffix}");
            let candidate_path = self.get_character_path(&candidate_stem)?;
            let guards = self
                .lock_stems_ordered(&source_file_stem, &candidate_stem)
                .await;
            if !source_path.exists() {
                return Err(DomainError::NotFound(format!(
                    "Character not found: {source_file_stem}"
                )));
            }
            if !candidate_path.exists() && !self.is_stem_occupied_in_db(&candidate_stem).await? {
                chosen = Some((candidate_stem, candidate_path, guards));
                break;
            }
            suffix = suffix.checked_add(1).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Character duplicate suffix overflow for `{source_file_stem}`"
                ))
            })?;
        }
        let (target_file_stem, target_path, _stem_guards) = chosen.ok_or_else(|| {
            DomainError::Conflict(format!(
                "Unable to allocate unique duplicate filename for `{source_file_stem}`"
            ))
        })?;
        self.reconcile_replace_quarantine_if_present(&source_file_stem, &source_path)
            .await?;

        let card_json = read_character_data_from_png_file(&source_path).await?;
        let decoded = decode_character(card_json.clone())?;

        fs::copy(&source_path, &target_path).await.map_err(|e| {
            DomainError::InternalError(format!("Failed to duplicate character file: {e}"))
        })?;

        match self
            .upsert_character_after_disk_write_inner(
                &target_file_stem,
                decoded,
                card_json,
                CharacterWriteMode::NewAsset,
            )
            .await
        {
            Ok(character) => Ok(character),
            Err(err) => {
                let _ = fs::remove_file(&target_path).await;
                Err(err)
            }
        }
    }

    async fn import_character(
        &self,
        file_path: &Path,
        preserve_file_name: Option<String>,
    ) -> Result<Character, DomainError> {
        self.ensure_directory_exists().await?;
        self.import_character_file(
            file_path,
            CharacterImportMode::New {
                preserve_file_name: preserve_file_name.as_deref(),
            },
        )
        .await
    }

    async fn replace_character(
        &self,
        file_path: &Path,
        name: &str,
        primary_lorebook: &str,
    ) -> Result<Character, DomainError> {
        self.ensure_directory_exists().await?;
        if !validate_path_segment(name) {
            return Err(DomainError::InvalidData(
                "Character storage identity is invalid".to_string(),
            ));
        }
        if !self.get_character_path(name)?.exists() {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        }

        self.import_character_file(
            file_path,
            CharacterImportMode::Replace {
                file_stem: name,
                primary_lorebook,
            },
        )
        .await
    }

    async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError> {
        let path = self.get_character_path(name)?;
        let _stem_guard = self.lock_stem(name).await;
        let (png_size, png_mtime_ms, _) = match Self::stat_png(&path).await {
            Ok(stat) => stat,
            Err(DomainError::NotFound(_)) => {
                return Err(DomainError::NotFound(format!(
                    "Character not found: {name}"
                )));
            }
            Err(e) => return Err(e),
        };
        self.reconcile_replace_quarantine_if_present(name, &path)
            .await?;
        let avatar = format!("{name}.png");
        let cached: Option<String> = self
            .library
            .read_async(move |conn| {
                query_optional(
                    conn,
                    "SELECT full_card_json FROM characters
                     WHERE avatar = ?1 AND png_size = ?2 AND png_mtime_ms = ?3",
                    params![avatar, png_size, png_mtime_ms],
                    |r| r.get(0),
                    "Read cached character card json",
                )
            })
            .await?;

        if let Some(json) = cached {
            return Ok(json);
        }
        read_character_data_from_png_file(&path).await
    }

    async fn export_character_png_bytes(
        &self,
        name: &str,
        character_card_json: &str,
    ) -> Result<Vec<u8>, DomainError> {
        let file_path = self.get_character_path(name)?;
        if !file_path.exists() {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        }
        let image_data = fs::read(&file_path).await.map_err(|e| {
            DomainError::InternalError(format!("Failed to read character file: {e}"))
        })?;
        write_character_data_to_png(&image_data, character_card_json)
    }

    async fn create_with_avatar(
        &self,
        file_name: &str,
        character_card_json: &str,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<CharacterCreateResult, DomainError> {
        self.ensure_directory_exists().await?;

        let avatar_carrier = self
            .resolve_create_avatar_carrier(avatar_path, crop)
            .await?;
        let (image_data, warnings) = self
            .write_create_character_png(avatar_carrier, character_card_json)
            .await?;
        let decoded = decode_character_png(&image_data)?;

        let base = normalize_character_file_stem(file_name)?;
        let mut chosen = None;
        for suffix in 0..64usize {
            let candidate = if suffix == 0 {
                self.ensure_unique_file_stem(&base)?
            } else {
                format!("{base}{suffix}")
            };
            let path = self.get_character_path(&candidate)?;
            let guard = self.lock_stem(&candidate).await;
            if !path.exists() && !self.is_stem_occupied_in_db(&candidate).await? {
                chosen = Some((candidate, path, guard));
                break;
            }
        }
        let (file_stem, file_path, _stem_guard) = chosen.ok_or_else(|| {
            DomainError::Conflict(format!(
                "Unable to allocate unique character filename stem for `{base}`"
            ))
        })?;
        Self::replace_character_png_file(&file_path, &image_data).await?;

        let character = match self
            .upsert_character_after_disk_write_inner(
                &file_stem,
                decoded,
                character_card_json.to_owned(),
                CharacterWriteMode::NewAsset,
            )
            .await
        {
            Ok(character) => character,
            Err(err) => {
                let _ = fs::remove_file(&file_path).await;
                return Err(err);
            }
        };
        Ok(CharacterCreateResult {
            character,
            warnings,
        })
    }

    async fn get_character_chats(
        &self,
        name: &str,
        simple: bool,
    ) -> Result<Vec<CharacterChat>, DomainError> {
        let owner_key = Self::owner_key(name);
        self.library
            .read_async(move |conn| {
                let rows = query_vec(
                    conn,
                    "SELECT file_name, byte_size, message_count, last_message_full, last_message_epoch_ms
                     FROM chats
                     WHERE kind = 'character' AND owner_key = ?1
                     ORDER BY last_message_epoch_ms DESC, file_name ASC",
                    [&owner_key],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                    [
                        "Prepare get_character_chats",
                        "Query get_character_chats",
                        "Read character chat row",
                    ],
                )?;

                let mut result = Vec::with_capacity(rows.len());
                for (stem, byte_size, message_count, last_message_full, last_message_epoch_ms) in
                    rows
                {
                    let file_name = if stem.ends_with(".jsonl") {
                        stem
                    } else {
                        format!("{stem}.jsonl")
                    };
                    if simple {
                        result.push(CharacterChat {
                            file_name,
                            file_size: String::new(),
                            chat_items: 0,
                            last_message: String::new(),
                            last_message_date: 0,
                        });
                    } else {
                        result.push(CharacterChat {
                            file_name,
                            file_size: format!("{:.2}kb", byte_size.max(0) as f64 / 1024.0),
                            chat_items: message_count.max(0) as usize,
                            last_message: if last_message_full.is_empty() {
                                "[The chat is empty]".to_string()
                            } else {
                                last_message_full
                            },
                            last_message_date: last_message_epoch_ms,
                        });
                    }
                }
                Ok(result)
            })
            .await
    }

    async fn clear_cache(&self) -> Result<(), DomainError> {
        self.hot_cache.lock().await.clear();
        Ok(())
    }
}

#[cfg(test)]
mod quarantine_concurrency_tests {
    use super::*;
    use serde_json::json;
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_domain::models::script::{ScriptRecord, ScriptScopeKind};
    use tt_ports::repositories::script_repository::ScriptRepository;

    struct NoopAvatarProcessor;

    #[async_trait]
    impl AvatarImageProcessor for NoopAvatarProcessor {
        async fn process(
            &self,
            bytes: Vec<u8>,
            _crop: Option<ImageCrop>,
        ) -> Result<Vec<u8>, DomainError> {
            Ok(bytes)
        }
    }

    /// R9-13 (P1-R8-08): While an in-flight replace holds the per-stem mutex after persisting
    /// the pre-disk quarantine marker and BEFORE writing the new PNG, a concurrent `find_by_name`
    /// MUST block on the stem mutex and MUST NOT observe `disk_sha == prev_sha` and clear the
    /// marker early. Once the replacement PNG lands and crashes before SQLite commit, the waiting
    /// reader wakes up, detects `disk_sha != prev_sha`, updates the character row, wipes prior
    /// script approvals + seed state, and clears the marker atomically.
    #[tokio::test]
    async fn concurrent_read_does_not_clear_active_replace_quarantine_marker() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = Arc::new(SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        ));
        let script_repo = SqliteScriptRepository::new(Arc::clone(&lib));

        let card_old = json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": "HeroOld",
            "description": "old",
            "data": { "name": "HeroOld", "description": "old" }
        })
        .to_string();
        let card_new = json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": "HeroNew",
            "description": "new",
            "data": { "name": "HeroNew", "description": "new" }
        })
        .to_string();

        repo.create_with_avatar("HeroConc", &card_old, None, None)
            .await
            .expect("create initial character");
        let script = script_repo
            .upsert(
                serde_json::from_value::<ScriptRecord>(json!({
                    "id": "conc-s1",
                    "scopeKind": "character",
                    "ownerId": "HeroConc",
                    "name": "Trusted",
                    "enabled": true,
                    "content": "console.log('old');",
                    "updatedAtMs": 1_000
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        script_repo
            .approve(&script.key().unwrap(), &script.content_sha256)
            .await
            .unwrap();

        let png_path = chars_dir.join("HeroConc.png");
        let old_bytes = std::fs::read(&png_path).unwrap();
        let old_sha = sha256_hex(&old_bytes);
        let new_bytes = write_character_data_to_png(PLACEHOLDER_AVATAR_PNG, &card_new).unwrap();
        let marker_key = character_replace_quarantine_key("HeroConc");

        // Task A: acquires stem lock and persists pre-disk quarantine marker (old PNG still on disk).
        let replace_guard = repo.lock_stem("HeroConc").await;
        lib.write_async({
            let k = marker_key.clone();
            let v = old_sha.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)",
                    params![k, v],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();

        // Task B: concurrent reader starts BEFORE Task A writes the new PNG.
        let repo_reader = Arc::clone(&repo);
        let reader_handle = tokio::spawn(async move { repo_reader.find_by_name("HeroConc").await });

        // Yield across multiple scheduling turns: reader MUST remain blocked on stem lock and
        // marker MUST remain intact!
        for _ in 0..16 {
            tokio::task::yield_now().await;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            !reader_handle.is_finished(),
            "concurrent reader MUST wait for active replace stem lock instead of racing pre-disk marker"
        );
        let marker_still_present: Option<String> = lib
            .read_async({
                let k = marker_key.clone();
                move |conn| {
                    query_optional(
                        conn,
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        [&k],
                        |r| r.get(0),
                        "Check marker still present during active replace",
                    )
                }
            })
            .await
            .unwrap();
        assert_eq!(
            marker_still_present.as_deref(),
            Some(old_sha.as_str()),
            "pre-disk quarantine marker MUST NOT be cleared by concurrent read before new PNG lands"
        );

        // Task A writes the new PNG to disk, then simulates crash before SQLite commit by dropping guard.
        std::fs::write(&png_path, &new_bytes).unwrap();
        drop(replace_guard);

        // Task B wakes up, detects disk_sha != old_sha, recovers to HeroNew, wipes old approvals, clears marker!
        let recovered = reader_handle
            .await
            .expect("reader task join")
            .expect("reader recovers replaced card");
        assert_eq!(recovered.name, "HeroNew");
        let scripts_after = script_repo
            .list_by_scope(ScriptScopeKind::Character, "HeroConc")
            .await
            .unwrap();
        assert!(
            scripts_after.is_empty(),
            "crash recovery after concurrent read wakeup MUST wipe prior scripts and approvals"
        );
        let marker_after: Option<String> = lib
            .read_async({
                let k = marker_key.clone();
                move |conn| {
                    query_optional(
                        conn,
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        [&k],
                        |r| r.get(0),
                        "Check marker cleared after recovery",
                    )
                }
            })
            .await
            .unwrap();
        assert_eq!(marker_after, None);
    }

    /// R10-10 (P2-R9-03): Concurrent `find_all` MUST NOT pre-insert a character row into SQLite
    /// for a target PNG that an in-flight `rename` has staged on disk under its per-stem lock
    /// (which would cause `rename` to hit false Conflict and leave an orphaned DB row after rollback).
    #[tokio::test]
    async fn find_all_does_not_upsert_in_flight_rename_target_or_stale_row() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = Arc::new(SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        ));

        let card_target = json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": "TargetStaged",
            "description": "staged rename target",
            "data": { "name": "TargetStaged", "description": "staged rename target" }
        })
        .to_string();
        let target_png = chars_dir.join("TargetStaged.png");
        let target_bytes =
            write_character_data_to_png(PLACEHOLDER_AVATAR_PNG, &card_target).unwrap();

        // Simulate in-flight `rename`: holds `lock_stem("TargetStaged")` and has published the
        // target PNG to disk BEFORE entering the SQLite rename transaction.
        let rename_target_guard = repo.lock_stem("TargetStaged").await;
        std::fs::write(&target_png, &target_bytes).unwrap();

        // Concurrent `find_all` sees the disk file, but MUST skip DB upsert while the stem lock
        // is held so it never collides with `rename` or leaks a zombie DB row on rollback!
        let _listed = repo.find_all(false).await.expect("find_all succeeds");
        let row_count_during_rename: i64 = lib
            .read_async(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM characters WHERE avatar = 'TargetStaged.png'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("Check characters during in-flight rename", e))
            })
            .await
            .unwrap();
        assert_eq!(
            row_count_during_rename, 0,
            "find_all MUST NOT pre-insert DB row for a target stem locked by in-flight rename"
        );

        // Simulate rename rollback removing staged PNG and releasing lock -> still 0 zombie rows!
        std::fs::remove_file(&target_png).unwrap();
        drop(rename_target_guard);
        let row_count_after_rollback: i64 = lib
            .read_async(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM characters WHERE avatar = 'TargetStaged.png'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("Check characters after rename rollback", e))
            })
            .await
            .unwrap();
        assert_eq!(row_count_after_rollback, 0);

        // Part 2: Stale DB row (no PNG on disk) MUST NOT be pruned while its stem lock is held
        // (e.g., during delete staging), and MUST be pruned once unlocked and disk absence holds!
        let stale_card = json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": "StaleLocked",
            "description": "stale row test",
            "data": { "name": "StaleLocked", "description": "stale row test" }
        })
        .to_string();
        repo.create_with_avatar("StaleLocked", &stale_card, None, None)
            .await
            .unwrap();
        let stale_png = chars_dir.join("StaleLocked.png");
        let stale_guard = repo.lock_stem("StaleLocked").await;
        std::fs::remove_file(&stale_png).unwrap();
        let _ = repo.find_all(false).await.unwrap();
        let stale_count_while_locked: i64 = lib
            .read_async(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM characters WHERE avatar = 'StaleLocked.png'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("Check stale row while locked", e))
            })
            .await
            .unwrap();
        assert_eq!(
            stale_count_while_locked, 1,
            "find_all MUST NOT prune a stale row whose stem is actively locked"
        );
        drop(stale_guard);
        let _ = repo.find_all(false).await.unwrap();
        let stale_count_after_unlock: i64 = lib
            .read_async(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM characters WHERE avatar = 'StaleLocked.png'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("Check stale row after unlock", e))
            })
            .await
            .unwrap();
        assert_eq!(
            stale_count_after_unlock, 0,
            "find_all MUST prune stale row once unlocked and PNG remains absent"
        );
    }

    /// R11-10 (P2-R10-03): When `DupHero_1.png` does not exist on disk but SQLite still holds
    /// ownership state for `DupHero_1` (e.g., orphaned script approval or quarantine marker),
    /// `duplicate("DupHero")` MUST advance suffix past `DupHero_1` and allocate `DupHero_2.png`!
    #[tokio::test]
    async fn duplicate_skips_db_occupied_stem_and_allocates_next_suffix() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        let script_repo = SqliteScriptRepository::new(Arc::clone(&lib));

        let card = json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": "DupHero",
            "description": "original",
            "data": { "name": "DupHero", "description": "original" }
        })
        .to_string();
        repo.create_with_avatar("DupHero", &card, None, None)
            .await
            .unwrap();

        // Occupy `DupHero_1` ONLY in SQLite (`scripts` table — NO `DupHero_1.png` on disk!).
        script_repo
            .upsert(
                serde_json::from_value::<ScriptRecord>(json!({
                    "id": "orphan-dup1",
                    "scopeKind": "character",
                    "ownerId": "DupHero_1",
                    "name": "Orphan",
                    "enabled": true,
                    "content": "console.log('orphan');",
                    "updatedAtMs": 1_000
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(!chars_dir.join("DupHero_1.png").exists());

        let duplicated = repo
            .duplicate("DupHero")
            .await
            .expect("duplicate MUST skip DB-occupied DupHero_1 and allocate DupHero_2");
        assert_eq!(duplicated.avatar, "DupHero_2.png");
        assert!(chars_dir.join("DupHero_2.png").exists());
        assert!(!chars_dir.join("DupHero_1.png").exists());
    }

    /// R12-09 (Item G): Preserved filenames with leading/trailing whitespace MUST be rejected,
    /// `is_stem_occupied_in_db` normalizes character script owners identically to
    /// `SqliteScriptRepository`, AND seed-only orphaned ownership (`script_scope_seed_state` with
    /// 0 `characters`, 0 `scripts`, and 0 quarantine markers) MUST still block reuse!
    #[tokio::test]
    async fn preserved_import_rejects_unnormalized_whitespace_stem_and_seed_only_owner() {
        assert!(matches!(
            normalize_preserved_file_stem(" Alice.png"),
            Err(DomainError::InvalidData(_))
        ));
        assert!(matches!(
            normalize_preserved_file_stem("Alice .png"),
            Err(DomainError::InvalidData(_))
        ));

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir.clone(),
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );

        // Insert ONLY a `script_scope_seed_state` row for `SeedOnlyR12` (no PNG, no `characters`,
        // no `scripts`, no quarantine marker).
        lib.write_async(|conn| {
            conn.execute(
                "INSERT INTO script_scope_seed_state (scope_kind, owner_id, seeded_at_ms)
                 VALUES ('character', 'SeedOnlyR12', 1000)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        // Both exact stem and whitespace variant MUST see the stem as occupied via canonical owner!
        assert!(repo.is_stem_occupied_in_db("SeedOnlyR12").await.unwrap());
        assert!(repo.is_stem_occupied_in_db(" SeedOnlyR12 ").await.unwrap());

        let import_json = temp.path().join("seed_only_import.json");
        std::fs::write(
            &import_json,
            json!({
                "spec": "chara_card_v2",
                "spec_version": "2.0",
                "name": "SeedOnlyR12",
                "description": "new card",
                "data": { "name": "SeedOnlyR12", "description": "new card" }
            })
            .to_string(),
        )
        .unwrap();

        // Preserved filename with whitespace -> InvalidData
        let ws_err = repo
            .import_character(&import_json, Some(" SeedOnlyR12.png".to_string()))
            .await
            .expect_err("leading whitespace preserved filename MUST be rejected");
        assert!(matches!(ws_err, DomainError::InvalidData(_)));

        // Preserved filename matching seed-only orphaned owner -> Conflict
        let seed_err = repo
            .import_character(&import_json, Some("SeedOnlyR12.png".to_string()))
            .await
            .expect_err("seed-only orphaned owner MUST reject preserved reuse with Conflict");
        assert!(matches!(seed_err, DomainError::Conflict(_)));

        // Auto-allocated import MUST skip seed-only owner and allocate a fresh stem!
        let auto_imported = repo
            .import_character(&import_json, None)
            .await
            .expect("auto import skips seed-only owner cleanly");
        assert_ne!(auto_imported.avatar, "SeedOnlyR12.png");
    }

    /// R12-10 (Item J): `duplicate` MUST return `DomainError::InvalidData` instead of panicking
    /// or wrapping around when a character stem ends in `_{usize::MAX}`!
    #[tokio::test]
    async fn duplicate_rejects_usize_max_suffix_overflow_without_panic() {
        let max_stem = format!("Alice_{}", usize::MAX);
        let parsed_err = SqliteCharacterRepository::duplicate_stem_base_and_start(&max_stem)
            .expect_err("usize::MAX suffix MUST return DomainError::InvalidData");
        assert!(matches!(parsed_err, DomainError::InvalidData(_)));

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = Arc::new(SqliteLibrary::open(temp.path()).expect("open sqlite"));
        let chars_dir = temp.path().join("default-user").join("characters");
        let default_avatar = temp.path().join("default_avatar.png");
        std::fs::create_dir_all(&chars_dir).unwrap();
        std::fs::write(&default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

        let repo = SqliteCharacterRepository::new(
            Arc::clone(&lib),
            chars_dir,
            default_avatar,
            Arc::new(NoopAvatarProcessor),
        );
        let dup_err = repo
            .duplicate(&max_stem)
            .await
            .expect_err("duplicate on usize::MAX suffix MUST return InvalidData without panic");
        assert!(matches!(dup_err, DomainError::InvalidData(_)));
    }
}
