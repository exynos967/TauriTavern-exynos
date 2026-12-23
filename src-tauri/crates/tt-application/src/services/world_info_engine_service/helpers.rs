use std::collections::{BTreeMap, HashMap};

use sha2::{Digest, Sha256};

use crate::errors::ApplicationError;
use tt_contracts::observability::{
    WorldInfoInjectedLevel, WorldInfoRecallSource, WorldInfoRetrievalEntryTraceDto,
    WorldInfoTraceScope, WorldInfoTraceStrategy,
};
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroEngine};
use tt_domain::models::world_info::distill::{estimate_tokens_fast, truncate_to_token_budget};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry, WorldInfoInsertionStrategy};

use super::types::{InjectedWorldEntry, L0_CATALOG_HARD_TOKEN_CAP, L0_DIRECT_ENTRY_LIMIT};

/// Parses `worldinfo:{book}#{uid}` into `(book_name, uid)`.
pub fn parse_worldinfo_ref(entry_ref: &str) -> Result<(String, i64), ApplicationError> {
    let trimmed = entry_ref.trim();
    let rest = trimmed.strip_prefix("worldinfo:").ok_or_else(|| {
        ApplicationError::ValidationError(format!(
            "Invalid worldinfo ref '{entry_ref}': expected 'worldinfo:{{book}}#{{uid}}'"
        ))
    })?;
    let (book, uid_str) = rest.rsplit_once('#').ok_or_else(|| {
        ApplicationError::ValidationError(format!(
            "Invalid worldinfo ref '{entry_ref}': missing '#{{uid}}'"
        ))
    })?;
    if book.is_empty() {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid worldinfo ref '{entry_ref}': empty book name"
        )));
    }
    let uid = uid_str.parse::<i64>().map_err(|_| {
        ApplicationError::ValidationError(format!(
            "Invalid worldinfo ref '{entry_ref}': uid '{uid_str}' is not an integer"
        ))
    })?;
    Ok((book.to_owned(), uid))
}

/// Builds a deterministic L0 catalog strictly bounded by `L0_CATALOG_HARD_TOKEN_CAP` (2,000 tokens).
///
/// - When `entries.len() <= 200`: lists each entry's `l0_line` sorted by `(book_name, uid)`.
/// - When `entries.len() > 200`: aggregates by `(book_name, inclusion_group)` summaries so
///   the model retains full map awareness without blowing up prefix tokens.
pub fn build_l0_catalog(entries: &[&WorldEntry]) -> (String, usize) {
    if entries.is_empty() {
        return (String::new(), 0);
    }

    let mut sorted: Vec<&WorldEntry> = entries.to_vec();
    sorted.sort_by(|a, b| {
        a.book_name
            .cmp(&b.book_name)
            .then_with(|| a.uid.cmp(&b.uid))
    });

    let mut lines = Vec::<String>::new();
    let mut used_tokens = 0usize;

    if sorted.len() <= L0_DIRECT_ENTRY_LIMIT {
        for entry in sorted {
            let line = if entry.l0_line.is_empty() {
                format!(
                    "[{}#{}] {} | ~{} tok",
                    entry.book_name, entry.uid, entry.comment, entry.token_count
                )
            } else {
                entry.l0_line.clone()
            };
            let line_tokens = estimate_tokens_fast(&line) + 1;
            if used_tokens + line_tokens > L0_CATALOG_HARD_TOKEN_CAP {
                break;
            }
            used_tokens += line_tokens;
            lines.push(line);
        }
    } else {
        let mut grouped = BTreeMap::<(&str, &str), Vec<&WorldEntry>>::new();
        for entry in &sorted {
            let group = if entry.inclusion_group.trim().is_empty() {
                "(general)"
            } else {
                entry.inclusion_group.trim()
            };
            grouped
                .entry((entry.book_name.as_str(), group))
                .or_default()
                .push(*entry);
        }
        for ((book, group), members) in grouped {
            let sample_keys: Vec<&str> = members
                .iter()
                .flat_map(|e| e.keys.iter().take(2))
                .map(String::as_str)
                .filter(|k| !k.is_empty())
                .take(8)
                .collect();
            let summary = format!(
                "[{book} / {group}] {} entries | topics: {}",
                members.len(),
                if sample_keys.is_empty() {
                    "(various)".to_string()
                } else {
                    sample_keys.join(", ")
                }
            );
            let clipped = truncate_to_token_budget(&summary, 40);
            let tok = estimate_tokens_fast(&clipped) + 1;
            if used_tokens + tok > L0_CATALOG_HARD_TOKEN_CAP {
                break;
            }
            used_tokens += tok;
            lines.push(clipped);
        }
    }

    (lines.join("\n"), used_tokens)
}

