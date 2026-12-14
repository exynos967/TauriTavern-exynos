use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tt_domain::models::chat::{Chat, ChatMessage};

const DEFAULT_MAX_BYTES: usize = 48 * 1024 * 1024;

struct CacheEntry {
    chat: Arc<Chat>,
    bytes: usize,
    inserted_at: Instant,
    last_used_tick: AtomicU64,
}

/// Byte-bounded LRU + TTL memory cache for chat data.
pub(super) struct MemoryCache {
    chats: HashMap<String, CacheEntry>,
    capacity: usize,
    max_bytes: usize,
    total_bytes: usize,
    ttl: Duration,
    tick: AtomicU64,
}

impl MemoryCache {
    /// Create a new memory cache with the specified capacity, byte cap, and TTL.
    pub(super) fn new(capacity: usize, ttl: Duration) -> Self {
        Self::with_max_bytes(capacity, DEFAULT_MAX_BYTES, ttl)
    }

    pub(super) fn with_max_bytes(capacity: usize, max_bytes: usize, ttl: Duration) -> Self {
        Self {
            chats: HashMap::with_capacity(capacity.min(64)),
            capacity,
            max_bytes,
            total_bytes: 0,
            ttl,
            tick: AtomicU64::new(1),
        }
    }

    /// Get a chat from the cache
    pub(super) fn get(&self, key: &str) -> Option<Chat> {
        if let Some(entry) = self.chats.get(key)
            && entry.inserted_at.elapsed() < self.ttl
        {
            let next_tick = self.tick.fetch_add(1, Ordering::Relaxed);
            entry.last_used_tick.store(next_tick, Ordering::Relaxed);
            return Some((*entry.chat).clone());
        }
        None
    }

    /// Set a chat in the cache
    pub(super) fn set(&mut self, key: String, chat: Chat) {
        let entry_bytes = estimate_chat_bytes(&chat);
        if let Some(previous) = self.chats.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.bytes);
        }
        if entry_bytes > self.max_bytes || self.capacity == 0 {
            return;
        }

        // Purge expired entries before evicting live entries.
        let ttl = self.ttl;
        let mut evicted_bytes = 0usize;
        self.chats.retain(|_, entry| {
            let keep = entry.inserted_at.elapsed() < ttl;
            if !keep {
                evicted_bytes += entry.bytes;
            }
            keep
        });
        self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);

        while self.chats.len() >= self.capacity
            || self.total_bytes.saturating_add(entry_bytes) > self.max_bytes
        {
            let Some(victim_key) = self
                .chats
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_tick.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.chats.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }

        let now = Instant::now();
        let tick = self.tick.fetch_add(1, Ordering::Relaxed);
        self.total_bytes += entry_bytes;
        self.chats.insert(
            key,
            CacheEntry {
                chat: Arc::new(chat),
                bytes: entry_bytes,
                inserted_at: now,
                last_used_tick: AtomicU64::new(tick),
            },
        );
    }

    /// Remove a chat from the cache
    pub(super) fn remove(&mut self, key: &str) {
        if let Some(removed) = self.chats.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
    }

    /// Clear the cache
    pub(super) fn clear(&mut self) {
        self.chats.clear();
        self.total_bytes = 0;
    }
}

fn estimate_chat_bytes(chat: &Chat) -> usize {
    let mut bytes = std::mem::size_of::<Chat>()
        + chat.user_name.len()
        + chat.character_name.len()
        + chat.create_date.len()
        + chat.messages.capacity() * std::mem::size_of::<ChatMessage>();
    for message in &chat.messages {
        bytes += message.name.len()
            + message.mes.len()
            + message.extra.reasoning.as_deref().map_or(0, str::len);
        if let Some(swipes) = &message.extra.swipes {
            for swipe in swipes {
                bytes += swipe.len();
            }
        }
    }
    bytes.max(64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sized_chat(payload_bytes: usize) -> Chat {
        Chat {
            messages: vec![ChatMessage::user("user", &"x".repeat(payload_bytes))],
            ..Default::default()
        }
    }

    #[test]
    fn byte_bounded_lru_evicts_least_recently_used_chat() {
        let a = sized_chat(1_500);
        let max_bytes = estimate_chat_bytes(&a) * 2 + 128;
        let mut cache = MemoryCache::with_max_bytes(10, max_bytes, Duration::from_secs(60));
        cache.set("a".into(), a);
        cache.set("b".into(), sized_chat(1_500));
        // Touch "a" so "b" becomes LRU.
        assert!(cache.get("a").is_some());

        cache.set("c".into(), sized_chat(1_500));

        assert!(cache.get("a").is_some());
        assert!(cache.get("b").is_none());
        assert!(cache.get("c").is_some());
        assert!(cache.total_bytes <= max_bytes);
    }
}
