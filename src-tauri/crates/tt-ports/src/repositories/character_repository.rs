use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;

use crate::avatar_images::ImageCrop;
pub use tt_contracts::character::{
    CHARACTER_CREATE_WARNING_AVATAR_IMPORT_FAILED, CharacterChat, CharacterCreateResult,
    CharacterCreateWarning,
};
use tt_domain::errors::DomainError;
use tt_domain::models::character::Character;

/// Repository interface for character management
/// A write rejects a card that cannot be read back before it changes any file.
#[async_trait]
pub trait CharacterRepository: Send + Sync {
    /// Find a character by its file name (without extension)
    async fn find_by_name(&self, name: &str) -> Result<Character, DomainError>;

    /// Find a shared reference to a character by its file name, avoiding full clones on cache hit.
    async fn find_shared_by_name(&self, name: &str) -> Result<Arc<Character>, DomainError> {
        self.find_by_name(name).await.map(Arc::new)
    }

    /// Find a shared reference to a character along with any repository-managed cached
    /// serialized JSON payload tied to the exact same `Arc<Character>` lifecycle and byte budget.
    async fn find_shared_with_cached_json(
        &self,
        name: &str,
    ) -> Result<(Arc<Character>, Option<Arc<String>>), DomainError> {
        self.find_shared_by_name(name)
            .await
            .map(|character| (character, None))
    }

    /// Attach a serialized JSON payload to an existing cached `Arc<Character>` entry so its
    /// bytes are accounted under the repository's unified memory budget and evicted together.
    /// Returns `true` if cached, or `false` if the character is no longer resident or exceeds budget.
    async fn cache_serialized_json(
        &self,
        _name: &str,
        _character: &Arc<Character>,
        _serialized_json: Arc<String>,
    ) -> bool {
        false
    }

    /// Find all characters in the repository
    async fn find_all(&self, shallow: bool) -> Result<Vec<Character>, DomainError>;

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
    ) -> Result<Character, DomainError>;

    /// Rename a character
    async fn rename(&self, old_name: &str, new_name: &str) -> Result<Character, DomainError>;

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
    async fn rename_to_exact_stem(
        &self,
        old_name: &str,
        new_display_name: &str,
        _exact_target_stem: &str,
    ) -> Result<Character, DomainError> {
        self.rename(old_name, new_display_name).await
    }

    /// Duplicate a character card file from the stored source PNG bytes.
    async fn duplicate(&self, name: &str) -> Result<Character, DomainError>;

    /// Import a character from a file
    async fn import_character(
        &self,
        file_path: &Path,
        preserve_file_name: Option<String>,
    ) -> Result<Character, DomainError>;

    /// Replace an existing character while optionally preserving its local primary lorebook.
    async fn replace_character(
        &self,
        file_path: &Path,
        name: &str,
        primary_lorebook: &str,
    ) -> Result<Character, DomainError>;

    /// Read the raw character card JSON payload as stored (PNG metadata, preferring V3 when available).
    async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError>;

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
