use std::collections::{BTreeMap, HashSet};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, AhoCorasickKind};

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

/// Minimal active entry key metadata used to compute outgoing `mentions` edges without loading
/// unrelated entries' content.
#[derive(Debug, Clone)]
pub struct WorldEntryKeyRef {
    pub uid: i64,
    pub keys: Vec<String>,
}

const SHARED_KEY_EDGE_WEIGHT: f32 = 0.7;
const SAME_GROUP_EDGE_WEIGHT: f32 = 0.5;
const MENTIONS_EDGE_WEIGHT: f32 = 1.0;

const MAX_SHARED_KEY_PEERS: usize = 16;
const MAX_SAME_GROUP_PEERS: usize = 16;
const MAX_MENTION_KEY_TARGETS: usize = 8;
const MAX_MENTIONS_PER_ENTRY: usize = 12;

struct MentionMatcher<'a> {
    keys: Vec<&'a str>,
    targets: Vec<&'a [usize]>,
    automaton: Option<AhoCorasick>,
    seen_gen: Vec<u32>,
    scan_gen: u32,
    matched_ids: Vec<usize>,
}

impl<'a> MentionMatcher<'a> {
    fn from_key_index(by_key: &'a BTreeMap<String, Vec<usize>>, single_pass: bool) -> Self {
        let mut keys = Vec::new();
        let mut targets = Vec::new();
        for (key, target_indices) in by_key {
            if target_indices.len() <= MAX_MENTION_KEY_TARGETS {
                keys.push(key.as_str());
                targets.push(target_indices.as_slice());
            }
        }
        let automaton = if keys.is_empty() {
            None
        } else {
            // Avoid default DFA construction (huge 256-wide transition tables per state):
            // NoncontiguousNFA builds cheaply for single-entry incremental updates, while
            // ContiguousNFA balances build cost and cache locality across full-book scans.
            let kind = if single_pass {
                AhoCorasickKind::NoncontiguousNFA
            } else {
                AhoCorasickKind::ContiguousNFA
            };
            AhoCorasickBuilder::new().kind(Some(kind)).build(&keys).ok()
        };
        let seen_gen = vec![0u32; keys.len()];
        Self {
            keys,
            targets,
            automaton,
            seen_gen,
            scan_gen: 0,
            matched_ids: Vec::new(),
        }
    }

    /// Invokes `on_target(target_idx)` for each deterministic mention target in `content`
    /// (preserving `BTreeMap` key order and `MAX_MENTIONS_PER_ENTRY` cap).
    fn find_mention_targets(
        &mut self,
        content: &str,
        mut is_self: impl FnMut(usize) -> bool,
        mut on_target: impl FnMut(usize),
    ) {
        if self.keys.is_empty() || content.is_empty() {
            return;
        }
        let content_lower = content.to_lowercase();
        let mut linked_targets = HashSet::<usize>::new();

        if let Some(ac) = &self.automaton {
            self.scan_gen = self.scan_gen.wrapping_add(1);
            if self.scan_gen == 0 {
                self.seen_gen.fill(0);
                self.scan_gen = 1;
            }
            let current_gen = self.scan_gen;
            self.matched_ids.clear();
            // `find_overlapping_iter` guarantees short prefixes never shadow longer keys
            // ending at the same or overlapping positions.
            for mat in ac.find_overlapping_iter(&content_lower) {
                let pid = mat.pattern().as_usize();
                if self.seen_gen[pid] != current_gen {
                    self.seen_gen[pid] = current_gen;
                    self.matched_ids.push(pid);
                }
            }
            // Pattern IDs follow `BTreeMap` key order, so sorting restores exact deterministic order.
            self.matched_ids.sort_unstable();

            for &pid in &self.matched_ids {
                if linked_targets.len() >= MAX_MENTIONS_PER_ENTRY {
                    break;
                }
                for &idx_b in self.targets[pid] {
                    if is_self(idx_b) || linked_targets.contains(&idx_b) {
                        continue;
                    }
                    if linked_targets.len() >= MAX_MENTIONS_PER_ENTRY {
                        break;
                    }
                    linked_targets.insert(idx_b);
                    on_target(idx_b);
                }
            }
            return;
        }

        for (key, target_indices) in self.keys.iter().zip(self.targets.iter()) {
            if linked_targets.len() >= MAX_MENTIONS_PER_ENTRY {
                break;
            }
            if !content_lower.contains(*key) {
                continue;
            }
            for &idx_b in *target_indices {
                if is_self(idx_b) || linked_targets.contains(&idx_b) {
                    continue;
                }
                if linked_targets.len() >= MAX_MENTIONS_PER_ENTRY {
                    break;
                }
                linked_targets.insert(idx_b);
                on_target(idx_b);
            }
        }
    }
}

