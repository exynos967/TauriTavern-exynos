mod cache;
mod helpers;
mod importer;
mod repository;
mod shallow_index;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tt_ports::avatar_images::AvatarImageProcessor;

use self::cache::{CharacterShallowIndexCache, MemoryCache};
use tt_adapter_storage_core::{FileChatRepository, chat_directory_identity::SharedChatAliasStore};

#[cfg(test)]
type ColdReadHook = Arc<
    dyn Fn(&str) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

/// File-based character repository implementation.
pub struct FileCharacterRepository {
    characters_dir: PathBuf,
    chats_dir: PathBuf,
    default_avatar_path: PathBuf,
    avatar_images: Arc<dyn AvatarImageProcessor>,
    shallow_index_path: PathBuf,
    memory_cache: Arc<Mutex<MemoryCache>>,
    shallow_index_cache: Arc<Mutex<Option<Arc<CharacterShallowIndexCache>>>>,
    chat_aliases: SharedChatAliasStore,
    chat_repository: Arc<FileChatRepository>,
    #[cfg(test)]
    after_cold_read_hook: Arc<std::sync::Mutex<Option<ColdReadHook>>>,
}

impl FileCharacterRepository {
    pub fn with_chat_repository(
        characters_dir: PathBuf,
        chats_dir: PathBuf,
        default_avatar_path: PathBuf,
        avatar_images: Arc<dyn AvatarImageProcessor>,
        chat_aliases: SharedChatAliasStore,
        chat_repository: Arc<FileChatRepository>,
    ) -> Self {
        let shallow_index_path = character_shallow_index_path_for_characters_dir(&characters_dir);
        let memory_cache = Arc::new(Mutex::new(MemoryCache::new(
            100,
            Duration::from_secs(30 * 60),
        )));
        let shallow_index_cache = Arc::new(Mutex::new(None));

        Self {
            characters_dir,
            chats_dir,
            default_avatar_path,
            avatar_images,
            shallow_index_path,
            memory_cache,
            shallow_index_cache,
            chat_aliases,
            chat_repository,
            #[cfg(test)]
            after_cold_read_hook: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn with_max_cache_bytes(mut self, max_bytes: usize) -> Self {
        self.memory_cache = Arc::new(Mutex::new(MemoryCache::with_max_bytes(
            100,
            max_bytes,
            Duration::from_secs(30 * 60),
        )));
        self
    }

    pub async fn cached_memory_bytes(&self) -> usize {
        self.memory_cache.lock().await.total_bytes()
    }

    #[cfg(test)]
    pub(crate) fn set_after_cold_read_hook(&self, hook: Option<ColdReadHook>) {
        *self.after_cold_read_hook.lock().unwrap() = hook;
    }

    #[cfg(test)]
    pub(crate) async fn cache_stats_for_test(&self) -> (usize, usize) {
        let cache = self.memory_cache.lock().await;
        (cache.entry_count(), cache.total_bytes())
    }
}

fn character_shallow_index_path_for_characters_dir(characters_dir: &Path) -> PathBuf {
    characters_dir
        .parent()
        .map(|default_user_dir| {
            default_user_dir
                .join("user")
                .join("cache")
                .join("character_shallow_index_v1.json")
        })
        .unwrap_or_else(|| characters_dir.join("character_shallow_index_v1.json"))
}
