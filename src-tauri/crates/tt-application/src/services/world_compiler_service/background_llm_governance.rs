//! Runtime cost governance for automatic background offline LLM compilation.
//!
//! Enforces four invariants strictly for automatic background LLM upgrades without
//! affecting foreground chat latency, local compilation, read-only previews, manual
//! `compile_books` calls, or persisted `LlmCompiled` caches:
//! 1. Per-`(book, uid, content_fingerprint, model_route)` failure isolation with
//!    exponential backoff and bounded retry attempts (auto-recovers on content edit
//!    or model-route switch; cannot be bypassed when sibling entries in the same book
//!    are scheduled).
//! 2. Bounded in-memory reuse of already-succeeded LLM batches so partial failures or
//!    budget deferrals do not re-bill identical completed batches.
//! 3. Independent bounded per-run and rolling-window call & token budgets completely
//!    decoupled from online Agent budgets. Pre-flight reservation always covers
//!    `estimated_prompt_tokens + request.max_tokens` (matching the full outbound completion
//!    limit so completion tokens never overshoot the reservation); when an entry does not
//!    fit, it is cleanly deferred without calling the LLM and NEVER counted as a failure or
//!    backoff trigger. Because pre-flight prompt tokens are estimated via
//!    `estimate_tokens_fast`, token budgets are local governance approximations rather than
//!    exact upstream billing hard caps.
//! 4. Safe numeric usage diagnostics that never record entry bodies, raw prompts,
//!    LLM response previews, or credentials/secrets, explicitly separating provider-
//!    reported tokens from `estimate_tokens_fast` fallback estimates.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::compiler::{
    CompiledEntryBundle, CompiledEntryRecord, compute_entry_compile_fingerprint,
};
use tt_domain::models::world_info::distill::sha256_hex;
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::now_epoch_ms;
use super::offline_compiler::LlmCompileOutput;

pub const DEFAULT_BG_LLM_MAX_ENTRY_ATTEMPTS: u32 = 3;
pub const DEFAULT_BG_LLM_BASE_BACKOFF_MS: i64 = 60_000;
pub const DEFAULT_BG_LLM_MAX_BACKOFF_MS: i64 = 15 * 60_000;
pub const DEFAULT_BG_LLM_MAX_CALLS_PER_RUN: usize = 8;
pub const DEFAULT_BG_LLM_MAX_TOKENS_PER_RUN: usize = 32_000;
pub const DEFAULT_BG_LLM_WINDOW_MS: i64 = 10 * 60_000;
pub const DEFAULT_BG_LLM_MAX_CALLS_PER_WINDOW: usize = 24;
pub const DEFAULT_BG_LLM_MAX_TOKENS_PER_WINDOW: usize = 96_000;
pub const DEFAULT_BG_LLM_MAX_TRACKED_FAILURES: usize = 2_048;
pub const DEFAULT_BG_LLM_MAX_CACHED_BATCHES: usize = 128;
pub const DEFAULT_BG_LLM_MAX_CACHED_BATCH_BYTES: usize = 2 * 1024 * 1024;

/// Configuration governing automatic background offline LLM semantic compilation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundLlmGovernanceConfig {
    /// Maximum automatic failure attempts per `(book, uid, content_fingerprint, model_route)`
    /// before quarantining that exact key until content or model route changes.
    pub max_entry_attempts: u32,
    /// Initial failure backoff duration in milliseconds (doubles on each retry up to `max_backoff_ms`).
    pub base_backoff_ms: i64,
    /// Upper bound on failure backoff duration in milliseconds.
    pub max_backoff_ms: i64,
    /// Maximum LLM batch calls allowed in a single automatic background compile run.
    pub max_calls_per_run: usize,
    /// Maximum total tokens (reported, or estimated when unreported) allowed in a single run.
    ///
    /// Pre-flight checks reserve `estimated_prompt_tokens + request.max_tokens`; because
    /// prompt estimation (`estimate_tokens_fast`) can differ from an upstream provider's
    /// tokenizer, this cap is a local governance approximation rather than an exact upstream
    /// billing hard cap.
    pub max_tokens_per_run: usize,
    /// Rolling budget accounting window length in milliseconds.
    pub window_ms: i64,
    /// Maximum LLM batch calls allowed across the rolling window.
    pub max_calls_per_window: usize,
    /// Maximum total tokens allowed across the rolling window (local approximation; see
    /// `max_tokens_per_run`).
    pub max_tokens_per_window: usize,
    /// Maximum number of failure-tracking entries retained in memory.
    pub max_tracked_failure_entries: usize,
    /// Maximum number of succeeded LLM batches retained in the bounded reuse cache.
    pub max_cached_batches: usize,
    /// Approximate memory byte cap for the bounded succeeded-batch reuse cache.
    pub max_cached_batch_bytes: usize,
}