fn index_active_keys<'a>(
    entries: impl Iterator<Item = &'a [String]>,
) -> BTreeMap<String, Vec<usize>> {
    let mut by_key = BTreeMap::<String, Vec<usize>>::new();
    for (idx, keys) in entries.enumerate() {
        for key in keys {
            let norm = key.trim().to_lowercase();
            if norm.chars().count() >= 2 && !norm.starts_with('/') {
                let peers = by_key.entry(norm).or_default();
                if peers.last() != Some(&idx) {
                    peers.push(idx);
                }
            }
        }
    }
    by_key
}

/// Computes deterministic intra-book entity-relation edges (`shared_key`, `same_group`, `mentions`)
/// for active entries. Disabled entries are excluded.
pub fn build_book_graph_edges(entries: &[WorldEntry]) -> Vec<WorldEdge> {
    let active: Vec<&WorldEntry> = entries.iter().filter(|e| !e.disabled).collect();
    if active.is_empty() {
        return Vec::new();
    }

    // Use BTreeMap so key/group iteration and per-entry mention caps stay 100% deterministic.
    let by_key = index_active_keys(active.iter().map(|entry| entry.keys.as_slice()));
    let mut by_group = BTreeMap::<String, Vec<usize>>::new();
    for (idx, entry) in active.iter().enumerate() {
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
    // Single-pass Aho-Corasick matching preserves exact BTreeMap order and per-entry mention caps.
    let mut matcher = MentionMatcher::from_key_index(&by_key, active.len() <= 2);
    for entry_a in &active {
        matcher.find_mention_targets(
            &entry_a.content,
            |idx_b| active[idx_b].uid == entry_a.uid,
            |idx_b| {
                record_edge(entry_a, active[idx_b], "mentions", MENTIONS_EDGE_WEIGHT);
            },
        );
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

/// Computes deterministic outgoing `mentions` edges for the specified active source entries
/// `(source_uid, content)` against all active entries' `(uid, keys)` in `book_name`.
///
/// `active_keys` must be in the same order as [`build_book_graph_edges`] (`ORDER BY id ASC`) so
/// `MAX_MENTIONS_PER_ENTRY` truncation produces identical edges.
pub fn build_book_mention_edges_for_sources(
    book_name: &str,
    active_keys: &[WorldEntryKeyRef],
    sources: &[(i64, &str)],
) -> Vec<WorldEdge> {
    if active_keys.is_empty() || sources.is_empty() {
        return Vec::new();
    }

    let by_key = index_active_keys(active_keys.iter().map(|entry| entry.keys.as_slice()));
    let mut matcher = MentionMatcher::from_key_index(&by_key, sources.len() <= 2);
    let mut deduped = BTreeMap::<(i64, i64), f32>::new();

    for &(source_uid, content) in sources {
        matcher.find_mention_targets(
            content,
            |idx_b| active_keys[idx_b].uid == source_uid,
            |idx_b| {
                let target_uid = active_keys[idx_b].uid;
                if target_uid == source_uid {
                    return;
                }
                deduped
                    .entry((source_uid, target_uid))
                    .and_modify(|existing| *existing = existing.max(MENTIONS_EDGE_WEIGHT))
                    .or_insert(MENTIONS_EDGE_WEIGHT);
            },
        );
    }

    deduped
        .into_iter()
        .map(|((source_uid, target_uid), weight)| WorldEdge {
            source_book: book_name.to_owned(),
            source_uid,
            target_book: book_name.to_owned(),
            target_uid,
            edge_kind: "mentions".to_owned(),
            weight,
        })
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

    #[test]
    fn aho_corasick_overlapping_keys_and_incremental_sources_match_full_graph() {
        use super::{WorldEntryKeyRef, build_book_mention_edges_for_sources};

        let mut entries = vec![
            make_entry(
                "OverlapBook",
                1,
                &["anchor"],
                "grp",
                "Inside the Cathedral of Starlight, a star shines on a cat and Æther.",
                false,
            ),
            make_entry("OverlapBook", 2, &["cat"], "grp", "plain", false),
            make_entry("OverlapBook", 3, &["cathedral"], "", "plain", false),
            make_entry("OverlapBook", 4, &["star"], "", "plain", false),
            make_entry("OverlapBook", 5, &["starlight"], "", "plain", false),
            make_entry("OverlapBook", 6, &["æther"], "", "plain", false),
            make_entry("OverlapBook", 7, &["cathedral"], "", "disabled", true),
        ];
        // Add extra targets whose keys sort lexicographically after "æther" (U+03B1 > U+00E6)
        // to verify deterministic BTreeMap truncation at MAX_MENTIONS_PER_ENTRY (12).
        for uid in 8..=22 {
            let key = format!("α_entity_{uid:02}");
            entries[0].content.push(' ');
            entries[0].content.push_str(&key);
            entries.push(make_entry("OverlapBook", uid, &[&key], "", "plain", false));
        }

        let full_mentions: Vec<WorldEdge> = build_book_graph_edges(&entries)
            .into_iter()
            .filter(|e| e.source_uid == 1 && e.edge_kind == "mentions")
            .collect();

        // Overlapping prefix/superstring keys (cat/cathedral, star/starlight) and Unicode æther
        // must all be detected without shadowing, capped at 12 in strict BTreeMap key order.
        let targets: Vec<i64> = full_mentions.iter().map(|e| e.target_uid).collect();
        assert_eq!(targets.len(), 12);
        for required_uid in [2, 3, 4, 5, 6] {
            assert!(
                targets.contains(&required_uid),
                "expected overlapping/unicode target uid {required_uid} in {targets:?}"
            );
        }
        assert!(!targets.contains(&7), "disabled target must be excluded");

        let active_keys: Vec<WorldEntryKeyRef> = entries
            .iter()
            .filter(|e| !e.disabled)
            .map(|e| WorldEntryKeyRef {
                uid: e.uid,
                keys: e.keys.clone(),
            })
            .collect();
        let incremental = build_book_mention_edges_for_sources(
            "OverlapBook",
            &active_keys,
            &[(1, entries[0].content.as_str())],
        );
        assert_eq!(incremental, full_mentions);
    }

    #[test]
    fn duplicate_uid_entries_skip_self_uid_consistently_under_mention_cap() {
        use super::{WorldEntryKeyRef, build_book_mention_edges_for_sources};

        // Two distinct entries sharing uid=1 reference each other's key (sorting first)
        // plus 12 distinct targets; self-uid targets must never consume the 12-edge cap.
        let mut entry_1a = make_entry("DupBook", 1, &["aaa_self_a"], "", "aaa_self_b", false);
        entry_1a.entry_key = "dup_a".to_owned();
        let mut entry_1b = make_entry("DupBook", 1, &["aaa_self_b"], "", "plain", false);
        entry_1b.entry_key = "dup_b".to_owned();

        let mut entries = vec![entry_1a, entry_1b];
        for uid in 2..=15 {
            let key = format!("target_{uid:02}");
            entries[0].content.push(' ');
            entries[0].content.push_str(&key);
            entries.push(make_entry("DupBook", uid, &[&key], "", "plain", false));
        }

        let full_mentions: Vec<WorldEdge> = build_book_graph_edges(&entries)
            .into_iter()
            .filter(|e| e.source_uid == 1 && e.edge_kind == "mentions")
            .collect();
        let active_keys: Vec<WorldEntryKeyRef> = entries
            .iter()
            .filter(|e| !e.disabled)
            .map(|e| WorldEntryKeyRef {
                uid: e.uid,
                keys: e.keys.clone(),
            })
            .collect();
        let incremental = build_book_mention_edges_for_sources(
            "DupBook",
            &active_keys,
            &[(1, entries[0].content.as_str())],
        );

        assert_eq!(full_mentions.len(), 12);
        assert_eq!(incremental, full_mentions);
        assert!(full_mentions.iter().all(|e| e.target_uid != 1));
    }
}
