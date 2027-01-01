//! Bounded service-instance in-memory cross-turn session snapshot & incremental scene memory
//! strictly for live, stable, persisted `CompilerLlm` adaptive chat turns.
//!
//! Guarantees:
//! - Strict multi-dimensional session isolation (workspace/chat, character/group target, active
//!   speaker, ordered scoped worldbooks, LLM route identity, cache scope suffix).
//! - Cryptographic rolling `(role, content)` chain-digest verification proving an exact immediate
//!   turn continuation without holding historical user/assistant message bodies in memory.
//! - Corpus version invalidation derived from live mounted book manifests & entry header hashes.
//! - Monotonic `(turn_len, start_seq)` concurrency guard so slow/stale turns can never overwrite
//!   newer committed turns, and failed/fallback/reclaimed turns never pollute the store.
//! - Zero cached condition decisions, zero cached rejections, zero reused dynamic EJS text.

use std::collections::{HashMap, HashSet};

use tt_domain::models::world_info::WorldBookScope;
use tt_domain::models::world_info::compiler::CompiledBookManifest;
use tt_domain::models::world_info::distill::sha256_hex;
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::signals::TurnContinuityMode;

/// Hard upper bound on concurrent in-memory chat session snapshots held by one
/// `WorldCompilerService` instance (LRU eviction by `last_access_seq`).
pub(super) const MAX_SESSION_SNAPSHOTS: usize = 64;
/// Maximum number of non-dynamic rendered candidate rows retained per session snapshot.
const MAX_SNAPSHOT_CANDIDATE_LINES: usize = 64;
/// Maximum number of previously active non-dynamic unit IDs retained per session snapshot.
const MAX_SNAPSHOT_ACTIVE_UNITS: usize = 32;
/// Maximum number of intermediate non-user turns allowed between the prior user turn and the
/// current user turn (covers 1 standard assistant reply or up to 4 group-chat assistant replies,
/// while rejecting skipped user turns).
const MAX_INTERMEDIATE_NON_USER_TURNS: usize = 4;

/// Live persisted chat identity passed from `ContextCompilerService` into
/// `WorldCompilerService::plan_world_context_with_evaluator`.
///
/// Must ONLY be populated for stable, non-preview, non-inline, non-rewound, `"normal"`
/// `CompilerLlm` adaptive chat compilations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSessionContext {
    /// Canonical workspace key produced by `workspace_id_for_stable_chat_id`.
    pub workspace_id: String,
    /// Distinct target identifier from `AgentChatRef` (`char:<id>:<file>` or `group:<chat_id>`).
    pub chat_target_id: String,
    /// Active speaking character identity (isolates group-chat speaker switches & character swaps).
    pub speaker_id: String,
    /// Optional explicit cache scope suffix from `CompileChatContextInput`.
    pub cache_scope_suffix: Option<String>,
}

/// Pure numeric-only observability snapshot of `WorldCompilerService`'s in-memory cross-turn
/// session snapshot store. Never contains prompt text, worldbook bodies, or secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnMemoryDiagnosticsSnapshot {
    pub active_sessions: usize,
    pub max_sessions: usize,
    pub lookups: usize,
    pub hits: usize,
    pub misses: usize,
    pub commits: usize,
    pub stale_commit_rejections: usize,
    pub evictions: usize,
    pub total_reused_units: usize,
    pub total_changed_units: usize,
    pub total_scene_hint_units: usize,
    pub budget_hint_drops: usize,
}

/// Structural key verifying that a cached non-dynamic candidate row is 100% unchanged in the
/// current turn (unit identity, content hash, live flags, metadata, AND a digest of every mutable
/// rendered source field — `title`, `compact_text`, `activation_condition`, `trigger_intents`,
/// `entry.disambiguation_hints` — so background offline LLM upgrades that keep `content_sha256`
/// and `book_revision` unchanged NEVER serve stale cached summaries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CandidateRenderKey {
    pub(super) unit_id: String,
    pub(super) content_sha256: String,
    pub(super) token_count: usize,
    pub(super) flags_str: String,
    pub(super) exclusive_group: String,
    pub(super) unit_kind: String,
    pub(super) facet: String,
    pub(super) domain_slot: String,
    pub(super) rendered_source_sha256: String,
}

