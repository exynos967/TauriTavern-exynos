use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tt_domain::models::character::Character;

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

/// Memory cache for character data.
pub(crate) struct MemoryCache {
    characters: HashMap<String, (Arc<Character>, Instant)>,
    capacity: usize,
    ttl: Duration,
}

impl MemoryCache {
    pub(crate) fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            characters: HashMap::with_capacity(capacity),
            capacity,
            ttl,
        }
    }

    pub(crate) fn get_shared(&self, name: &str) -> Option<Arc<Character>> {
        if let Some((character, timestamp)) = self.characters.get(name)
            && timestamp.elapsed() < self.ttl
        {
            return Some(Arc::clone(character));
        }

        None
    }

    pub(crate) fn get(&self, name: &str) -> Option<Character> {
        self.get_shared(name).map(|character| (*character).clone())
    }

    pub(crate) fn set_shared(&mut self, name: String, character: Arc<Character>) {
        if self.characters.len() >= self.capacity
            && !self.characters.contains_key(&name)
            && let Some((oldest_key, _)) = self
                .characters
                .iter()
                .max_by_key(|(_, (_, timestamp))| timestamp.elapsed())
        {
            let oldest_key = oldest_key.clone();
            self.characters.remove(&oldest_key);
        }

        self.characters.insert(name, (character, Instant::now()));
    }

    pub(crate) fn set(&mut self, name: String, character: Character) {
        self.set_shared(name, Arc::new(character));
    }

    pub(crate) fn remove(&mut self, name: &str) {
        self.characters.remove(name);
    }

    pub(crate) fn clear(&mut self) {
        self.characters.clear();
    }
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
    fn memory_cache_evicts_oldest_entry() {
        let mut cache = MemoryCache::new(2, Duration::from_secs(60));
        let now = Instant::now();

        cache.characters.insert(
            "old".to_string(),
            (
                Arc::new(character("old")),
                now.checked_sub(Duration::from_secs(10))
                    .expect("old timestamp should be representable"),
            ),
        );
        cache
            .characters
            .insert("new".to_string(), (Arc::new(character("new")), now));

        cache.set("third".to_string(), character("third"));

        assert!(!cache.characters.contains_key("old"));
        assert!(cache.characters.contains_key("new"));
        assert!(cache.characters.contains_key("third"));
    }
}
