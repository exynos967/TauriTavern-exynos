use std::collections::{BTreeMap, HashSet};

use super::WorldEntry;

/// Directed weighted relationship edge between two WorldInfo entries persisted in SQLite `world_edges`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorldEdge {
    pub source_book: String,
    pub source_uid: i64,
    pub target_book: String,
    pub target_uid: i64,
    pub edge_kind: String,
    pub weight: f32,
}

const SHARED_KEY_EDGE_WEIGHT: f32 = 0.7;
const SAME_GROUP_EDGE_WEIGHT: f32 = 0.5;
const MENTIONS_EDGE_WEIGHT: f32 = 1.0;

const MAX_SHARED_KEY_PEERS: usize = 16;
const MAX_SAME_GROUP_PEERS: usize = 16;
const MAX_MENTION_KEY_TARGETS: usize = 8;
const MAX_MENTIONS_PER_ENTRY: usize = 12;

/// Computes deterministic intra-book entity-relation edges (`shared_key`, `same_group`, `mentions`)
/// for active entries. Disabled entries are excluded.
pub fn build_book_graph_edges(entries: &[WorldEntry]) -> Vec<WorldEdge> {
    let active: Vec<&WorldEntry> = entries.iter().filter(|e| !e.disabled).collect();
    if active.is_empty() {
        return Vec::new();
    }

    // Use BTreeMap so key/group iteration and per-entry mention caps stay 100% deterministic.
    let mut by_key = BTreeMap::<String, Vec<usize>>::new();
    let mut by_group = BTreeMap::<String, Vec<usize>>::new();
    for (idx, entry) in active.iter().enumerate() {
        for key in &entry.keys {
            let norm = key.trim().to_lowercase();
            if norm.chars().count() >= 2 && !norm.starts_with('/') {
                let peers = by_key.entry(norm).or_default();
                if peers.last() != Some(&idx) {
                    peers.push(idx);
                }
            }
        }
        let group = entry.inclusion_group.trim().to_lowercase();
        if !group.is_empty() {
            by_group.entry(group).or_default().push(idx);
        }
    }

    let mut deduped = BTreeMap::<(String, i64, String, i64, &'static str), f32>::new();
    let mut record_edge = |src: &WorldEntry, dst: &WorldEntry, kind: &'static str, weight: f32| {
        if src.book_name == dst.book_name && src.uid == dst.uid {
            return;
        }
        let key = (
            src.book_name.clone(),
            src.uid,
            dst.book_name.clone(),
            dst.uid,
            kind,
        );
        deduped
            .entry(key)
            .and_modify(|existing| *existing = existing.max(weight))
            .or_insert(weight);
    };

    // 1. `shared_key` edges between entries sharing a non-generic key (capped at 16 peers).
    for indices in by_key.values() {
        if indices.len() < 2 || indices.len() > MAX_SHARED_KEY_PEERS {
            continue;
        }
        for i in 0..indices.len() {
            for j in (i + 1)..indices.len() {
                record_edge(
                    active[indices[i]],
                    active[indices[j]],
                    "shared_key",
                    SHARED_KEY_EDGE_WEIGHT,
                );
            }
        }
    }

    // 2. `same_group` edges within an inclusion group (capped at 16 peers).
    for indices in by_group.values() {
        if indices.len() < 2 || indices.len() > MAX_SAME_GROUP_PEERS {
            continue;
        }
        for i in 0..indices.len() {
            for j in (i + 1)..indices.len() {
                record_edge(
                    active[indices[i]],
                    active[indices[j]],
                    "same_group",
                    SAME_GROUP_EDGE_WEIGHT,
                );
            }
        }
    }

    // 3. `mentions` edges: entry A's content mentions entry B's primary key.
    // Cap per-entry outgoing mention links to keep large books dense yet bounded.
    for (idx_a, entry_a) in active.iter().enumerate() {
        let content_lower = entry_a.content.to_lowercase();
        let mut linked_targets = HashSet::<usize>::new();
        for (key, target_indices) in &by_key {
            if linked_targets.len() >= MAX_MENTIONS_PER_ENTRY {
                break;
            }
            if target_indices.len() > MAX_MENTION_KEY_TARGETS
                || !content_lower.contains(key.as_str())
            {
                continue;
            }
            for &idx_b in target_indices {
                if idx_a == idx_b || linked_targets.contains(&idx_b) {
                    continue;
                }
                if linked_targets.len() >= MAX_MENTIONS_PER_ENTRY {
                    break;
                }
                linked_targets.insert(idx_b);
                record_edge(entry_a, active[idx_b], "mentions", MENTIONS_EDGE_WEIGHT);
            }
        }
    }

    deduped
        .into_iter()
        .map(
            |((source_book, source_uid, target_book, target_uid, edge_kind), weight)| WorldEdge {
                source_book,
                source_uid,
                target_book,
                target_uid,
                edge_kind: edge_kind.to_string(),
                weight,
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{WorldEdge, build_book_graph_edges};
    use crate::models::world_info::WorldEntry;

    fn make_entry(
        book: &str,
        uid: i64,
        keys: &[&str],
        group: &str,
        content: &str,
        disabled: bool,
    ) -> WorldEntry {
        let mut entry = WorldEntry::new_default(book, uid, 100);
        entry.keys = keys.iter().map(|k| (*k).to_string()).collect();
        entry.keys_text = entry.keys.join(", ");
        entry.inclusion_group = group.to_string();
        entry.content = content.to_string();
        entry.disabled = disabled;
        entry
    }

    #[test]
    fn build_book_graph_edges_is_deterministic_and_excludes_disabled() {
        let entries = vec![
            make_entry(
                "Lore",
                1,
                &["  Citadel  ", "x", "/regex/"],
                "Factions",
                "The Citadel guards the Astral Vault.",
                false,
            ),
            make_entry(
                "Lore",
                2,
                &["citadel", "Astral Vault"],
                "factions",
                "Ancient archive inside the stone keep.",
                false,
            ),
            make_entry(
                "Lore",
                3,
                &["Shadow Guild", "citadel"],
                "Factions",
                "Agents infiltrate the Astral Vault.",
                true,
            ),
        ];

        let edges = build_book_graph_edges(&entries);
        assert_eq!(
            edges,
            vec![
                WorldEdge {
                    source_book: "Lore".to_string(),
                    source_uid: 1,
                    target_book: "Lore".to_string(),
                    target_uid: 2,
                    edge_kind: "mentions".to_string(),
                    weight: 1.0,
                },
                WorldEdge {
                    source_book: "Lore".to_string(),
                    source_uid: 1,
                    target_book: "Lore".to_string(),
                    target_uid: 2,
                    edge_kind: "same_group".to_string(),
                    weight: 0.5,
                },
                WorldEdge {
                    source_book: "Lore".to_string(),
                    source_uid: 1,
                    target_book: "Lore".to_string(),
                    target_uid: 2,
                    edge_kind: "shared_key".to_string(),
                    weight: 0.7,
                },
            ]
        );
    }

    #[test]
    fn build_book_graph_edges_enforces_peer_and_mention_caps() {
        let mut shared_key_entries = Vec::new();
        for uid in 1..=17 {
            shared_key_entries.push(make_entry(
                "CapBook",
                uid,
                &["common_tag"],
                "common_group",
                "plain text",
                false,
            ));
        }
        assert!(
            build_book_graph_edges(&shared_key_entries).is_empty(),
            "groups and keys with >16 peers must not emit quadratic edges"
        );

        let mut mention_entries = Vec::new();
        let mut content = String::new();
        for uid in 2..=20 {
            let key = format!("entity_{uid:02}");
            content.push_str(&key);
            content.push(' ');
            mention_entries.push(make_entry("MentionBook", uid, &[&key], "", "target", false));
        }
        mention_entries.insert(
            0,
            make_entry("MentionBook", 1, &["anchor"], "", &content, false),
        );
        let mention_edges = build_book_graph_edges(&mention_entries);
        assert_eq!(mention_edges.len(), 12);
        assert!(
            mention_edges
                .iter()
                .all(|e| e.source_uid == 1 && e.edge_kind == "mentions")
        );
    }
}
