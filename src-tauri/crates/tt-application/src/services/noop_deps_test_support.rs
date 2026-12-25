use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::watch;
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::world_info::WorldInfoListItem;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::Character;
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_domain::models::chat_state::ChatStateVersion;
use tt_domain::models::llm_connection::{
    LlmConnectionDefinition, LlmConnectionId, LlmConnectionSummary,
};
use tt_domain::models::persona::Personas;
use tt_domain::models::preset::PresetType;
use tt_domain::models::secret::Secrets;
use tt_domain::models::settings::revision::{
    GlobalVariablesUpdate, SettingsRevisionTransition, UserSettingsRevision,
};
use tt_domain::models::settings::{ChatBackupSettings, SettingsSnapshot, TauriTavernSettings};
use tt_domain::models::world_info::{WorldBookMeta, WorldEntry, WorldEntryL1Source};
use tt_ports::avatar_images::ImageCrop;
use tt_ports::byte_reader::ByteReader;
use tt_ports::prompt_template::{
    PromptTemplateEvalOutput, PromptTemplateEvalRequest, PromptTemplateEvaluator,
    PromptTemplateHost,
};
use tt_ports::repositories::character_repository::{
    CharacterChat, CharacterCreateResult, CharacterRepository,
};
use tt_ports::repositories::chat_repository::{
    CharacterChatIdentity, ChatBackupCatalogEntry, ChatMessageSearchHit, ChatMessageSearchQuery,
    ChatMessagesReadResult, ChatPayloadChunk, ChatPayloadCursor, ChatPayloadTail, ChatRepository,
    ChatSearchResult, FindLastMessageQuery, LocatedChatMessage, PinnedCharacterChat,
    PinnedGroupChat,
};
use tt_ports::repositories::chat_state_repository::{
    AtomicOutputSideEffectCommit, AtomicOutputSideEffectOutcome, ChatStateBinding,
    ChatStateCommitOutcome, ChatStateRepository, OutputSideEffectRecord,
};
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::llm_connection_repository::LlmConnectionRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::settings_repository::{
    PresetsSettingsSnapshot, SettingsAggregateSignature, SettingsCommitResult, SettingsRepository,
    StoredUserSettings,
};
use tt_ports::repositories::tokenizer_repository::{Estimated, TokenizerRepository};
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch, RemoteEmbeddingCatalog,
    RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch, VectorRecord, VectorRepository,
    VectorScope,
};
use tt_ports::repositories::world_info_repository::{
    WorldBookReplaceMode, WorldEdge, WorldEntryFtsHit, WorldInfoRepository,
};

pub(crate) struct NoopDeps;

