use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tt_domain::models::character::Character;

const DEFAULT_MAX_BYTES: usize = 24 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CharacterShallowIndexEntrySignature {
    pub(crate) avatar: String,
    pub(crate) file_size: u64,
    pub(crate) modified_millis: i64,
    pub(crate) created_millis: i64,
    pub(crate) chat_size: u64,
    pub(crate) date_last_chat: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CharacterShallowIndexSignature {
    pub(crate) entries: Vec<CharacterShallowIndexEntrySignature>,
}

#[derive(Debug, Clone)]
pub(crate) struct CharacterShallowIndexCachedCharacter {
    pub(crate) signature: CharacterShallowIndexEntrySignature,
    pub(crate) character: Character,
}

#[derive(Debug, Clone)]
pub(crate) struct CharacterShallowIndexCache {
    pub(crate) signature: CharacterShallowIndexSignature,
    pub(crate) characters: Vec<CharacterShallowIndexCachedCharacter>,
}

struct CharacterCacheEntry {
    character: Arc<Character>,
    bytes: usize,
    inserted_at: Instant,
    last_used_tick: AtomicU64,
}

/// Byte-bounded LRU + TTL memory cache for character data.
pub(crate) struct MemoryCache {
    characters: HashMap<String, CharacterCacheEntry>,
    capacity: usize,
    max_bytes: usize,
    total_bytes: usize,
    ttl: Duration,
    tick: AtomicU64,
}

impl MemoryCache {
    pub(crate) fn new(capacity: usize, ttl: Duration) -> Self {
        Self::with_max_bytes(capacity, DEFAULT_MAX_BYTES, ttl)
    }

    pub(crate) fn with_max_bytes(capacity: usize, max_bytes: usize, ttl: Duration) -> Self {
        Self {
            characters: HashMap::with_capacity(capacity.min(64)),
            capacity,
            max_bytes,
            total_bytes: 0,
            ttl,
            tick: AtomicU64::new(1),
        }
    }

    pub(crate) fn get_shared(&self, name: &str) -> Option<Arc<Character>> {
        if let Some(entry) = self.characters.get(name)
            && entry.inserted_at.elapsed() < self.ttl
        {
            let next_tick = self.tick.fetch_add(1, Ordering::Relaxed);
            entry.last_used_tick.store(next_tick, Ordering::Relaxed);
            return Some(Arc::clone(&entry.character));
        }

        None
    }

    pub(crate) fn get(&self, name: &str) -> Option<Character> {
        self.get_shared(name).map(|character| (*character).clone())
    }

    pub(crate) fn set_shared(&mut self, name: String, character: Arc<Character>) {
        let entry_bytes = estimate_character_bytes(&character);
        if let Some(previous) = self.characters.remove(&name) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.bytes);
        }
        if entry_bytes > self.max_bytes || self.capacity == 0 {
            return;
        }

        let ttl = self.ttl;
        let mut evicted_bytes = 0usize;
        self.characters.retain(|_, entry| {
            let keep = entry.inserted_at.elapsed() < ttl;
            if !keep {
                evicted_bytes += entry.bytes;
            }
            keep
        });
        self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);

        while self.characters.len() >= self.capacity
            || self.total_bytes.saturating_add(entry_bytes) > self.max_bytes
        {
            let Some(victim_key) = self
                .characters
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_tick.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.characters.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }

        let now = Instant::now();
        let tick = self.tick.fetch_add(1, Ordering::Relaxed);
        self.total_bytes += entry_bytes;
        self.characters.insert(
            name,
            CharacterCacheEntry {
                character,
                bytes: entry_bytes,
                inserted_at: now,
                last_used_tick: AtomicU64::new(tick),
            },
        );
    }

    pub(crate) fn set(&mut self, name: String, character: Character) {
        self.set_shared(name, Arc::new(character));
    }

    pub(crate) fn remove(&mut self, name: &str) {
        if let Some(removed) = self.characters.remove(name) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.characters.clear();
        self.total_bytes = 0;
    }
}

fn estimate_character_bytes(character: &Character) -> usize {
    let mut bytes = std::mem::size_of::<Character>()
        + character.name.len()
        + character.description.len()
        + character.personality.len()
        + character.scenario.len()
        + character.first_mes.len()
        + character.mes_example.len()
        + character.creator_notes.len()
        + character.data.description.len()
        + character.data.first_mes.len()
        + character.data.system_prompt.len()
        + character.data.post_history_instructions.len()
        + character.json_data.as_ref().map_or(0, String::len)
        + character
            .data
            .character_book
            .as_ref()
            .map_or(0, |raw| raw.get().len());
    for greeting in &character.data.alternate_greetings {
        bytes += greeting.len();
    }
    bytes.max(128)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_domain::models::character::Character;

    fn character(name: &str) -> Character {
        Character {
            name: name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn memory_cache_evicts_least_recently_used_entry_by_count_and_bytes() {
        let mut cache = MemoryCache::with_max_bytes(2, 1024 * 1024, Duration::from_secs(60));
        cache.set("old".to_string(), character("old"));
        cache.set("new".to_string(), character("new"));
        cache.set("third".to_string(), character("third"));

        assert!(!cache.characters.contains_key("old"));
        assert!(cache.characters.contains_key("new"));
        assert!(cache.characters.contains_key("third"));

        let mut big = character("big1");
        big.json_data = Some("a".repeat(1_800));
        let max_bytes = estimate_character_bytes(&big) * 2 + 128;
        let mut byte_cache = MemoryCache::with_max_bytes(10, max_bytes, Duration::from_secs(60));
        byte_cache.set("big1".into(), big.clone());
        big.name = "big2".into();
        byte_cache.set("big2".into(), big.clone());
        assert!(byte_cache.get_shared("big1").is_some());
        big.name = "big3".into();
        byte_cache.set("big3".into(), big);

        assert!(byte_cache.get_shared("big1").is_some());
        assert!(byte_cache.get_shared("big2").is_none());
        assert!(byte_cache.get_shared("big3").is_some());
        assert!(byte_cache.total_bytes <= max_bytes);
    }
}
