use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::fs;
use tokio::sync::Mutex;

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
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, OptionalExtension, params};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error, now_epoch_ms};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::character::Character;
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

struct CharacterDbRow {
    avatar: String,
    name: String,
    chat_stem: Option<String>,
    shallow_json: String,
    full_card_json: String,
    png_size: i64,
    png_mtime_ms: i64,
    png_ctime_ms: i64,
}

struct DiskPngStat {
    stem: String,
    avatar: String,
    path: PathBuf,
    png_size: i64,
    png_mtime_ms: i64,
    png_ctime_ms: i64,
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
    characters_dir: PathBuf,
    default_avatar_path: PathBuf,
    avatar_images: Arc<dyn AvatarImageProcessor>,
    hot_cache: Arc<Mutex<CharacterHotCache>>,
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
            characters_dir,
            default_avatar_path,
            avatar_images,
            hot_cache: Arc::new(Mutex::new(CharacterHotCache::new(
                DEFAULT_HOT_CACHE_MAX_ENTRIES,
                DEFAULT_HOT_CACHE_MAX_BYTES,
            ))),
        }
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

    fn get_character_path(&self, stem: &str) -> PathBuf {
        self.characters_dir.join(format!("{stem}.png"))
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

    fn upsert_row_in_conn(conn: &Connection, row: &CharacterDbRow) -> Result<(), DomainError> {
        let now = now_epoch_ms();
        conn.execute(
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
        )
        .map_err(|e| map_sqlite_error("Upsert character row", e))?;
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
        let mut stmt = conn
            .prepare_cached(
                "SELECT owner_key, COALESCE(SUM(byte_size), 0), COALESCE(MAX(last_message_epoch_ms), 0)
                 FROM chats
                 WHERE kind = 'character'
                 GROUP BY owner_key",
            )
            .map_err(|e| map_sqlite_error("Prepare all character chat stats", e))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, i64>(1)?.max(0) as u64, r.get::<_, i64>(2)?),
                ))
            })
            .map_err(|e| map_sqlite_error("Query all character chat stats", e))?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row.map_err(|e| map_sqlite_error("Read character chat stat row", e))?;
            map.insert(k, v);
        }
        Ok(map)
    }

    async fn upsert_character_after_disk_write(
        &self,
        stem: &str,
        mut character: Character,
        card_json: String,
    ) -> Result<Character, DomainError> {
        let avatar = format!("{stem}.png");
        let path = self.get_character_path(stem);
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

        self.library
            .write_async(move |conn| Self::upsert_row_in_conn(conn, &db_row))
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

    fn ensure_unique_file_stem(&self, base: &str) -> String {
        let mut candidate = base.to_string();
        let mut suffix = 1usize;
        while self.get_character_path(&candidate).exists() {
            candidate = format!("{base}{suffix}");
            suffix += 1;
        }
        candidate
    }

    fn next_duplicate_file_stem(&self, source_file_stem: &str) -> Result<String, DomainError> {
        let source_file_stem = normalize_character_file_stem(source_file_stem)?;
        let (base, mut suffix) = if let Some((base, suffix)) = source_file_stem.rsplit_once('_') {
            if !base.is_empty() {
                match suffix.parse::<usize>() {
                    Ok(value) => (base.to_string(), value + 1),
                    Err(_) => (source_file_stem.clone(), 1),
                }
            } else {
                (source_file_stem.clone(), 1)
            }
        } else {
            (source_file_stem.clone(), 1)
        };

        loop {
            let candidate = format!("{base}_{suffix}");
            if !self.get_character_path(&candidate).exists() {
                return Ok(candidate);
            }
            suffix += 1;
        }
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
                    let mut stmt = conn
                        .prepare(sql)
                        .map_err(|e| map_sqlite_error("Prepare occupied owners query", e))?;
                    let rows = stmt
                        .query_map([], |r| r.get::<_, String>(0))
                        .map_err(|e| map_sqlite_error("Query occupied owners", e))?;
                    for row in rows {
                        set.insert(row.map_err(|e| map_sqlite_error("Read occupied owner", e))?);
                    }
                }
                Ok(set)
            })
            .await?;

        let mut candidate = base.clone();
        let mut suffix = 1usize;
        while self.get_character_path(&candidate).exists()
            || occupied_owners.contains(&Self::owner_key(&candidate))
        {
            candidate = format!("{base}{suffix}");
            suffix += 1;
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

        let file_stem = match mode {
            CharacterImportMode::New { preserve_file_name } => match preserve_file_name {
                Some(raw) => normalize_preserved_file_stem(raw)?,
                None => {
                    let base = resolve_import_base_stem(&character, file_path)?;
                    self.ensure_unique_file_stem(&base)
                }
            },
            CharacterImportMode::Replace { file_stem, .. } => file_stem.to_owned(),
        };

        prepare_imported_character_for_storage(&mut character, &file_stem);
        prepare_imported_card(&mut card, &character, mode)?;

        let final_card_json = card.to_string();
        let image_data = write_character_data_to_png(&base_image_data, &final_card_json)?;
        let decoded = decode_character_png(&image_data)?;
        let target_path = self.get_character_path(&file_stem);
        self.hot_cache.lock().await.remove(&file_stem);
        Self::replace_character_png_file(&target_path, &image_data).await?;

        self.upsert_character_after_disk_write(&file_stem, decoded, final_card_json)
            .await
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
        let path = self.get_character_path(name);
        let avatar = format!("{name}.png");
        let (png_size, png_mtime_ms, png_ctime_ms) = match Self::stat_png(&path).await {
            Ok(stat) => stat,
            Err(DomainError::NotFound(_)) => {
                self.hot_cache.lock().await.remove(name);
                let avatar_del = avatar.clone();
                let _ = self
                    .library
                    .write_async(move |conn| {
                        conn.execute("DELETE FROM characters WHERE avatar = ?1", [&avatar_del])
                            .map_err(|e| map_sqlite_error("Prune missing character", e))?;
                        Ok(())
                    })
                    .await;
                return Err(DomainError::NotFound(format!(
                    "Character not found: {name}"
                )));
            }
            Err(error) => return Err(error),
        };

        let owner_key = Self::owner_key(name);
        let avatar_q = avatar.clone();
        let (db_hit, (chat_size, date_last_chat)) = self
            .library
            .read_async(move |conn| {
                let row: Option<(String, i64, i64)> = conn
                    .query_row(
                        "SELECT full_card_json, png_size, png_mtime_ms FROM characters WHERE avatar = ?1",
                        [&avatar_q],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load character row", e))?;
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
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| map_sqlite_error("Prepare list characters", e))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            (
                                r.get::<_, String>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, i64>(3)?,
                            ),
                        ))
                    })
                    .map_err(|e| map_sqlite_error("Query list characters", e))?;
                let mut map = HashMap::new();
                for row in rows {
                    let (avatar, tuple) =
                        row.map_err(|e| map_sqlite_error("Read character row", e))?;
                    map.insert(avatar, tuple);
                }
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
                        upserts.push(db_row);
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

        if !stale_avatars.is_empty() || !upserts.is_empty() {
            let _ = self
                .library
                .tx_async(move |tx| {
                    for avatar in stale_avatars {
                        tx.execute("DELETE FROM characters WHERE avatar = ?1", [&avatar])
                            .map_err(|e| map_sqlite_error("Prune deleted character row", e))?;
                    }
                    for row in upserts {
                        Self::upsert_row_in_conn(tx, &row)?;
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
        let file_path = self.get_character_path(name);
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
        let sql_result = self
            .library
            .tx_async(move |tx| {
                tx.execute("DELETE FROM characters WHERE avatar = ?1", [&avatar])
                    .map_err(|e| map_sqlite_error("Delete character row", e))?;
                if delete_chats {
                    tx.execute(
                        "DELETE FROM chats WHERE kind = 'character' AND owner_key = ?1",
                        [&owner_key],
                    )
                    .map_err(|e| map_sqlite_error("Delete character chats", e))?;
                    tx.execute(
                        "DELETE FROM chat_store_kv WHERE scope_kind = 'character' AND owner_key = ?1",
                        [&owner_key],
                    )
                    .map_err(|e| map_sqlite_error("Delete character chat_store_kv", e))?;
                }
                Ok(())
            })
            .await;

        if let Err(error) = sql_result {
            let _ = fs::rename(&staged_path, &file_path).await;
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
        let file_path = self.get_character_path(name);
        if !file_path.exists() {
            return Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )));
        }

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

    async fn rename(&self, old_name: &str, new_name: &str) -> Result<Character, DomainError> {
        self.ensure_directory_exists().await?;

        let old_path = self.get_character_path(old_name);
        if !old_path.exists() {
            return Err(DomainError::NotFound(format!(
                "Character not found: {old_name}"
            )));
        }

        let new_name = new_name.trim();
        let target_file_stem = self.resolve_renamed_file_stem_safe(new_name).await?;
        let new_path = self.get_character_path(&target_file_stem);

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

        let sql_result = self
            .library
            .tx_async(move |tx| {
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
                        return Err(DomainError::InvalidData(format!(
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
            && let Err(remove_err) = fs::remove_file(&old_path).await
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

    async fn duplicate(&self, name: &str) -> Result<Character, DomainError> {
        self.ensure_directory_exists().await?;

        let source_file_stem = normalize_character_file_stem(name)?;
        let source_path = self.get_character_path(&source_file_stem);
        if !source_path.exists() {
            return Err(DomainError::NotFound(format!(
                "Character not found: {source_file_stem}"
            )));
        }

        let target_file_stem = self.next_duplicate_file_stem(&source_file_stem)?;
        let target_path = self.get_character_path(&target_file_stem);
        let card_json = read_character_data_from_png_file(&source_path).await?;
        let decoded = decode_character(card_json.clone())?;

        fs::copy(&source_path, &target_path).await.map_err(|e| {
            DomainError::InternalError(format!("Failed to duplicate character file: {e}"))
        })?;

        self.upsert_character_after_disk_write(&target_file_stem, decoded, card_json)
            .await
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
        if !self.get_character_path(name).exists() {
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
        let path = self.get_character_path(name);
        let (png_size, png_mtime_ms, _) = match Self::stat_png(&path).await {
            Ok(stat) => stat,
            Err(DomainError::NotFound(_)) => {
                return Err(DomainError::NotFound(format!(
                    "Character not found: {name}"
                )));
            }
            Err(e) => return Err(e),
        };
        let avatar = format!("{name}.png");
        let cached: Option<String> = self
            .library
            .read_async(move |conn| {
                conn.query_row(
                    "SELECT full_card_json FROM characters
                     WHERE avatar = ?1 AND png_size = ?2 AND png_mtime_ms = ?3",
                    params![avatar, png_size, png_mtime_ms],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| map_sqlite_error("Read cached character card json", e))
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
        let file_path = self.get_character_path(name);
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
        let file_stem = self.ensure_unique_file_stem(&base);
        let file_path = self.get_character_path(&file_stem);
        Self::replace_character_png_file(&file_path, &image_data).await?;

        let character = self
            .upsert_character_after_disk_write(&file_stem, decoded, character_card_json.to_owned())
            .await?;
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
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT file_name, byte_size, message_count, last_message_full, last_message_epoch_ms
                         FROM chats
                         WHERE kind = 'character' AND owner_key = ?1
                         ORDER BY last_message_epoch_ms DESC, file_name ASC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare get_character_chats", e))?;
                let rows = stmt
                    .query_map([&owner_key], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    })
                    .map_err(|e| map_sqlite_error("Query get_character_chats", e))?;

                let mut result = Vec::new();
                for row in rows {
                    let (stem, byte_size, message_count, last_message_full, last_message_epoch_ms) =
                        row.map_err(|e| map_sqlite_error("Read character chat row", e))?;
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