impl Default for BackgroundLlmGovernanceConfig {
    fn default() -> Self {
        Self {
            max_entry_attempts: DEFAULT_BG_LLM_MAX_ENTRY_ATTEMPTS,
            base_backoff_ms: DEFAULT_BG_LLM_BASE_BACKOFF_MS,
            max_backoff_ms: DEFAULT_BG_LLM_MAX_BACKOFF_MS,
            max_calls_per_run: DEFAULT_BG_LLM_MAX_CALLS_PER_RUN,
            max_tokens_per_run: DEFAULT_BG_LLM_MAX_TOKENS_PER_RUN,
            window_ms: DEFAULT_BG_LLM_WINDOW_MS,
            max_calls_per_window: DEFAULT_BG_LLM_MAX_CALLS_PER_WINDOW,
            max_tokens_per_window: DEFAULT_BG_LLM_MAX_TOKENS_PER_WINDOW,
            max_tracked_failure_entries: DEFAULT_BG_LLM_MAX_TRACKED_FAILURES,
            max_cached_batches: DEFAULT_BG_LLM_MAX_CACHED_BATCHES,
            max_cached_batch_bytes: DEFAULT_BG_LLM_MAX_CACHED_BATCH_BYTES,
        }
    }
}

/// Safe, numeric-only usage and governance snapshot for automatic background LLM compilation.
///
/// Explicitly separates provider-reported token counts from `estimate_tokens_fast` fallback
/// estimates (`estimated_*_tokens`) and never stores entry prose, prompts, outputs, or secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackgroundLlmGovernanceSnapshot {
    pub total_llm_calls: usize,
    pub total_succeeded_entries: usize,
    pub total_failed_entries: usize,
    pub total_skipped_cooldown: usize,
    pub total_skipped_quarantined: usize,
    pub total_deferred_budget_entries: usize,
    pub total_deferred_budget_batches: usize,
    pub total_batch_cache_hits: usize,
    pub active_batch_cache_entries: usize,
    pub active_batch_cache_bytes: usize,
    pub active_failure_entries: usize,
    pub active_quarantined_entries: usize,
    /// Prompt tokens reported verbatim by the upstream LLM provider.
    pub reported_prompt_tokens: usize,
    /// Completion tokens reported verbatim by the upstream LLM provider.
    pub reported_completion_tokens: usize,
    /// Prompt tokens filled by `estimate_tokens_fast` when upstream omitted usage or errored.
    pub estimated_prompt_tokens: usize,
    /// Completion tokens filled by `estimate_tokens_fast` when upstream omitted usage.
    pub estimated_completion_tokens: usize,
    /// Total tokens charged against background budgets (reported + estimated fallback).
    pub total_budget_tokens_charged: usize,
    /// `true` if any portion of `total_budget_tokens_charged` relied on estimated tokens.
    pub accounting_has_estimates: bool,
    pub window_calls_used: usize,
    pub window_calls_limit: usize,
    pub window_tokens_used: usize,
    pub window_tokens_limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct BackgroundEntryKey {
    pub(super) book_name: String,
    pub(super) uid: i64,
    pub(super) content_fingerprint: String,
    pub(super) model_route: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct BatchSuccessCacheKey {
    pub(super) entry_key: BackgroundEntryKey,
    pub(super) batch_index: usize,
    pub(super) total_batches: usize,
    pub(super) request_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackgroundEntryGate {
    Allow,
    SkipCooldown,
    SkipQuarantined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackgroundBudgetDeferral {
    RunCalls {
        used: usize,
        limit: usize,
    },
    RunTokens {
        used: usize,
        needed: usize,
        limit: usize,
    },
    WindowCalls {
        used: usize,
        limit: usize,
    },
    WindowTokens {
        used: usize,
        needed: usize,
        limit: usize,
    },
}

impl BackgroundBudgetDeferral {
    pub(super) fn safe_reason(&self) -> String {
        match *self {
            Self::RunCalls { used, limit } => format!("run_calls_cap({used}/{limit})"),
            Self::RunTokens {
                used,
                needed,
                limit,
            } => format!("run_tokens_cap(used={used}+reserve={needed}>{limit})"),
            Self::WindowCalls { used, limit } => format!("window_calls_cap({used}/{limit})"),
            Self::WindowTokens {
                used,
                needed,
                limit,
            } => format!("window_tokens_cap(used={used}+reserve={needed}>{limit})"),
        }
    }
}

#[derive(Debug, Clone)]
struct EntryFailureRecord {
    failures: u32,
    next_retry_at_ms: i64,
    quarantined: bool,
    last_updated_seq: u64,
}

#[derive(Debug, Clone)]
struct CachedBatchEntry {
    output: LlmCompileOutput,
    approx_bytes: usize,
    last_used_seq: u64,
}

#[derive(Debug, Clone, Copy)]
struct WindowUsageEvent {
    at_ms: i64,
    calls: usize,
    tokens: usize,
}

#[derive(Debug, Default)]
struct GovernanceInner {
    seq: u64,
    failure_records: HashMap<BackgroundEntryKey, EntryFailureRecord>,
    batch_cache: HashMap<BatchSuccessCacheKey, CachedBatchEntry>,
    batch_cache_bytes: usize,
    window_events: VecDeque<WindowUsageEvent>,
    window_calls_committed: usize,
    window_tokens_committed: usize,
    window_calls_reserved: usize,
    window_tokens_reserved: usize,
    total_llm_calls: usize,
    total_succeeded_entries: usize,
    total_failed_entries: usize,
    total_skipped_cooldown: usize,
    total_skipped_quarantined: usize,
    total_deferred_budget_entries: usize,
    total_deferred_budget_batches: usize,
    total_batch_cache_hits: usize,
    reported_prompt_tokens: usize,
    reported_completion_tokens: usize,
    estimated_prompt_tokens: usize,
    estimated_completion_tokens: usize,
    total_budget_tokens_charged: usize,
}

impl GovernanceInner {
    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1).max(1);
        self.seq
    }

    fn prune_window(&mut self, now_ms: i64, window_ms: i64) {
        if window_ms <= 0 {
            self.window_events.clear();
            self.window_calls_committed = 0;
            self.window_tokens_committed = 0;
            return;
        }
        let cutoff = now_ms.saturating_sub(window_ms);
        while let Some(front) = self.window_events.front() {
            if front.at_ms <= cutoff {
                let evicted = self.window_events.pop_front().expect("checked front");
                self.window_calls_committed =
                    self.window_calls_committed.saturating_sub(evicted.calls);
                self.window_tokens_committed =
                    self.window_tokens_committed.saturating_sub(evicted.tokens);
            } else {
                break;
            }
        }
    }

    fn evict_failure_records_if_needed(&mut self, cap: usize) {
        if cap == 0 {
            self.failure_records.clear();
            return;
        }
        while self.failure_records.len() > cap {
            let oldest_key = self
                .failure_records
                .iter()
                .min_by_key(|(_, rec)| rec.last_updated_seq)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest_key {
                self.failure_records.remove(&key);
            } else {
                break;
            }
        }
    }

    fn evict_batch_cache_if_needed(&mut self, max_entries: usize, max_bytes: usize) {
        if max_entries == 0 || max_bytes == 0 {
            self.batch_cache.clear();
            self.batch_cache_bytes = 0;
            return;
        }
        while self.batch_cache.len() > max_entries || self.batch_cache_bytes > max_bytes {
            let oldest_key = self
                .batch_cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_seq)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest_key {
                if let Some(removed) = self.batch_cache.remove(&key) {
                    self.batch_cache_bytes =
                        self.batch_cache_bytes.saturating_sub(removed.approx_bytes);
                }
            } else {
                break;
            }
        }
    }

    fn remove_batch_cache_for_entry(&mut self, entry_key: &BackgroundEntryKey) {
        let mut removed_bytes = 0usize;
        self.batch_cache.retain(|k, v| {
            if &k.entry_key == entry_key {
                removed_bytes = removed_bytes.saturating_add(v.approx_bytes);
                false
            } else {
                true
            }
        });
        self.batch_cache_bytes = self.batch_cache_bytes.saturating_sub(removed_bytes);
    }

    fn remove_state_for_book_uid(&mut self, book_name: &str, uid: i64) {
        self.failure_records
            .retain(|k, _| !(k.book_name == book_name && k.uid == uid));
        let mut removed_bytes = 0usize;
        self.batch_cache.retain(|k, v| {
            if k.entry_key.book_name == book_name && k.entry_key.uid == uid {
                removed_bytes = removed_bytes.saturating_add(v.approx_bytes);
                false
            } else {
                true
            }
        });
        self.batch_cache_bytes = self.batch_cache_bytes.saturating_sub(removed_bytes);
    }
}

