use std::path::Path;

use async_trait::async_trait;
use serde_json::Value;

use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::world_info::WorldInfoListItem;
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::{WorldBookMeta, WorldEntry, WorldEntryL1Source};

/// One lexical search match returned by `world_entries_fts` (or short-query `INSTR` fallback).
#[derive(Debug, Clone)]
pub struct WorldEntryFtsHit {
    pub entry: WorldEntry,
    pub rank: f32,
}

#[async_trait]
pub trait WorldInfoRepository: Send + Sync {
    /// Return the losslessly reconstructed document bytes from `world_books` + `world_entries`.
    async fn read_world_info_json(&self, name: &str) -> Result<Option<Vec<u8>>, DomainError>;

    /// Used by Rust use cases that need to interpret or transform the document.
    async fn get_world_info(&self, name: &str) -> Result<Option<Value>, DomainError> {
        match self.read_world_info_json(name).await? {
            Some(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| {
                DomainError::InvalidData(format!("Invalid world info {name}: {error}"))
            }),
            None => Ok(None),
        }
    }

    async fn write_world_info_json(&self, name: &str, json: Vec<u8>) -> Result<(), DomainError>;

    async fn save_world_info(&self, name: &str, data: &Value) -> Result<(), DomainError> {
        let json = serde_json::to_vec(data).map_err(|error| {
            DomainError::InvalidData(format!("Failed to encode world info {name}: {error}"))
        })?;
        self.write_world_info_json(name, json).await
    }

    /// Receive the complete upstream edit request (`{ name, data }`), not a document.
    /// Its target is resolved at finish so all writers use the same byte path.
    async fn begin_commit(&self) -> Result<CommitBegin, DomainError>;
    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError>;
    /// Consume the received replacement request and publish its document atomically.
    async fn finish_commit(&self, session_id: &str, expected_size: u64) -> Result<(), DomainError>;
    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError>;
    async fn delete_world_info(&self, name: &str) -> Result<(), DomainError>;
    async fn import_world_info(
        &self,
        file_path: &Path,
        original_filename: &str,
        converted_data: Option<&str>,
    ) -> Result<String, DomainError>;
    async fn list_world_names(&self) -> Result<Vec<String>, DomainError>;
    async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError>;

    // =========================================================================
    // Single-entry SQLite v5 & FTS5 operations
    // =========================================================================

    async fn get_world_book_meta(&self, name: &str) -> Result<Option<WorldBookMeta>, DomainError>;

    async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError>;

    async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError>;

    async fn list_entries_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntry>, DomainError>;

    async fn get_entry(&self, book_name: &str, uid: i64)
    -> Result<Option<WorldEntry>, DomainError>;

    async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, DomainError>;

    async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError>;

    async fn delete_entries(&self, book_name: &str, uids: &[i64]) -> Result<usize, DomainError>;

    async fn update_entry_l1(
        &self,
        book_name: &str,
        uid: i64,
        l1_card: String,
        l1_source: WorldEntryL1Source,
        l1_content_sha256: String,
    ) -> Result<WorldEntry, DomainError>;

    async fn search_entries_fts(
        &self,
        query: &str,
        book_names: Option<&[String]>,
        include_disabled: bool,
        limit: usize,
    ) -> Result<Vec<WorldEntryFtsHit>, DomainError>;

    /// Exports a world book losslessly into a PNG image with a base64 `naidata` text chunk.
    async fn export_world_info_png(
        &self,
        name: &str,
        base_png: Option<&[u8]>,
    ) -> Result<Vec<u8>, DomainError>;
}