/// Precomputed rolling `(role, content)` chain digests for the active turn, calculated ONCE
/// outside any global lock so `TurnMemoryStore::lookup_for_turn` performs only O(1) slice lookups
/// and string comparisons while holding the mutex.
#[derive(Debug, Clone)]
pub(super) struct TurnHistoryDigests {
    /// `prefix_digests[n]` is the rolling chain digest of `chat_history[..n]` (`0..=len`).
    pub(super) prefix_digests: Vec<String>,
    /// Prefix length ending immediately after the most recent `"user"` message in `chat_history`
    /// (`1..=chat_history.len()`), or `None` if `chat_history` contains no `"user"` turns.
    pub(super) prev_user_end_len: Option<usize>,
    /// Total turn length including the active turn's `user_input` (`chat_history.len() + 1`).
    pub(super) turn_len: usize,
    /// Rolling chain digest including the active turn's `user_input`.
    pub(super) turn_end_digest: String,
}

/// Non-dynamic candidate row metadata cached for stable ordering and byte-identical reuse.
/// Never stores dynamic EJS entries or chat history text.
#[derive(Debug, Clone)]
pub(super) struct CachedCandidateRow {
    pub(super) unit_id: String,
    pub(super) render_key: Option<CandidateRenderKey>,
    /// Rendered candidate suffix starting right after `"[unit_id] #{idx} "` (i.e.
    /// `"kind/facet/slot ...\n"`), populated ONLY for non-dynamic candidates so line index
    /// `#1..#N` stays accurate while reusing the exact rendered payload verbatim.
    pub(super) rendered_body: Option<String>,
    /// SHA-256 digest of the full emitted candidate line (`"[unit_id] #{idx} ...\n"`), used for
    /// exact local common-prefix measurement without retaining dynamic/history text.
    pub(super) full_line_sha256: String,
    /// Character count of the full emitted candidate line (`"[unit_id] #{idx} ...\n"`).
    pub(super) full_line_chars: usize,
}

/// Non-dynamic rendered prompt prefix captured from a successful Agent turn.
#[derive(Debug, Clone, Default)]
pub(super) struct RenderedPrefixSnapshot {
    pub(super) books_block_sha256: String,
    pub(super) books_block_chars: usize,
    pub(super) candidates_header_sha256: String,
    pub(super) candidates_header_chars: usize,
    pub(super) candidate_rows: Vec<CachedCandidateRow>,
}

/// A source address, not cached text or a previous activation decision.
#[derive(Debug, Clone, Default)]
pub(super) struct ActiveStaticUnit {
    pub(super) entry: super::EntryKey,
    pub(super) unit_id: String,
    pub(super) priority: usize,
}

/// Read-only view returned when a prior session snapshot matches all identity, corpus,
/// continuation, and topic-continuity invariants.
#[derive(Debug, Clone)]
pub(super) struct TurnMemoryLookupHit {
    pub(super) prior_prefix: RenderedPrefixSnapshot,
    pub(super) active_static_units: Vec<ActiveStaticUnit>,
}

