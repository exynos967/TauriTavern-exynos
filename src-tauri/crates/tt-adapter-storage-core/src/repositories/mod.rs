pub mod chat_state;
use async_trait::async_trait;
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;

mod file_asset_repository;
mod file_grant_repository;
mod file_launch_record_repository;
mod settings_fields;
mod sqlite_chat_repository;
mod sqlite_config_repositories;
mod sqlite_preset_repository;
mod sqlite_script_repository;
mod sqlite_settings_repository;

pub use file_asset_repository::FileAssetRepository;
pub use file_grant_repository::FileGrantRepository;
pub use file_launch_record_repository::FileLaunchRecordRepository;
pub use settings_fields::validate_user_settings_blocking;
pub use sqlite_chat_repository::SqliteChatRepository;
pub use sqlite_config_repositories::{
    SqliteExtensionStoreRepository, SqliteGroupRepository, SqliteLlmConnectionRepository,
    SqliteMcpServerRepository, SqlitePromptCacheRepository, SqliteQuickReplyRepository,
    SqliteSecretRepository, SqliteThemeRepository,
};
pub use sqlite_preset_repository::{
    ALL_PRESET_TYPES, DefaultPresetAssetReader, SqlitePresetRepository, preset_type_db_key,
    validate_preset_name,
};
pub use sqlite_script_repository::SqliteScriptRepository;
pub use sqlite_settings_repository::{
    SqliteSettingsRepository, list_sorted_world_names, load_native_settings_from_sqlite,
    load_tauritavern_settings_for_data_root, load_tauritavern_settings_for_data_root_with_progress,
};

struct VecByteReader {
    data: Vec<u8>,
    offset: usize,
}

impl VecByteReader {
    fn new(data: Vec<u8>) -> Self {
        Self { data, offset: 0 }
    }
}

#[async_trait]
impl ByteReader for VecByteReader {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError> {
        if self.offset >= self.data.len() || max_bytes == 0 {
            return Ok(Vec::new());
        }
        let end = (self.offset + max_bytes).min(self.data.len());
        let chunk = self.data[self.offset..end].to_vec();
        self.offset = end;
        Ok(chunk)
    }
}

fn validate_store_identifier<'a>(
    raw: &'a str,
    scope: &str,
    label: &str,
) -> Result<&'a str, DomainError> {
    let value = raw.trim();
    if value.is_empty()
        || value.starts_with('.')
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(DomainError::InvalidData(format!(
            "Invalid {scope} store {label}: use [A-Za-z0-9_.-], without a leading dot"
        )));
    }
    Ok(value)
}
