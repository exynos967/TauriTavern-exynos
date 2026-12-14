use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tt_domain::models::character::Character;

const DEFAULT_MAX_BYTES: usize = 24 * 1024 * 1024;
const MAX_TRACKED_KEY_VERSIONS: usize = 2048;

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
    serialized_json: Option<Arc<String>>,
    bytes: usize,
    inserted_at: Instant,
    last_used_tick: AtomicU64,
}

/// Byte-bounded LRU + TTL memory cache for character data and its optional serialized IPC JSON.
/// Tracks per-key mutation versions so stale cold reads cannot overwrite newer writes.
pub(crate) struct MemoryCache {
    characters: HashMap<String, CharacterCacheEntry>,
    key_versions: HashMap<String, u64>,
    global_version: u64,
    next_version: u64,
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
            key_versions: HashMap::new(),
            global_version: 0,
            next_version: 1,
            capacity,
            max_bytes,
            total_bytes: 0,
            ttl,
            tick: AtomicU64::new(1),
        }
    }

    pub(crate) fn version_for(&self, name: &str) -> u64 {
        self.key_versions
            .get(name)
            .copied()
            .unwrap_or(self.global_version)
            .max(self.global_version)
    }

    fn bump_version(&mut self, name: &str) {
        self.next_version = self.next_version.saturating_add(1);
        if self.key_versions.len() >= MAX_TRACKED_KEY_VERSIONS
            && !self.key_versions.contains_key(name)
        {
            self.global_version = self.next_version;
            self.key_versions.clear();
            return;
        }
        self.key_versions
            .insert(name.to_string(), self.next_version);
    }

    pub(crate) fn get_shared_with_json(
        &self,
        name: &str,
    ) -> Option<(Arc<Character>, Option<Arc<String>>)> {
        if let Some(entry) = self.characters.get(name)
            && entry.inserted_at.elapsed() < self.ttl
        {
            let next_tick = self.tick.fetch_add(1, Ordering::Relaxed);
            entry.last_used_tick.store(next_tick, Ordering::Relaxed);
            return Some((
                Arc::clone(&entry.character),
                entry.serialized_json.as_ref().map(Arc::clone),
            ));
        }

        None
    }

    pub(crate) fn get_shared(&self, name: &str) -> Option<Arc<Character>> {
        self.get_shared_with_json(name)
            .map(|(character, _)| character)
    }

    pub(crate) fn get(&self, name: &str) -> Option<Character> {
        self.get_shared(name).map(|character| (*character).clone())
    }

    fn prune_expired(&mut self) {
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
    }

    fn evict_lru_excluding(
        &mut self,
        protected_key: Option<&str>,
        target_free_bytes: usize,
        max_entries: usize,
    ) {
        while self.characters.len() > max_entries
            || self.total_bytes.saturating_add(target_free_bytes) > self.max_bytes
        {
            let Some(victim_key) = self
                .characters
                .iter()
                .filter(|(k, _)| protected_key.is_none_or(|p| k.as_str() != p))
                .min_by_key(|(_, entry)| entry.last_used_tick.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.characters.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }

    fn insert_shared_inner(&mut self, name: String, character: Arc<Character>) {
        let entry_bytes = estimate_character_bytes(&character);
        if let Some(previous) = self.characters.remove(&name) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.bytes);
        }
        if entry_bytes > self.max_bytes || self.capacity == 0 {
            return;
        }

        self.prune_expired();
        self.evict_lru_excluding(None, entry_bytes, self.capacity.saturating_sub(1));

        let now = Instant::now();
        let tick = self.tick.fetch_add(1, Ordering::Relaxed);
        self.total_bytes += entry_bytes;
        self.characters.insert(
            name,
            CharacterCacheEntry {
                character,
                serialized_json: None,
                bytes: entry_bytes,
                inserted_at: now,
                last_used_tick: AtomicU64::new(tick),
            },
        );
    }

    /// Inserts a cold-read result only if no write/invalidation occurred for `name` since `expected_version`.
    pub(crate) fn set_shared_if_version(
        &mut self,
        name: String,
        character: Arc<Character>,
        expected_version: u64,
    ) -> bool {
        if self.version_for(&name) != expected_version {
            return false;
        }
        self.insert_shared_inner(name, character);
        true
    }

    /// Publishes a newly written character, advancing its mutation version so stale concurrent cold reads cannot overwrite it.
    pub(crate) fn publish_write(&mut self, name: String, character: Character) {
        self.bump_version(&name);
        self.insert_shared_inner(name, Arc::new(character));
    }

    /// Attaches a serialized IPC JSON payload to a resident entry if `character` still matches by Arc identity
    /// and the combined bytes fit within `self.max_bytes`.
    pub(crate) fn attach_serialized_json(
        &mut self,
        name: &str,
        character: &Arc<Character>,
        serialized_json: Arc<String>,
    ) -> bool {
        let Some(existing) = self.characters.get(name) else {
            return false;
        };
        if existing.inserted_at.elapsed() >= self.ttl
            || !Arc::ptr_eq(&existing.character, character)
        {
            return false;
        }
        if existing.serialized_json.is_some() {
            return true;
        }

        let added_bytes = serialized_json.len();
        let combined_bytes = existing.bytes.saturating_add(added_bytes);
        if combined_bytes > self.max_bytes {
            return false;
        }

        self.prune_expired();
        if !self
            .characters
            .get(name)
            .is_some_and(|entry| Arc::ptr_eq(&entry.character, character))
        {
            return false;
        }
        self.evict_lru_excluding(Some(name), added_bytes, self.capacity);

        if self.total_bytes.saturating_add(added_bytes) > self.max_bytes {
            return false;
        }
        if let Some(entry) = self.characters.get_mut(name)
            && Arc::ptr_eq(&entry.character, character)
        {
            let next_tick = self.tick.fetch_add(1, Ordering::Relaxed);
            entry.last_used_tick.store(next_tick, Ordering::Relaxed);
            entry.serialized_json = Some(serialized_json);
            entry.bytes = combined_bytes;
            self.total_bytes += added_bytes;
            return true;
        }
        false
    }

    pub(crate) fn remove(&mut self, name: &str) {
        self.bump_version(name);
        if let Some(removed) = self.characters.remove(name) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.next_version = self.next_version.saturating_add(1);
        self.global_version = self.next_version;
        self.key_versions.clear();
        self.characters.clear();
        self.total_bytes = 0;
    }

    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.characters.len()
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
        cache.publish_write("old".to_string(), character("old"));
        cache.publish_write("new".to_string(), character("new"));
        cache.publish_write("third".to_string(), character("third"));

        assert!(!cache.characters.contains_key("old"));
        assert!(cache.characters.contains_key("new"));
        assert!(cache.characters.contains_key("third"));

        let mut big = character("big1");
        big.json_data = Some("a".repeat(1_800));
        let max_bytes = estimate_character_bytes(&big) * 2 + 128;
        let mut byte_cache = MemoryCache::with_max_bytes(10, max_bytes, Duration::from_secs(60));
        byte_cache.publish_write("big1".into(), big.clone());
        big.name = "big2".into();
        byte_cache.publish_write("big2".into(), big.clone());
        assert!(byte_cache.get_shared("big1").is_some());
        big.name = "big3".into();
        byte_cache.publish_write("big3".into(), big);

        assert!(byte_cache.get_shared("big1").is_some());
        assert!(byte_cache.get_shared("big2").is_none());
        assert!(byte_cache.get_shared("big3").is_some());
        assert!(byte_cache.total_bytes <= max_bytes);
    }

    #[test]
    fn serialized_json_shares_byte_budget_and_evicts_together_with_character() {
        let mut card = character("a");
        card.json_data = Some("x".repeat(1_000));
        let card_bytes = estimate_character_bytes(&card);
        let json_payload = Arc::new("j".repeat(1_000));
        // Budget fits at most one character + its serialized JSON, not two.
        let max_bytes = card_bytes + json_payload.len() + 256;
        let mut cache = MemoryCache::with_max_bytes(64, max_bytes, Duration::from_secs(60));

        cache.publish_write("a".into(), card.clone());
        let a_ref = cache.get_shared("a").unwrap();
        assert!(cache.attach_serialized_json("a", &a_ref, Arc::clone(&json_payload)));
        assert!(cache.total_bytes <= max_bytes);

        let weak_a_char = Arc::downgrade(&a_ref);
        let weak_a_json = Arc::downgrade(&json_payload);
        drop(a_ref);
        drop(json_payload);

        // Inserting "b" and attaching its serialized JSON must evict "a" and drop both Arc<Character> and Arc<String>.
        let mut card_b = card.clone();
        card_b.name = "b".into();
        cache.publish_write("b".into(), card_b);
        let b_ref = cache.get_shared("b").unwrap();
        assert!(cache.attach_serialized_json("b", &b_ref, Arc::new("k".repeat(1_000))));
        assert!(cache.get_shared("a").is_none());
        assert!(weak_a_char.upgrade().is_none());
        assert!(weak_a_json.upgrade().is_none());
        assert!(cache.total_bytes <= max_bytes);
    }

    #[test]
    fn stale_cold_read_cannot_overwrite_published_write() {
        let mut cache = MemoryCache::with_max_bytes(16, 1024 * 1024, Duration::from_secs(60));
        let read_version = cache.version_for("alice");

        let mut v2 = character("alice");
        v2.description = "fresh".into();
        cache.publish_write("alice".into(), v2);

        let mut v1 = character("alice");
        v1.description = "stale".into();
        assert!(!cache.set_shared_if_version("alice".into(), Arc::new(v1), read_version));
        assert_eq!(cache.get_shared("alice").unwrap().description, "fresh");
    }
}