#[derive(Debug, Clone)]
pub(super) enum TurnMemoryLookupOutcome {
    Hit(TurnMemoryLookupHit),
    Miss(&'static str),
}

/// Deferred commit handle produced ONLY when an eligible adaptive Agent turn succeeds and renders
/// its final `<scene_brief>`. Committed only after outer history budget enforcement confirms the
/// brief was not reclaimed; dropped silently on error, fallback, or reclamation.
#[derive(Debug, Clone)]
pub struct PendingTurnMemoryCommit {
    session_key: String,
    start_seq: u64,
    turn_len: usize,
    turn_end_digest: String,
    corpus_fingerprint: String,
    rendered_prefix: RenderedPrefixSnapshot,
    active_static_units: Vec<ActiveStaticUnit>,
}

impl PendingTurnMemoryCommit {
    #[cfg(test)]
    pub(crate) fn test_stub(session_key: &str, start_seq: u64) -> Self {
        Self {
            session_key: session_key.to_string(),
            start_seq,
            turn_len: 1,
            turn_end_digest: "digest-stub".to_string(),
            corpus_fingerprint: "fp-stub".to_string(),
            rendered_prefix: RenderedPrefixSnapshot::default(),
            active_static_units: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct TurnSessionSnapshot {
    start_seq: u64,
    last_access_seq: u64,
    turn_len: usize,
    turn_end_digest: String,
    corpus_fingerprint: String,
    rendered_prefix: RenderedPrefixSnapshot,
    active_static_units: Vec<ActiveStaticUnit>,
}

/// Bounded in-memory cross-turn session snapshot store owned by `WorldCompilerService`.
#[derive(Debug)]
pub(crate) struct TurnMemoryStore {
    max_sessions: usize,
    next_seq: u64,
    snapshots: HashMap<String, TurnSessionSnapshot>,
    lookups: usize,
    hits: usize,
    misses: usize,
    commits: usize,
    stale_commit_rejections: usize,
    evictions: usize,
    total_reused_units: usize,
    total_changed_units: usize,
    total_scene_hint_units: usize,
    budget_hint_drops: usize,
}

impl Default for TurnMemoryStore {
    fn default() -> Self {
        Self::new(MAX_SESSION_SNAPSHOTS)
    }
}

impl TurnMemoryStore {
    pub(crate) fn new(max_sessions: usize) -> Self {
        Self {
            max_sessions: max_sessions.max(1),
            next_seq: 0,
            snapshots: HashMap::new(),
            lookups: 0,
            hits: 0,
            misses: 0,
            commits: 0,
            stale_commit_rejections: 0,
            evictions: 0,
            total_reused_units: 0,
            total_changed_units: 0,
            total_scene_hint_units: 0,
            budget_hint_drops: 0,
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1).max(1);
        self.next_seq
    }

    #[cfg(test)]
    pub(crate) fn allocate_turn_start_seq(&mut self) -> u64 {
        self.alloc_seq()
    }

    pub(super) fn lookup_for_turn(
        &mut self,
        session_key: &str,
        start_seq: u64,
        history_digests: &TurnHistoryDigests,
        corpus_fingerprint: &str,
        turn_mode: TurnContinuityMode,
    ) -> TurnMemoryLookupOutcome {
        self.lookups = self.lookups.saturating_add(1);

        if turn_mode == TurnContinuityMode::TopicPivot {
            self.misses = self.misses.saturating_add(1);
            return TurnMemoryLookupOutcome::Miss("topic_pivot");
        }

        let Some(existing) = self.snapshots.get(session_key).cloned() else {
            self.misses = self.misses.saturating_add(1);
            return TurnMemoryLookupOutcome::Miss("no_prior_snapshot");
        };

        // If a newer turn (with a strictly larger or equal pre-allocated ticket) has ALREADY
        // committed before this slower earlier turn reached lookup, treat this turn as stale so
        // it never reuses a future turn's snapshot (and its eventual commit will also be rejected).
        if start_seq > 0 && existing.start_seq >= start_seq {
            self.misses = self.misses.saturating_add(1);
            return TurnMemoryLookupOutcome::Miss("stale_turn");
        }

        if existing.corpus_fingerprint != corpus_fingerprint {
            self.misses = self.misses.saturating_add(1);
            return TurnMemoryLookupOutcome::Miss("corpus_changed");
        }

        if existing.turn_end_digest == history_digests.turn_end_digest {
            self.misses = self.misses.saturating_add(1);
            return TurnMemoryLookupOutcome::Miss("duplicate_turn");
        }

        // Strict lock-free continuation proof using precomputed single-pass `history_digests`:
        // 1. `history_len >= existing.turn_len` (rejects rerolls, edits of the prior turn, and
        //    historical rewinds where `history_len < existing.turn_len`).
        // 2. `prev_user_end_len == Some(existing.turn_len)` (proves ZERO `"user"` turns intervened
        //    between the prior committed turn and the active turn, and that `existing.turn_len`
        //    ended on that exact prior `"user"` turn) AND at most `MAX_INTERMEDIATE_NON_USER_TURNS`
        //    non-user replies followed it.
        // 3. `prefix_digests[existing.turn_len] == existing.turn_end_digest` (O(1) comparison
        //    proving every earlier `(role, content)` message is byte-for-byte unchanged).
        let history_len = history_digests.prefix_digests.len().saturating_sub(1);
        if history_len < existing.turn_len {
            self.misses = self.misses.saturating_add(1);
            return TurnMemoryLookupOutcome::Miss("reroll_or_rewind");
        }

        let intervening_count = history_len.saturating_sub(existing.turn_len);
        if intervening_count > MAX_INTERMEDIATE_NON_USER_TURNS
            || history_digests.prev_user_end_len != Some(existing.turn_len)
        {
            self.misses = self.misses.saturating_add(1);
            return TurnMemoryLookupOutcome::Miss("skipped_turn");
        }

        if history_digests
            .prefix_digests
            .get(existing.turn_len)
            .is_none_or(|digest| digest != &existing.turn_end_digest)
        {
            self.misses = self.misses.saturating_add(1);
            return TurnMemoryLookupOutcome::Miss("history_mismatch");
        }

        let access_seq = self.alloc_seq();
        if let Some(slot) = self.snapshots.get_mut(session_key) {
            slot.last_access_seq = access_seq;
        }
        self.hits = self.hits.saturating_add(1);
        TurnMemoryLookupOutcome::Hit(TurnMemoryLookupHit {
            prior_prefix: existing.rendered_prefix,
            active_static_units: existing.active_static_units,
        })
    }

    pub(super) fn record_turn_metrics(
        &mut self,
        reused_units: usize,
        changed_units: usize,
        scene_hint_units: usize,
        budget_hint_dropped: bool,
    ) {
        self.total_reused_units = self.total_reused_units.saturating_add(reused_units);
        self.total_changed_units = self.total_changed_units.saturating_add(changed_units);
        self.total_scene_hint_units = self.total_scene_hint_units.saturating_add(scene_hint_units);
        if budget_hint_dropped {
            self.budget_hint_drops = self.budget_hint_drops.saturating_add(1);
        }
    }

    /// Drops all in-memory cross-turn snapshots after external data mutations (such as ttsync
    /// pull or archive restore) while keeping monotonic diagnostics counters intact.
    pub(crate) fn clear_snapshots(&mut self) {
        self.snapshots.clear();
    }

    #[cfg(test)]
    pub(crate) fn seed_test_snapshot(&mut self, session_key: &str) {
        let access_seq = self.alloc_seq();
        self.snapshots.insert(
            session_key.to_string(),
            TurnSessionSnapshot {
                start_seq: access_seq,
                last_access_seq: access_seq,
                turn_len: 1,
                turn_end_digest: "test-digest".to_string(),
                corpus_fingerprint: "test-corpus".to_string(),
                rendered_prefix: RenderedPrefixSnapshot::default(),
                active_static_units: Vec::new(),
            },
        );
    }

    pub(crate) fn commit(&mut self, pending: PendingTurnMemoryCommit) -> bool {
        if let Some(existing) = self.snapshots.get(&pending.session_key)
            && existing.start_seq >= pending.start_seq
        {
            self.stale_commit_rejections = self.stale_commit_rejections.saturating_add(1);
            return false;
        }

        let access_seq = self.alloc_seq();
        if !self.snapshots.contains_key(&pending.session_key)
            && self.snapshots.len() >= self.max_sessions
            && let Some(evict_key) = self
                .snapshots
                .iter()
                .min_by_key(|(_, snap)| snap.last_access_seq)
                .map(|(k, _)| k.clone())
        {
            self.snapshots.remove(&evict_key);
            self.evictions = self.evictions.saturating_add(1);
        }

        let mut candidate_rows = pending.rendered_prefix.candidate_rows;
        candidate_rows.truncate(MAX_SNAPSHOT_CANDIDATE_LINES);
        let mut active_static_units = pending.active_static_units;
        active_static_units.sort_by_key(|unit| std::cmp::Reverse(unit.priority));
        active_static_units.truncate(MAX_SNAPSHOT_ACTIVE_UNITS);

        self.snapshots.insert(
            pending.session_key,
            TurnSessionSnapshot {
                start_seq: pending.start_seq,
                last_access_seq: access_seq,
                turn_len: pending.turn_len,
                turn_end_digest: pending.turn_end_digest,
                corpus_fingerprint: pending.corpus_fingerprint,
                rendered_prefix: RenderedPrefixSnapshot {
                    books_block_sha256: pending.rendered_prefix.books_block_sha256,
                    books_block_chars: pending.rendered_prefix.books_block_chars,
                    candidates_header_sha256: pending.rendered_prefix.candidates_header_sha256,
                    candidates_header_chars: pending.rendered_prefix.candidates_header_chars,
                    candidate_rows,
                },
                active_static_units,
            },
        );
        self.commits = self.commits.saturating_add(1);
        true
    }

    pub(crate) fn snapshot(&self) -> TurnMemoryDiagnosticsSnapshot {
        TurnMemoryDiagnosticsSnapshot {
            active_sessions: self.snapshots.len(),
            max_sessions: self.max_sessions,
            lookups: self.lookups,
            hits: self.hits,
            misses: self.misses,
            commits: self.commits,
            stale_commit_rejections: self.stale_commit_rejections,
            evictions: self.evictions,
            total_reused_units: self.total_reused_units,
            total_changed_units: self.total_changed_units,
            total_scene_hint_units: self.total_scene_hint_units,
            budget_hint_drops: self.budget_hint_drops,
        }
    }
}

pub(super) fn build_pending_turn_memory_commit(
    session_key: String,
    start_seq: u64,
    turn_len: usize,
    turn_end_digest: String,
    corpus_fingerprint: String,
    rendered_prefix: RenderedPrefixSnapshot,
    active_static_units: Vec<ActiveStaticUnit>,
) -> PendingTurnMemoryCommit {
    PendingTurnMemoryCommit {
        session_key,
        start_seq,
        turn_len,
        turn_end_digest,
        corpus_fingerprint,
        rendered_prefix,
        active_static_units,
    }
}

/// Derives a collision-resistant, secret-free session isolation key combining workspace identity,
/// character/group target, active speaker, ordered scoped worldbooks, LLM route identity, and
/// cache scope suffix.
pub(super) fn compute_session_key(
    ctx: &TurnSessionContext,
    scoped_books: &[(WorldBookScope, String)],
    route_identity: &str,
) -> String {
    let mut canonical = String::with_capacity(256);
    canonical.push_str("wc_turn_session_v1|ws=");
    canonical.push_str(ctx.workspace_id.trim());
    canonical.push_str("|target=");
    canonical.push_str(ctx.chat_target_id.trim());
    canonical.push_str("|speaker=");
    canonical.push_str(ctx.speaker_id.trim());
    canonical.push_str("|route=");
    canonical.push_str(route_identity.trim());
    if let Some(suffix) = ctx
        .cache_scope_suffix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        canonical.push_str("|scope_suffix=");
        canonical.push_str(suffix);
    }
    canonical.push_str("|books=");
    for (scope, book) in scoped_books {
        let scope_tag = match scope {
            WorldBookScope::Chat => "chat",
            WorldBookScope::Character => "char",
            WorldBookScope::Persona => "persona",
            WorldBookScope::Global => "global",
        };
        canonical.push_str(scope_tag);
        canonical.push(':');
        canonical.push_str(book.trim());
        canonical.push(';');
    }
    sha256_hex(&canonical)
}

/// Computes all rolling `(role, content)` chain prefix digests AND the active turn's end digest
/// in ONE single linear pass outside any mutex, without retaining message bodies.
pub(super) fn compute_turn_history_digests(
    chat_history: &[(String, String)],
    user_input: &str,
) -> TurnHistoryDigests {
    let mut acc = sha256_hex("wc_turn_chain_v1");
    let mut prefix_digests = Vec::<String>::with_capacity(chat_history.len().saturating_add(1));
    prefix_digests.push(acc.clone());
    let mut prev_user_end_len = None;

    for (idx, (role, content)) in chat_history.iter().enumerate() {
        let role_norm = role.trim().to_ascii_lowercase();
        let content_digest = sha256_hex(content);
        acc = sha256_hex(&format!(
            "{acc}|{role_norm}|{}|{content_digest}",
            content.len()
        ));
        if role_norm == "user" {
            prev_user_end_len = Some(idx + 1);
        }
        prefix_digests.push(acc.clone());
    }

    let user_digest = sha256_hex(user_input);
    let turn_end_digest = sha256_hex(&format!("{acc}|user|{}|{user_digest}", user_input.len()));
    TurnHistoryDigests {
        prefix_digests,
        prev_user_end_len,
        turn_len: chat_history.len().saturating_add(1),
        turn_end_digest,
    }
}

/// Computes a corpus version fingerprint strictly from already-loaded Step 0/1 manifests & live
/// entry headers (zero extra repository reads) so any book swap, entry edit, key/comment edit,
/// disable toggle, or revision bump cleanly invalidates prior turn snapshots.
pub(super) fn compute_corpus_fingerprint(
    scoped_books: &[(WorldBookScope, String)],
    manifests: &[CompiledBookManifest],
    live_headers: &[WorldEntryHeader],
) -> String {
    let mut canonical = String::with_capacity(512);
    canonical.push_str("wc_corpus_fp_v1");

    let mut manifest_rows: Vec<(&str, i64, &str, &str)> = manifests
        .iter()
        .map(|m| {
            (
                m.book_name.as_str(),
                m.book_revision,
                m.book_role.as_str(),
                m.domain_summary.as_str(),
            )
        })
        .collect();
    manifest_rows.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
    for (book, rev, role, summary) in manifest_rows {
        canonical.push_str("|m:");
        canonical.push_str(book);
        canonical.push(':');
        canonical.push_str(&rev.to_string());
        canonical.push(':');
        canonical.push_str(role);
        canonical.push(':');
        canonical.push_str(&sha256_hex(summary)[..16]);
    }

    let mounted: HashSet<&str> = scoped_books.iter().map(|(_, b)| b.as_str()).collect();
    let mut header_rows: Vec<(&str, i64, bool, bool, &str, String)> = live_headers
        .iter()
        .filter(|h| mounted.contains(h.book_name.as_str()))
        .map(|h| {
            let mut key_sig = String::new();
            for k in &h.keys {
                key_sig.push_str(k);
                key_sig.push('\u{1f}');
            }
            for k in &h.secondary_keys {
                key_sig.push_str(k);
                key_sig.push('\u{1e}');
            }
            key_sig.push_str(&h.comment);
            (
                h.book_name.as_str(),
                h.uid,
                h.disabled,
                h.constant,
                h.content_sha256.as_str(),
                sha256_hex(&key_sig)[..16].to_string(),
            )
        })
        .collect();
    header_rows.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
    for (book, uid, disabled, constant, sha, meta_hash) in header_rows {
        canonical.push_str("|h:");
        canonical.push_str(book);
        canonical.push('#');
        canonical.push_str(&uid.to_string());
        canonical.push(':');
        canonical.push(if disabled { '1' } else { '0' });
        canonical.push(if constant { '1' } else { '0' });
        canonical.push(':');
        canonical.push_str(&sha[..sha.len().min(16)]);
        canonical.push(':');
        canonical.push_str(&meta_hash);
    }

    sha256_hex(&canonical)
}

/// Computes exact leading shared character count across the static prefix sections (`BOOKS:` +
/// `CANDIDATES (N):` + leading unchanged candidate lines) using only section/line SHA-256 digests
/// and lengths (zero retained history text).
pub(super) fn compute_common_prefix_chars(
    prev: &RenderedPrefixSnapshot,
    cur: &RenderedPrefixSnapshot,
) -> usize {
    let mut shared = 0usize;
    if prev.books_block_chars > 0 || cur.books_block_chars > 0 {
        if prev.books_block_sha256 != cur.books_block_sha256 {
            return 0;
        }
        shared = shared.saturating_add(cur.books_block_chars);
    }
    if prev.candidates_header_sha256 != cur.candidates_header_sha256 {
        return shared;
    }
    shared = shared.saturating_add(cur.candidates_header_chars);

    for (p, c) in prev.candidate_rows.iter().zip(cur.candidate_rows.iter()) {
        if p.full_line_sha256 == c.full_line_sha256 {
            shared = shared.saturating_add(c.full_line_chars);
        } else {
            break;
        }
    }
    shared
}