pub(crate) type BackgroundLlmClockFn = dyn Fn() -> i64 + Send + Sync;

/// Service-scoped governance state shared across all chat turns on a `WorldCompilerService`.
pub(super) struct BackgroundLlmGovernanceState {
    config: BackgroundLlmGovernanceConfig,
    clock: Arc<BackgroundLlmClockFn>,
    inner: Mutex<GovernanceInner>,
}

impl Default for BackgroundLlmGovernanceState {
    fn default() -> Self {
        Self::new(BackgroundLlmGovernanceConfig::default())
    }
}

impl BackgroundLlmGovernanceState {
    pub(super) fn new(config: BackgroundLlmGovernanceConfig) -> Self {
        Self {
            config,
            clock: Arc::new(now_epoch_ms),
            inner: Mutex::new(GovernanceInner::default()),
        }
    }

    #[cfg(test)]
    pub(super) fn with_clock(
        config: BackgroundLlmGovernanceConfig,
        clock: Arc<BackgroundLlmClockFn>,
    ) -> Self {
        Self {
            config,
            clock,
            inner: Mutex::new(GovernanceInner::default()),
        }
    }

    pub(super) fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    pub(super) fn begin_run(self: &Arc<Self>, model_route: String) -> BackgroundRunGovernance {
        BackgroundRunGovernance {
            state: Arc::clone(self),
            model_route,
            run_budget: Arc::new(Mutex::new(RunBudgetTracker::default())),
        }
    }