pub(super) fn render_entry_text_tracked(text: &str, macros: &MacroEngine) -> (String, bool) {
    let mut engine = macros.clone();
    engine
        .render_mut_tracked(text, MAX_EXPANDED_TEXT_BYTES)
        .unwrap_or_else(|_| (text.to_owned(), false))
}

pub(super) fn is_local_scope(scope: WorldBookScope) -> bool {
    !matches!(scope, WorldBookScope::Global)
}

pub(super) fn scope_priority(scope: WorldBookScope, strategy: WorldInfoInsertionStrategy) -> u8 {
    match scope {
        WorldBookScope::Chat => 0,
        WorldBookScope::Persona => 1,
        WorldBookScope::Character => match strategy {
            WorldInfoInsertionStrategy::GlobalFirst => 3,
            WorldInfoInsertionStrategy::CharacterFirst | WorldInfoInsertionStrategy::Evenly => 2,
        },
        WorldBookScope::Global => match strategy {
            WorldInfoInsertionStrategy::CharacterFirst => 3,
            WorldInfoInsertionStrategy::GlobalFirst | WorldInfoInsertionStrategy::Evenly => 2,
        },
    }
}

pub(super) fn build_recent_query_text(messages: &[String], last_n: usize) -> String {
    if messages.is_empty() || last_n == 0 {
        return String::new();
    }
    let start = messages.len().saturating_sub(last_n);
    messages[start..]
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn vector_collection_id(book_name: &str) -> String {
    format!("wi:{book_name}")
}

pub(super) fn entry_vector_hash(uid: i64, content_sha256: &str) -> i64 {
    let mut hasher = Sha256::new();
    hasher.update(uid.to_le_bytes());
    hasher.update(content_sha256.as_bytes());
    let digest = hasher.finalize();
    i64::from_le_bytes(digest[..8].try_into().expect("sha256 >= 8 bytes"))
}

pub(super) fn entry_embedding_text(entry: &WorldEntry) -> String {
    let mut parts = Vec::new();
    if !entry.comment.trim().is_empty() {
        parts.push(entry.comment.trim());
    }
    if !entry.keys_text.trim().is_empty() {
        parts.push(entry.keys_text.trim());
    }
    parts.push(entry.content.as_str());
    parts.join("\n")
}

/// Single source of truth for per-entry token budget ceilings and drop diagnostics.
/// Ordinary entries (including short and constant entries) are strictly bounded by
/// `effective_budget`; only entries explicitly flagged `ignore_budget` may relax up to
/// `safety_ceiling.max(effective_budget)`.
pub(super) fn entry_budget_cap(
    ignore_budget: bool,
    effective_budget: usize,
    safety_ceiling: usize,
) -> (usize, &'static str) {
    if ignore_budget {
        (
            safety_ceiling.max(effective_budget),
            "safety_ceiling_exceeded",
        )
    } else {
        (effective_budget, "budget_exceeded")
    }
}

pub(super) fn push_unique_source(
    map: &mut HashMap<usize, Vec<WorldInfoRecallSource>>,
    idx: usize,
    source: WorldInfoRecallSource,
) {
    let list = map.entry(idx).or_default();
    if !list.contains(&source) {
        list.push(source);
    }
}

pub(super) fn record_outlet(outlets: &mut HashMap<String, String>, entry: &WorldEntry, text: &str) {
    if entry.position == 7 && !entry.outlet_name.trim().is_empty() {
        outlets.insert(entry.outlet_name.clone(), text.to_owned());
    }
}

pub(super) fn map_trace_scope(scope: WorldBookScope) -> WorldInfoTraceScope {
    match scope {
        WorldBookScope::Chat => WorldInfoTraceScope::Chat,
        WorldBookScope::Persona => WorldInfoTraceScope::Persona,
        WorldBookScope::Character => WorldInfoTraceScope::Character,
        WorldBookScope::Global => WorldInfoTraceScope::Global,
    }
}

pub(super) fn map_trace_strategy(strategy: WorldInfoInsertionStrategy) -> WorldInfoTraceStrategy {
    match strategy {
        WorldInfoInsertionStrategy::Evenly => WorldInfoTraceStrategy::Evenly,
        WorldInfoInsertionStrategy::CharacterFirst => WorldInfoTraceStrategy::CharacterFirst,
        WorldInfoInsertionStrategy::GlobalFirst => WorldInfoTraceStrategy::GlobalFirst,
    }
}

pub(super) struct TraceEntryInput<'a> {
    pub entry: &'a WorldEntry,
    pub scope: WorldBookScope,
    pub tier: &'a str,
    pub sources: Vec<WorldInfoRecallSource>,
    pub raw_score: f32,
    pub fused_score: f32,
    pub injected_level: WorldInfoInjectedLevel,
    pub tokens: usize,
    pub dropped_reason: Option<&'a str>,
    pub volatile_isolated: bool,
    pub ejs_rolled_back: bool,
}