#[async_trait]
impl ChatStateRepository for NoopDeps {
    async fn get_state(&self, _: &str, _: &str) -> Result<Option<ChatStateVersion>, DomainError> {
        unimplemented!()
    }
    async fn list_states(&self, _: &str) -> Result<Vec<ChatStateVersion>, DomainError> {
        unimplemented!()
    }
    async fn commit_state_and_globals(
        &self,
        _: Option<ChatStateVersion>,
        _: Option<ChatStateBinding>,
        _: Option<GlobalVariablesUpdate>,
    ) -> Result<ChatStateCommitOutcome, DomainError> {
        unimplemented!()
    }
    async fn get_output_side_effect_record(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<OutputSideEffectRecord>, DomainError> {
        unimplemented!()
    }
    async fn update_output_side_effect_pending_aux(
        &self,
        _: &str,
        _: &str,
        _: Option<String>,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn commit_output_side_effect_atomic(
        &self,
        _: AtomicOutputSideEffectCommit,
    ) -> Result<AtomicOutputSideEffectOutcome, DomainError> {
        unimplemented!()
    }
    async fn copy_states(
        &self,
        _: &str,
        _: &str,
        _: Option<&BTreeSet<String>>,
    ) -> Result<usize, DomainError> {
        unimplemented!()
    }
    async fn prune_unreachable_states(
        &self,
        _: &str,
        _: &BTreeSet<String>,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn prune_unreachable_states_for_chat(
        &self,
        _: &AgentChatRef,
        _: &str,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn delete_workspace_states(&self, _: &str) -> Result<usize, DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl WorldInfoRepository for NoopDeps {
    async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
        unimplemented!()
    }
    async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
        unimplemented!()
    }
    async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
        unimplemented!()
    }
    async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn import_world_info(
        &self,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
        unimplemented!()
    }
    async fn get_world_book_meta(&self, _: &str) -> Result<Option<WorldBookMeta>, DomainError> {
        unimplemented!()
    }
    async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
        unimplemented!()
    }
    async fn search_entries_fts(
        &self,
        _: &str,
        _: Option<&[String]>,
        _: bool,
        _: usize,
    ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
        unimplemented!()
    }
    async fn export_world_info_png(
        &self,
        _: &str,
        _: Option<&[u8]>,
    ) -> Result<Vec<u8>, DomainError> {
        unimplemented!()
    }
    async fn delete_world_info(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn list_entries(&self, _: &str) -> Result<Vec<WorldEntry>, DomainError> {
        unimplemented!()
    }
    async fn list_entries_for_books(&self, _: &[String]) -> Result<Vec<WorldEntry>, DomainError> {
        unimplemented!()
    }
    async fn get_entry(&self, _: &str, _: i64) -> Result<Option<WorldEntry>, DomainError> {
        unimplemented!()
    }
    async fn upsert_entry(&self, _: &str, _: WorldEntry) -> Result<WorldEntry, DomainError> {
        unimplemented!()
    }
    async fn upsert_entries_batch(
        &self,
        _: &str,
        _: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        unimplemented!()
    }
    async fn replace_book_entries(
        &self,
        _: &str,
        _: Vec<WorldEntry>,
        _: WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        unimplemented!()
    }
    async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
        unimplemented!()
    }
    async fn update_entry_l1(
        &self,
        _: &str,
        _: i64,
        _: String,
        _: WorldEntryL1Source,
        _: String,
    ) -> Result<WorldEntry, DomainError> {
        unimplemented!()
    }
    async fn replace_book_edges(&self, _: &str, _: Vec<WorldEdge>) -> Result<usize, DomainError> {
        unimplemented!()
    }
    async fn list_book_edges(&self, _: &str) -> Result<Vec<WorldEdge>, DomainError> {
        unimplemented!()
    }
    async fn list_edges_for_entries(
        &self,
        _: &[(String, i64)],
        _: &[String],
        _: usize,
    ) -> Result<Vec<WorldEdge>, DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl VectorRepository for NoopDeps {
    async fn list_hashes(&self, _: &VectorScope) -> Result<Vec<i64>, DomainError> {
        unimplemented!()
    }
    async fn upsert(&self, _: &VectorScope, _: Vec<VectorRecord>) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn delete_hashes(&self, _: &VectorScope, _: &[i64]) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn query(
        &self,
        _: &VectorScope,
        _: Vec<f32>,
        _: usize,
    ) -> Result<Vec<VectorMatch>, DomainError> {
        unimplemented!()
    }
    async fn purge_collection(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn purge_all(&self) -> Result<(), DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl RemoteEmbeddingRepository for NoopDeps {
    async fn embed(&self, _: RemoteEmbeddingRequest) -> Result<RemoteEmbeddingBatch, DomainError> {
        unimplemented!()
    }
    async fn list_models(&self, _: RemoteEmbeddingCatalog) -> Result<Vec<Value>, DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl LocalEmbeddingRepository for NoopDeps {
    async fn embed(&self, _: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl SecretRepository for NoopDeps {
    async fn save(&self, _: &Secrets) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn load(&self) -> Result<Secrets, DomainError> {
        unimplemented!()
    }
    async fn write_secret(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn read_secret(&self, _: &str, _: Option<&str>) -> Result<Option<String>, DomainError> {
        unimplemented!()
    }
    async fn delete_secret(&self, _: &str, _: Option<&str>) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rotate_secret(&self, _: &str, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rename_secret(&self, _: &str, _: &str, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl TokenizerRepository for NoopDeps {
    async fn ensure_model_ready(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    fn encode(&self, _: &str, _: &str) -> Result<Vec<u32>, DomainError> {
        unimplemented!()
    }
    fn decode(&self, _: &str, _: &[u32]) -> Result<String, DomainError> {
        unimplemented!()
    }
    fn estimate_messages(
        &self,
        _: &str,
        _: &[&[Value]],
    ) -> Result<Estimated<Vec<usize>>, DomainError> {
        unimplemented!()
    }
    fn estimate_text(&self, _: &str, _: &str) -> Result<Estimated<usize>, DomainError> {
        unimplemented!()
    }
    fn estimate_text_prefixes(
        &self,
        _: &str,
        _: &str,
        _: &[String],
        _: Option<usize>,
    ) -> Result<Estimated<Vec<usize>>, DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl ChatRepository for NoopDeps {
    async fn save(&self, _: &Chat) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn get_chat(&self, _: &str, _: &str) -> Result<Chat, DomainError> {
        unimplemented!()
    }
    async fn delete_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rename_chat(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn add_message(&self, _: &str, _: &str, _: ChatMessage) -> Result<Chat, DomainError> {
        unimplemented!()
    }
    async fn search_chats(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn list_chat_summaries(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn list_recent_chat_summaries(
        &self,
        _: Option<&str>,
        _: bool,
        _: usize,
        _: &[PinnedCharacterChat],
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn backup_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn backup_chat_automatic(&self, _: &str, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn list_chat_backup_catalog(&self) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
        unimplemented!()
    }
    async fn open_chat_backup_download(&self, _: &str) -> Result<Box<dyn ByteReader>, DomainError> {
        unimplemented!()
    }
    async fn restore_character_chat_backup(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn delete_chat_backup(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn get_chat_payload(&self, _: &str, _: &str) -> Result<Vec<Value>, DomainError> {
        unimplemented!()
    }
    async fn get_chat_payload_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
        unimplemented!()
    }
    async fn get_chat_payload_tail_lines(
        &self,
        _: &str,
        _: &str,
        _: usize,
    ) -> Result<ChatPayloadTail, DomainError> {
        unimplemented!()
    }
    async fn get_chat_payload_before_lines(
        &self,
        _: &str,
        _: &str,
        _: ChatPayloadCursor,
        _: usize,
    ) -> Result<ChatPayloadChunk, DomainError> {
        unimplemented!()
    }
    async fn import_chat_payload(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &Path,
        _: &str,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_summary(
        &self,
        _: &str,
        _: &str,
        _: bool,
    ) -> Result<ChatSearchResult, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_metadata(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_integrity(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<String>, DomainError> {
        unimplemented!()
    }
    async fn list_character_chat_identities(
        &self,
        _: &str,
    ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
        unimplemented!()
    }
    async fn has_character_chat_with_integrity(
        &self,
        _: &str,
        _: &str,
    ) -> Result<bool, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
        unimplemented!()
    }
    async fn set_character_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn update_character_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rename_character_chat_store_key(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn delete_character_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn list_character_chat_store_keys(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn find_last_character_chat_message(
        &self,
        _: &str,
        _: &str,
        _: FindLastMessageQuery,
    ) -> Result<Option<LocatedChatMessage>, DomainError> {
        unimplemented!()
    }
    async fn read_character_chat_messages(
        &self,
        _: &str,
        _: &str,
        _: &[usize],
    ) -> Result<ChatMessagesReadResult, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_raw_message(
        &self,
        _: &str,
        _: &str,
        _: usize,
    ) -> Result<Option<Value>, DomainError> {
        unimplemented!()
    }
    async fn search_character_chat_messages(
        &self,
        _: &str,
        _: &str,
        _: ChatMessageSearchQuery,
    ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl GroupChatRepository for NoopDeps {
    async fn list_group_chat_summaries(
        &self,
        _: Option<&[String]>,
        _: bool,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn list_recent_group_chat_summaries(
        &self,
        _: Option<&[String]>,
        _: bool,
        _: usize,
        _: &[PinnedGroupChat],
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn search_group_chats(
        &self,
        _: &str,
        _: Option<&[String]>,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn get_group_chat_payload_tail_lines(
        &self,
        _: &str,
        _: usize,
    ) -> Result<ChatPayloadTail, DomainError> {
        unimplemented!()
    }
    async fn get_group_chat_payload_before_lines(
        &self,
        _: &str,
        _: ChatPayloadCursor,
        _: usize,
    ) -> Result<ChatPayloadChunk, DomainError> {
        unimplemented!()
    }
    async fn backup_group_chat_automatic(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn delete_group_chat_payload(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rename_group_chat_payload(&self, _: &str, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn import_group_chat_payload(&self, _: &Path) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn restore_group_chat_backup(&self, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn get_group_chat_summary(
        &self,
        _: &str,
        _: bool,
    ) -> Result<ChatSearchResult, DomainError> {
        unimplemented!()
    }
    async fn get_group_chat_metadata(
        &self,
        _: &str,
    ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
        unimplemented!()
    }
    async fn get_group_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
        unimplemented!()
    }
    async fn set_group_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn update_group_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rename_group_chat_store_key(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn delete_group_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn list_group_chat_store_keys(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn find_last_group_chat_message(
        &self,
        _: &str,
        _: FindLastMessageQuery,
    ) -> Result<Option<LocatedChatMessage>, DomainError> {
        unimplemented!()
    }
    async fn read_group_chat_messages(
        &self,
        _: &str,
        _: &[usize],
    ) -> Result<ChatMessagesReadResult, DomainError> {
        unimplemented!()
    }
    async fn get_group_chat_raw_message(
        &self,
        _: &str,
        _: usize,
    ) -> Result<Option<Value>, DomainError> {
        unimplemented!()
    }
    async fn search_group_chat_messages(
        &self,
        _: &str,
        _: ChatMessageSearchQuery,
    ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl CharacterRepository for NoopDeps {
    async fn find_by_name(
        &self,
        _: &str,
    ) -> Result<tt_ports::repositories::character_repository::StoredCharacter, DomainError> {
        unimplemented!()
    }
    async fn find_all(&self) -> Result<Vec<Character>, DomainError> {
        unimplemented!()
    }
    async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn delete(&self, _: &str, _: bool) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn write_character_card_json(
        &self,
        _: &str,
        _: &str,
        _: Option<&Path>,
        _: Option<ImageCrop>,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rename(&self, _: &str, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn duplicate(&self, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn import_character(
        &self,
        _: &Path,
        _: Option<String>,
    ) -> Result<tt_ports::repositories::character_repository::StoredCharacter, DomainError> {
        unimplemented!()
    }
    async fn replace_character(
        &self,
        _: &Path,
        _: &str,
        _: &str,
    ) -> Result<tt_ports::repositories::character_repository::StoredCharacter, DomainError> {
        unimplemented!()
    }
    async fn read_character_card_json(&self, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn export_character_png_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
        unimplemented!()
    }
    async fn create_with_avatar(
        &self,
        _: &str,
        _: &str,
        _: Option<&Path>,
        _: Option<ImageCrop>,
    ) -> Result<CharacterCreateResult, DomainError> {
        unimplemented!()
    }
    async fn get_character_chats(
        &self,
        _: &str,
        _: bool,
    ) -> Result<Vec<CharacterChat>, DomainError> {
        unimplemented!()
    }
    async fn clear_cache(&self) -> Result<(), DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl PresetRepository for NoopDeps {
    async fn save_preset(
        &self,
        _: &str,
        _: &PresetType,
        _: JsonDocument,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn delete_preset(&self, _: &str, _: &PresetType) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn preset_exists(&self, _: &str, _: &PresetType) -> Result<bool, DomainError> {
        unimplemented!()
    }
    async fn get_preset(
        &self,
        _: &str,
        _: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        unimplemented!()
    }
    async fn get_default_preset(
        &self,
        _: &str,
        _: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl SettingsRepository for NoopDeps {
    async fn save_tauritavern_settings(&self, _: &TauriTavernSettings) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
        unimplemented!()
    }
    async fn reset_tauritavern_settings(&self, _: ChatBackupSettings) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn save_user_settings(&self, _: JsonDocument) -> Result<Personas, DomainError> {
        unimplemented!()
    }
    async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
        unimplemented!()
    }
    async fn reset_user_settings(&self, _: &[String]) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn begin_commit(
        &self,
        _: Option<UserSettingsRevision>,
    ) -> Result<CommitBegin, DomainError> {
        unimplemented!()
    }
    async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
        unimplemented!()
    }
    async fn finish_commit(&self, _: &str, _: u64) -> Result<SettingsCommitResult, DomainError> {
        unimplemented!()
    }
    async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn create_snapshot(&self, _: JsonDocument) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
        unimplemented!()
    }
    async fn load_snapshot(&self, _: &str) -> Result<JsonDocument, DomainError> {
        unimplemented!()
    }
    async fn get_sillytavern_settings_signature(
        &self,
    ) -> Result<SettingsAggregateSignature, DomainError> {
        unimplemented!()
    }
    async fn get_themes(&self) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
        unimplemented!()
    }
    async fn get_moving_ui_presets(
        &self,
    ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
        unimplemented!()
    }
    async fn get_quick_reply_presets(
        &self,
    ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
        unimplemented!()
    }
    async fn get_reasoning_presets(
        &self,
    ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
        unimplemented!()
    }
    async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        unimplemented!()
    }
    async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError> {
        unimplemented!()
    }
    async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn update_global_worldbooks(
        &self,
        _: Vec<String>,
    ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl LlmConnectionRepository for NoopDeps {
    async fn list_connections(&self) -> Result<Vec<LlmConnectionSummary>, DomainError> {
        unimplemented!()
    }
    async fn load_connection(
        &self,
        _: &LlmConnectionId,
    ) -> Result<Option<LlmConnectionDefinition>, DomainError> {
        unimplemented!()
    }
    async fn save_connection(&self, _: &LlmConnectionDefinition) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn delete_connection(&self, _: &LlmConnectionId) -> Result<(), DomainError> {
        unimplemented!()
    }
}

#[async_trait]
impl PromptTemplateEvaluator for NoopDeps {
    fn has_template_syntax(&self, _: &str) -> bool {
        false
    }
    async fn evaluate(
        &self,
        _: PromptTemplateEvalRequest,
        _: Arc<dyn PromptTemplateHost>,
        _: watch::Receiver<bool>,
    ) -> Result<PromptTemplateEvalOutput, DomainError> {
        unimplemented!()
    }
}