    pub(super) fn check_entry_gate(
        &self,
        key: &BackgroundEntryKey,
        now_ms: i64,
    ) -> BackgroundEntryGate {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(rec) = inner.failure_records.get(key) else {
            return BackgroundEntryGate::Allow;
        };
        if rec.quarantined {
            return BackgroundEntryGate::SkipQuarantined;
        }
        if now_ms < rec.next_retry_at_ms {
            return BackgroundEntryGate::SkipCooldown;
        }
        BackgroundEntryGate::Allow
    }

    /// Returns `Ok(())` if the per-run and rolling-window budgets still have call capacity and
    /// enough token headroom for at least `min_required_tokens` (e.g. a batch's outbound
    /// `request.max_tokens`), or `Err(BackgroundBudgetDeferral)` when scheduling a new
    /// background run would immediately exceed limits.
    pub(super) fn check_window_capacity(
        &self,
        now_ms: i64,
        min_required_tokens: usize,
    ) -> Result<(), BackgroundBudgetDeferral> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.prune_window(now_ms, self.config.window_ms);
        let calls_used = inner
            .window_calls_committed
            .saturating_add(inner.window_calls_reserved);
        if self.config.max_calls_per_run == 0 {
            return Err(BackgroundBudgetDeferral::RunCalls { used: 0, limit: 0 });
        }
        let min_tokens = min_required_tokens.max(1);
        if self.config.max_tokens_per_run < min_tokens {
            return Err(BackgroundBudgetDeferral::RunTokens {
                used: 0,
                needed: min_tokens,
                limit: self.config.max_tokens_per_run,
            });
        }
        if calls_used >= self.config.max_calls_per_window {
            return Err(BackgroundBudgetDeferral::WindowCalls {
                used: calls_used,
                limit: self.config.max_calls_per_window,
            });
        }
        let tokens_used = inner
            .window_tokens_committed
            .saturating_add(inner.window_tokens_reserved);
        if tokens_used.saturating_add(min_tokens) > self.config.max_tokens_per_window {
            return Err(BackgroundBudgetDeferral::WindowTokens {
                used: tokens_used,
                needed: min_tokens,
                limit: self.config.max_tokens_per_window,
            });
        }
        Ok(())
    }

    pub(super) fn record_skipped_cooldown(&self, count: usize) {
        if count == 0 {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.total_skipped_cooldown = inner.total_skipped_cooldown.saturating_add(count);
    }

    pub(super) fn record_skipped_quarantined(&self, count: usize) {
        if count == 0 {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.total_skipped_quarantined = inner.total_skipped_quarantined.saturating_add(count);
    }

    pub(super) fn record_deferred_budget_entries(&self, count: usize) {
        if count == 0 {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.total_deferred_budget_entries =
            inner.total_deferred_budget_entries.saturating_add(count);
    }

    /// Clears stale automatic failure state and cached batches after a manual or automatic
    /// compile successfully persists `LlmCompiled` IR for `(book_name, uid)`.
    pub(super) fn clear_entry_state_for_book_uid(&self, book_name: &str, uid: i64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.remove_state_for_book_uid(book_name, uid);
    }

    pub(super) fn snapshot(&self) -> BackgroundLlmGovernanceSnapshot {
        let now_ms = self.now_ms();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.prune_window(now_ms, self.config.window_ms);
        let active_quarantined_entries = inner
            .failure_records
            .values()
            .filter(|rec| rec.quarantined)
            .count();
        BackgroundLlmGovernanceSnapshot {
            total_llm_calls: inner.total_llm_calls,
            total_succeeded_entries: inner.total_succeeded_entries,
            total_failed_entries: inner.total_failed_entries,
            total_skipped_cooldown: inner.total_skipped_cooldown,
            total_skipped_quarantined: inner.total_skipped_quarantined,
            total_deferred_budget_entries: inner.total_deferred_budget_entries,
            total_deferred_budget_batches: inner.total_deferred_budget_batches,
            total_batch_cache_hits: inner.total_batch_cache_hits,
            active_batch_cache_entries: inner.batch_cache.len(),
            active_batch_cache_bytes: inner.batch_cache_bytes,
            active_failure_entries: inner.failure_records.len(),
            active_quarantined_entries,
            reported_prompt_tokens: inner.reported_prompt_tokens,
            reported_completion_tokens: inner.reported_completion_tokens,
            estimated_prompt_tokens: inner.estimated_prompt_tokens,
            estimated_completion_tokens: inner.estimated_completion_tokens,
            total_budget_tokens_charged: inner.total_budget_tokens_charged,
            accounting_has_estimates: inner.estimated_prompt_tokens > 0
                || inner.estimated_completion_tokens > 0,
            window_calls_used: inner
                .window_calls_committed
                .saturating_add(inner.window_calls_reserved),
            window_calls_limit: self.config.max_calls_per_window,
            window_tokens_used: inner
                .window_tokens_committed
                .saturating_add(inner.window_tokens_reserved),
            window_tokens_limit: self.config.max_tokens_per_window,
        }
    }

    pub(super) fn format_safe_usage_diagnostic(&self) -> String {
        let snap = self.snapshot();
        format!(
            "background_llm_usage: calls={} ok_entries={} fail_entries={} reported_tok={}/{} est_tok={}/{} charged_tok={} est_used={} window_calls={}/{} window_tok={}/{} batch_cache_hits={} skip_cooldown={} skip_quarantined={} deferred_budget_entries={} deferred_budget_batches={}",
            snap.total_llm_calls,
            snap.total_succeeded_entries,
            snap.total_failed_entries,
            snap.reported_prompt_tokens,
            snap.reported_completion_tokens,
            snap.estimated_prompt_tokens,
            snap.estimated_completion_tokens,
            snap.total_budget_tokens_charged,
            snap.accounting_has_estimates,
            snap.window_calls_used,
            snap.window_calls_limit,
            snap.window_tokens_used,
            snap.window_tokens_limit,
            snap.total_batch_cache_hits,
            snap.total_skipped_cooldown,
            snap.total_skipped_quarantined,
            snap.total_deferred_budget_entries,
            snap.total_deferred_budget_batches,
        )
    }
}

#[derive(Debug, Default)]
struct RunBudgetTracker {
    calls_committed: usize,
    tokens_committed: usize,
    calls_reserved: usize,
    tokens_reserved: usize,
    recorded_skip_entries: std::collections::HashSet<(String, i64)>,
}

/// Per-run governance handle passed exclusively into automatic background `compile_books` runs.
#[derive(Clone)]
pub(super) struct BackgroundRunGovernance {
    state: Arc<BackgroundLlmGovernanceState>,
    model_route: String,
    run_budget: Arc<Mutex<RunBudgetTracker>>,
}

impl BackgroundRunGovernance {
    pub(super) fn entry_key_for_header(
        &self,
        header: &WorldEntryHeader,
        existing: Option<&CompiledEntryRecord>,
    ) -> BackgroundEntryKey {
        BackgroundEntryKey {
            book_name: header.book_name.clone(),
            uid: header.uid,
            content_fingerprint: header_governance_fingerprint(header, existing),
            model_route: self.model_route.clone(),
        }
    }

    pub(super) fn entry_key_for_bundle(
        &self,
        entry: &WorldEntry,
        bundle: &CompiledEntryBundle,
    ) -> BackgroundEntryKey {
        BackgroundEntryKey {
            book_name: entry.book_name.clone(),
            uid: entry.uid,
            content_fingerprint: entry_governance_fingerprint(bundle),
            model_route: self.model_route.clone(),
        }
    }

    pub(super) fn check_entry_gate(&self, key: &BackgroundEntryKey) -> BackgroundEntryGate {
        self.state.check_entry_gate(key, self.state.now_ms())
    }

    pub(super) fn record_skipped_gate(&self, key: &BackgroundEntryKey, gate: BackgroundEntryGate) {
        if gate == BackgroundEntryGate::Allow {
            return;
        }
        let first_time = {
            let mut run = self
                .run_budget
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            run.recorded_skip_entries
                .insert((key.book_name.clone(), key.uid))
        };
        if !first_time {
            return;
        }
        match gate {
            BackgroundEntryGate::SkipCooldown => self.state.record_skipped_cooldown(1),
            BackgroundEntryGate::SkipQuarantined => self.state.record_skipped_quarantined(1),
            BackgroundEntryGate::Allow => {}
        }
    }

    pub(super) fn lookup_cached_batch(
        &self,
        cache_key: &BatchSuccessCacheKey,
    ) -> Option<LlmCompileOutput> {
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seq = inner.next_seq();
        let cached = inner.batch_cache.get_mut(cache_key)?;
        cached.last_used_seq = seq;
        let output = cached.output.clone();
        inner.total_batch_cache_hits = inner.total_batch_cache_hits.saturating_add(1);
        Some(output)
    }

    pub(super) fn store_cached_batch(
        &self,
        cache_key: BatchSuccessCacheKey,
        output: LlmCompileOutput,
    ) {
        let max_entries = self.state.config.max_cached_batches;
        let max_bytes = self.state.config.max_cached_batch_bytes;
        if max_entries == 0 || max_bytes == 0 {
            return;
        }
        let approx_bytes = estimate_llm_output_bytes(&output);
        if approx_bytes > max_bytes {
            return;
        }
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seq = inner.next_seq();
        if let Some(prev) = inner.batch_cache.insert(
            cache_key,
            CachedBatchEntry {
                output,
                approx_bytes,
                last_used_seq: seq,
            },
        ) {
            inner.batch_cache_bytes = inner.batch_cache_bytes.saturating_sub(prev.approx_bytes);
        }
        inner.batch_cache_bytes = inner.batch_cache_bytes.saturating_add(approx_bytes);
        inner.evict_batch_cache_if_needed(max_entries, max_bytes);
    }

    pub(super) fn record_entry_success(&self, entry_key: &BackgroundEntryKey) {
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.failure_records.remove(entry_key);
        inner.remove_batch_cache_for_entry(entry_key);
        inner.total_succeeded_entries = inner.total_succeeded_entries.saturating_add(1);
    }

    /// Records an automatic compile failure (`llm_error`, `parse_error`, or `empty_enrichment`)
    /// for `entry_key`, advancing exponential backoff or quarantining the key once
    /// `max_entry_attempts` is reached. Returns `(failures, quarantined, retry_after_ms)`.
    pub(super) fn record_entry_failure(&self, entry_key: &BackgroundEntryKey) -> (u32, bool, i64) {
        let now_ms = self.state.now_ms();
        let cfg = &self.state.config;
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seq = inner.next_seq();
        let max_attempts = cfg.max_entry_attempts.max(1);
        let prev_failures = inner
            .failure_records
            .get(entry_key)
            .map(|rec| rec.failures)
            .unwrap_or(0);
        let failures = prev_failures.saturating_add(1);
        let quarantined = failures >= max_attempts;
        let backoff_ms = if quarantined {
            0
        } else {
            compute_exponential_backoff_ms(cfg.base_backoff_ms, cfg.max_backoff_ms, failures)
        };
        let next_retry_at_ms = if quarantined {
            i64::MAX
        } else {
            now_ms.saturating_add(backoff_ms)
        };
        inner.failure_records.insert(
            entry_key.clone(),
            EntryFailureRecord {
                failures,
                next_retry_at_ms,
                quarantined,
                last_updated_seq: seq,
            },
        );
        if quarantined {
            // Drop partial batch cache once the key is quarantined so dead entries do not occupy
            // bounded cache slots.
            inner.remove_batch_cache_for_entry(entry_key);
        }
        inner.total_failed_entries = inner.total_failed_entries.saturating_add(1);
        inner.evict_failure_records_if_needed(cfg.max_tracked_failure_entries);
        (failures, quarantined, backoff_ms)
    }

    pub(super) fn record_budget_deferred_entries_and_batches(&self, count: usize) {
        if count == 0 {
            return;
        }
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.total_deferred_budget_entries =
            inner.total_deferred_budget_entries.saturating_add(count);
        inner.total_deferred_budget_batches =
            inner.total_deferred_budget_batches.saturating_add(count);
    }

    /// Returns `true` if the bounded succeeded-batch reuse cache currently holds any partial
    /// batches for `entry_key` (fast O(1) bailout when the cache is empty).
    pub(super) fn has_cached_batches_for_entry(&self, entry_key: &BackgroundEntryKey) -> bool {
        let inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.batch_cache.is_empty() {
            return false;
        }
        inner.batch_cache.keys().any(|k| &k.entry_key == entry_key)
    }

    /// Cheap pre-flight check for whether this background run or rolling window has already
    /// exhausted its call or minimum-token budget, so remaining already-fresh entries can
    /// short-circuit without loading entry bodies, building LLM prompts, or flooding logs.
    ///
    /// Lock order is strictly `state.inner` -> `run_budget` (identical to `try_reserve_batch_call`).
    pub(super) fn check_call_cap_exhausted(
        &self,
        min_required_tokens: usize,
    ) -> Option<BackgroundBudgetDeferral> {
        let now_ms = self.state.now_ms();
        let cfg = &self.state.config;
        let min_needed = min_required_tokens.max(1);

        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.prune_window(now_ms, cfg.window_ms);

        let run = self
            .run_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let run_calls_used = run.calls_committed.saturating_add(run.calls_reserved);
        if run_calls_used.saturating_add(1) > cfg.max_calls_per_run {
            return Some(BackgroundBudgetDeferral::RunCalls {
                used: run_calls_used,
                limit: cfg.max_calls_per_run,
            });
        }
        let run_tokens_used = run.tokens_committed.saturating_add(run.tokens_reserved);
        if run_tokens_used.saturating_add(min_needed) > cfg.max_tokens_per_run {
            return Some(BackgroundBudgetDeferral::RunTokens {
                used: run_tokens_used,
                needed: min_needed,
                limit: cfg.max_tokens_per_run,
            });
        }

        let window_calls_used = inner
            .window_calls_committed
            .saturating_add(inner.window_calls_reserved);
        if window_calls_used.saturating_add(1) > cfg.max_calls_per_window {
            return Some(BackgroundBudgetDeferral::WindowCalls {
                used: window_calls_used,
                limit: cfg.max_calls_per_window,
            });
        }
        let window_tokens_used = inner
            .window_tokens_committed
            .saturating_add(inner.window_tokens_reserved);
        if window_tokens_used.saturating_add(min_needed) > cfg.max_tokens_per_window {
            return Some(BackgroundBudgetDeferral::WindowTokens {
                used: window_tokens_used,
                needed: min_needed,
                limit: cfg.max_tokens_per_window,
            });
        }

        None
    }

    /// Atomically reserves one batch call and worst-case outbound token headroom
    /// (`estimated_prompt_tokens + request_max_tokens`) against BOTH the per-run and
    /// rolling-window background budgets before sending an LLM request.
    ///
    /// Reserving the full `request_max_tokens` guarantees that a legitimate model completion
    /// within `request.max_tokens` cannot overshoot the reservation; post-flight `commit`
    /// releases any unused completion headroom back to the budget immediately. Note that
    /// `estimated_prompt_tokens` is computed locally via `estimate_tokens_fast`, so prompt
    /// estimation variance makes this budget a local governance approximation rather than an
    /// exact upstream billing hard cap.
    ///
    /// Lock order is strictly `state.inner` -> `run_budget` everywhere to remain deadlock-free.
    pub(super) fn try_reserve_batch_call(
        &self,
        estimated_prompt_tokens: usize,
        request_max_tokens: u32,
    ) -> Result<BackgroundBudgetPermit, BackgroundBudgetDeferral> {
        let now_ms = self.state.now_ms();
        let cfg = &self.state.config;
        let estimated_reserve_tokens = estimated_prompt_tokens
            .saturating_add(request_max_tokens as usize)
            .max(1);

        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.prune_window(now_ms, cfg.window_ms);

        let mut run = self
            .run_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let run_calls_used = run.calls_committed.saturating_add(run.calls_reserved);
        if run_calls_used.saturating_add(1) > cfg.max_calls_per_run {
            return Err(BackgroundBudgetDeferral::RunCalls {
                used: run_calls_used,
                limit: cfg.max_calls_per_run,
            });
        }
        let run_tokens_used = run.tokens_committed.saturating_add(run.tokens_reserved);
        if run_tokens_used.saturating_add(estimated_reserve_tokens) > cfg.max_tokens_per_run {
            return Err(BackgroundBudgetDeferral::RunTokens {
                used: run_tokens_used,
                needed: estimated_reserve_tokens,
                limit: cfg.max_tokens_per_run,
            });
        }

        let window_calls_used = inner
            .window_calls_committed
            .saturating_add(inner.window_calls_reserved);
        if window_calls_used.saturating_add(1) > cfg.max_calls_per_window {
            return Err(BackgroundBudgetDeferral::WindowCalls {
                used: window_calls_used,
                limit: cfg.max_calls_per_window,
            });
        }
        let window_tokens_used = inner
            .window_tokens_committed
            .saturating_add(inner.window_tokens_reserved);
        if window_tokens_used.saturating_add(estimated_reserve_tokens) > cfg.max_tokens_per_window {
            return Err(BackgroundBudgetDeferral::WindowTokens {
                used: window_tokens_used,
                needed: estimated_reserve_tokens,
                limit: cfg.max_tokens_per_window,
            });
        }

        inner.window_calls_reserved = inner.window_calls_reserved.saturating_add(1);
        inner.window_tokens_reserved = inner
            .window_tokens_reserved
            .saturating_add(estimated_reserve_tokens);
        run.calls_reserved = run.calls_reserved.saturating_add(1);
        run.tokens_reserved = run.tokens_reserved.saturating_add(estimated_reserve_tokens);

        Ok(BackgroundBudgetPermit {
            state: Arc::clone(&self.state),
            run_budget: Arc::clone(&self.run_budget),
            reserved_tokens: estimated_reserve_tokens,
            settled: false,
        })
    }
}

/// RAII token/call budget reservation for a single automatic background LLM batch request.
///
/// Automatically releases reserved quota on cancellation/drop if not explicitly committed.
pub(super) struct BackgroundBudgetPermit {
    state: Arc<BackgroundLlmGovernanceState>,
    run_budget: Arc<Mutex<RunBudgetTracker>>,
    reserved_tokens: usize,
    settled: bool,
}

impl BackgroundBudgetPermit {
    /// Commits a completed LLM call's usage, replacing the pre-flight reservation with the
    /// final accounted token total (`reported + estimated fallback`).
    pub(super) fn commit(
        mut self,
        reported_prompt_tokens: usize,
        reported_completion_tokens: usize,
        estimated_prompt_tokens: usize,
        estimated_completion_tokens: usize,
    ) {
        let now_ms = self.state.now_ms();
        let charged_tokens = reported_prompt_tokens
            .saturating_add(reported_completion_tokens)
            .saturating_add(estimated_prompt_tokens)
            .saturating_add(estimated_completion_tokens);

        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.prune_window(now_ms, self.state.config.window_ms);

        let mut run = self
            .run_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        inner.window_calls_reserved = inner.window_calls_reserved.saturating_sub(1);
        inner.window_tokens_reserved = inner
            .window_tokens_reserved
            .saturating_sub(self.reserved_tokens);
        run.calls_reserved = run.calls_reserved.saturating_sub(1);
        run.tokens_reserved = run.tokens_reserved.saturating_sub(self.reserved_tokens);

        inner.window_events.push_back(WindowUsageEvent {
            at_ms: now_ms,
            calls: 1,
            tokens: charged_tokens,
        });
        inner.window_calls_committed = inner.window_calls_committed.saturating_add(1);
        inner.window_tokens_committed =
            inner.window_tokens_committed.saturating_add(charged_tokens);
        run.calls_committed = run.calls_committed.saturating_add(1);
        run.tokens_committed = run.tokens_committed.saturating_add(charged_tokens);

        inner.total_llm_calls = inner.total_llm_calls.saturating_add(1);
        inner.reported_prompt_tokens = inner
            .reported_prompt_tokens
            .saturating_add(reported_prompt_tokens);
        inner.reported_completion_tokens = inner
            .reported_completion_tokens
            .saturating_add(reported_completion_tokens);
        inner.estimated_prompt_tokens = inner
            .estimated_prompt_tokens
            .saturating_add(estimated_prompt_tokens);
        inner.estimated_completion_tokens = inner
            .estimated_completion_tokens
            .saturating_add(estimated_completion_tokens);
        inner.total_budget_tokens_charged = inner
            .total_budget_tokens_charged
            .saturating_add(charged_tokens);

        self.settled = true;
    }
}

impl Drop for BackgroundBudgetPermit {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut run = self
            .run_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.window_calls_reserved = inner.window_calls_reserved.saturating_sub(1);
        inner.window_tokens_reserved = inner
            .window_tokens_reserved
            .saturating_sub(self.reserved_tokens);
        run.calls_reserved = run.calls_reserved.saturating_sub(1);
        run.tokens_reserved = run.tokens_reserved.saturating_sub(self.reserved_tokens);
        self.settled = true;
    }
}

/// Computes the canonical entry content/compile fingerprint usable in zero-body header checks.
///
/// Matches [`entry_governance_fingerprint`] identically for all entries whose persisted
/// `CompiledEntryRecord` aligns with the live header, while immediately producing a fresh
/// fingerprint whenever content or header metadata changes.
pub(super) fn header_governance_fingerprint(
    header: &WorldEntryHeader,
    existing: Option<&CompiledEntryRecord>,
) -> String {
    let header_fp = compute_entry_compile_fingerprint(&header.to_matcher_stub());
    if let Some(rec) = existing
        && !header.content_sha256.is_empty()
        && rec.content_sha256 == header.content_sha256
        && header.updated_at_ms <= rec.compiled_at_ms
        && rec.input_fingerprint == header_fp
    {
        return format!("{}:{}", rec.content_sha256, rec.input_fingerprint);
    }
    let sha = if !header.content_sha256.is_empty() {
        header.content_sha256.as_str()
    } else {
        existing
            .map(|rec| rec.content_sha256.as_str())
            .unwrap_or("")
    };
    format!("{sha}:{header_fp}")
}

/// Computes the canonical entry content/compile fingerprint from a locally compiled bundle.
pub(super) fn entry_governance_fingerprint(bundle: &CompiledEntryBundle) -> String {
    format!(
        "{}:{}",
        bundle.entry.content_sha256, bundle.entry.input_fingerprint
    )
}

/// Computes a deterministic SHA-256 digest of a batch's LLM prompt request without retaining raw
/// prompt text in cache keys.
pub(super) fn compute_batch_request_sha256(
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
) -> String {
    let mut canonical = String::with_capacity(system_prompt.len() + user_prompt.len() + 32);
    canonical.push_str("bg_llm_batch_v1:");
    canonical.push_str(&max_tokens.to_string());
    canonical.push(':');
    canonical.push_str(&system_prompt.len().to_string());
    canonical.push(':');
    canonical.push_str(system_prompt);
    canonical.push(':');
    canonical.push_str(&user_prompt.len().to_string());
    canonical.push(':');
    canonical.push_str(user_prompt);
    sha256_hex(&canonical)
}

fn compute_exponential_backoff_ms(base_backoff_ms: i64, max_backoff_ms: i64, failures: u32) -> i64 {
    let base = base_backoff_ms.max(0);
    let max_ms = max_backoff_ms.max(base);
    if base == 0 {
        return 0;
    }
    let shift = failures.saturating_sub(1).min(16);
    let multiplier = 1i64.checked_shl(shift).unwrap_or(i64::MAX);
    base.saturating_mul(multiplier).min(max_ms)
}

fn estimate_llm_output_bytes(output: &LlmCompileOutput) -> usize {
    let mut bytes = 128usize;
    bytes = bytes.saturating_add(output.core_card.len());
    for h in &output.disambiguation_hints {
        bytes = bytes.saturating_add(h.len() + 24);
    }
    for a in &output.aliases {
        bytes = bytes.saturating_add(a.len() + 24);
    }
    for u in &output.units {
        bytes = bytes
            .saturating_add(u.unit_id.len())
            .saturating_add(u.facet.len())
            .saturating_add(u.domain_slot.len())
            .saturating_add(u.exclusive_group.len())
            .saturating_add(u.title.len())
            .saturating_add(u.compact_text.len())
            .saturating_add(u.activation_condition.len())
            .saturating_add(128);
        for intent in &u.trigger_intents {
            bytes = bytes.saturating_add(intent.len() + 24);
        }
    }
    for t in &output.triples {
        bytes = bytes
            .saturating_add(t.subject.len())
            .saturating_add(t.predicate.len())
            .saturating_add(t.object.len())
            .saturating_add(t.view_kind.len())
            .saturating_add(t.unit_id.len())
            .saturating_add(96);
    }
    for d in &output.dependencies {
        bytes = bytes
            .saturating_add(d.target.len())
            .saturating_add(d.relation.len())
            .saturating_add(d.unit_id.len())
            .saturating_add(d.source_unit_id.len())
            .saturating_add(d.target_unit_id.len())
            .saturating_add(d.polarity.as_deref().map_or(0, str::len))
            .saturating_add(d.activation_condition.as_deref().map_or(0, str::len))
            .saturating_add(128);
    }
    bytes
}