pub(super) fn build_trace_entry(input: TraceEntryInput<'_>) -> WorldInfoRetrievalEntryTraceDto {
    WorldInfoRetrievalEntryTraceDto {
        book: input.entry.book_name.clone(),
        uid: input.entry.uid,
        comment: input.entry.comment.clone(),
        tier: input.tier.to_string(),
        sources: input.sources,
        raw_score: input.raw_score,
        fused_score: input.fused_score,
        injected_level: input.injected_level,
        tokens: input.tokens,
        dropped_reason: input.dropped_reason.map(str::to_string),
        scope: Some(map_trace_scope(input.scope)),
        volatile_isolated: input.volatile_isolated,
        ejs_rolled_back: input.ejs_rolled_back,
    }
}

/// Orders frozen `StaticPrefix` constant entries with strict book locality:
/// grouped by `(scope_priority, book_rank, book_name)` and preserving each author's
/// native `(position, display_order, uid)` order inside every book block.
pub(super) fn sort_static_constant_entries(
    entries: &mut [InjectedWorldEntry],
    strategy: WorldInfoInsertionStrategy,
) {
    entries.sort_by(|a, b| {
        scope_priority(a.scope, strategy)
            .cmp(&scope_priority(b.scope, strategy))
            .then_with(|| a.book_rank.cmp(&b.book_rank))
            .then_with(|| a.entry.book_name.cmp(&b.entry.book_name))
            .then_with(|| a.entry.position.cmp(&b.entry.position))
            .then_with(|| a.entry.display_order.cmp(&b.entry.display_order))
            .then_with(|| a.entry.uid.cmp(&b.entry.uid))
    });
}

/// Orders `EphemeralTail` entries cleanly decoupled from selection scores:
/// 1. Non-`atDepth` (`position != 4`) entries first, grouped by `(scope_priority, book_rank,
///    book_name)` so entries from the same book/world stay contiguous and preserve author's
///    native `(position, display_order, uid)` order without interleaving unrelated global books.
/// 2. `atDepth` (`position == 4`) entries last (closest to the generation boundary), ordered
///    from deeper depth to `depth == 0` and grouped by `(book_rank, book_name, display_order, uid)`
///    at equal depth.
pub(super) fn sort_ephemeral_dynamic_entries(
    entries: &mut [InjectedWorldEntry],
    strategy: WorldInfoInsertionStrategy,
) {
    entries.sort_by(|a, b| {
        let a_at_depth = u8::from(a.entry.position == 4);
        let b_at_depth = u8::from(b.entry.position == 4);
        a_at_depth.cmp(&b_at_depth).then_with(|| {
            if a_at_depth == 1 {
                // Deeper depth earlier, depth=0 closest to output end; keep same-book entries contiguous.
                b.entry
                    .depth
                    .cmp(&a.entry.depth)
                    .then_with(|| a.book_rank.cmp(&b.book_rank))
                    .then_with(|| a.entry.book_name.cmp(&b.entry.book_name))
                    .then_with(|| a.entry.display_order.cmp(&b.entry.display_order))
                    .then_with(|| a.entry.uid.cmp(&b.entry.uid))
            } else {
                scope_priority(a.scope, strategy)
                    .cmp(&scope_priority(b.scope, strategy))
                    .then_with(|| a.book_rank.cmp(&b.book_rank))
                    .then_with(|| a.entry.book_name.cmp(&b.entry.book_name))
                    .then_with(|| a.entry.position.cmp(&b.entry.position))
                    .then_with(|| a.entry.display_order.cmp(&b.entry.display_order))
                    .then_with(|| a.entry.uid.cmp(&b.entry.uid))
            }
        })
    });
}
