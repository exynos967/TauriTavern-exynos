use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;

use crate::avatar_images::ImageCrop;
pub use tt_contracts::character::{
    CHARACTER_CREATE_WARNING_AVATAR_IMPORT_FAILED, CharacterChat, CharacterCreateResult,
    CharacterCreateWarning, StoredCharacter,
};
use tt_domain::errors::DomainError;
use tt_domain::models::character::Character;

/// Coherent single-version character snapshot captured under the repository's avatar
/// consistency barrier so export transformation and PNG encoding always operate on the
/// exact same committed `(card_json, avatar_bytes, revision)` version (R4-P1-02).
#[derive(Debug, Clone)]
pub struct CharacterExportSnapshot {
    pub card_json: String,
    pub avatar_bytes: Vec<u8>,
    pub revision: Option<i64>,
}

/// Repository interface for character management
/// A write rejects a card that cannot be read back before it changes any file.
#[async_trait]
pub trait CharacterRepository: Send + Sync {
    /// Find a character by its file name (without extension)
    async fn find_by_name(&self, name: &str) -> Result<StoredCharacter, DomainError>;

    /// Find a shared reference to a character by its file name.
    async fn find_shared_by_name(&self, name: &str) -> Result<Arc<Character>, DomainError> {
        self.find_by_name(name)
            .await
            .map(|stored| Arc::new(stored.character))
    }

    /// Shallow projections of all characters.
    async fn find_all(&self) -> Result<Vec<Character>, DomainError>;

    /// List stored character avatar filenames without reading card metadata.
    async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError>;

    /// Delete a character by its file name (without extension)
    async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError>;

    /// Persist raw character card JSON into the existing character file.
    async fn write_character_card_json(
        &self,
        name: &str,
        character_card_json: &str,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<(), DomainError>;

    /// Returns the new file name (without extension).
    async fn rename(&self, old_name: &str, new_name: &str) -> Result<String, DomainError>;

    /// Resolve the actual storage stem that `rename(old_name, new_name)` will target (including
    /// any collision auto-suffix like `Bob1`), so callers can lock the exact target owner before
    /// executing the rename (P2-R8-01).
    async fn resolve_rename_target_stem(
        &self,
        requested_name: &str,
    ) -> Result<String, DomainError> {
        let trimmed = requested_name.trim();
        let stem = trimmed
            .strip_suffix(".png")
            .or_else(|| trimmed.strip_suffix(".PNG"))
            .unwrap_or(trimmed);
        Ok(stem.to_string())
    }

    /// Rename a character strictly into `exact_target_stem`, failing with `Conflict` if the target
    /// stem became occupied before commit instead of silently drifting to another suffix (P2-R8-01).
    /// Returns the new file name (without extension).
    async fn rename_to_exact_stem(
        &self,
        old_name: &str,
        new_display_name: &str,
        _exact_target_stem: &str,
    ) -> Result<String, DomainError> {
        self.rename(old_name, new_display_name).await
    }

    /// Returns the copy's file name (without extension).
    async fn duplicate(&self, name: &str) -> Result<String, DomainError>;

    /// Import a character from a file
    async fn import_character(
        &self,
        file_path: &Path,
        preserve_file_name: Option<String>,
    ) -> Result<StoredCharacter, DomainError>;

    /// Replace an existing character while optionally preserving its local primary lorebook.
    async fn replace_character(
        &self,
        file_path: &Path,
        name: &str,
        primary_lorebook: &str,
    ) -> Result<StoredCharacter, DomainError>;

    /// Read the raw character card JSON payload as stored (PNG metadata, preferring V3 when available).
    async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError>;

    /// Read a guaranteed same-version `(card_json, avatar_bytes, revision)` snapshot for export
    /// under the repository's avatar consistency barrier (R4-P1-02).
    async fn read_character_export_snapshot(
        &self,
        name: &str,
    ) -> Result<CharacterExportSnapshot, DomainError> {
        let card_json = self.read_character_card_json(name).await?;
        Ok(CharacterExportSnapshot {
            card_json,
            avatar_bytes: Vec::new(),
            revision: None,
        })
    }

    /// Verify that a previously captured export `snapshot` still reflects the current stored
    /// character revision (returning `DomainError::Conflict` on concurrent mutation).
    async fn verify_character_export_snapshot_revision(
        &self,
        name: &str,
        snapshot: &CharacterExportSnapshot,
    ) -> Result<(), DomainError> {
        let _ = (name, snapshot);
        Ok(())
    }

    /// Export character PNG bytes from a previously captured consistent `snapshot` and the
    /// derived export `character_card_json`, verifying `snapshot.revision` still matches the
    /// repository's current version before encoding `snapshot.avatar_bytes` (R4-P1-02).
    async fn export_character_png_bytes_from_snapshot(
        &self,
        name: &str,
        snapshot: &CharacterExportSnapshot,
        character_card_json: &str,
    ) -> Result<Vec<u8>, DomainError> {
        let _ = snapshot;
        self.export_character_png_bytes(name, character_card_json)
            .await
    }

    /// Export a character card as PNG bytes by writing supplied card JSON metadata.
    async fn export_character_png_bytes(
        &self,
        name: &str,
        character_card_json: &str,
    ) -> Result<Vec<u8>, DomainError>;

    /// The stored file name is `file_name` sanitized and made unique.
    async fn create_with_avatar(
        &self,
        file_name: &str,
        character_card_json: &str,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<CharacterCreateResult, DomainError>;

    /// Get character chats
    async fn get_character_chats(
        &self,
        name: &str,
        simple: bool,
    ) -> Result<Vec<CharacterChat>, DomainError>;

    /// Clear the character cache
    async fn clear_cache(&self) -> Result<(), DomainError>;
}
