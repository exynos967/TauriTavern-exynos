use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tokio::sync::watch;
use tt_contracts::observability::{TemplateExecutionTraceDto, VariableMutationPreviewDto};
use tt_contracts::prompt_template::{TemplateEvalMode, TemplateInjectDirectiveDto};
use tt_domain::errors::DomainError;
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroEngine};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::PersistentInject;
use tt_domain::models::settings::revision::{
    GlobalVariableOp, delete_dot_path_value as delete_path_value,
    get_dot_path_value as get_path_value, set_dot_path_value as set_path_value,
    try_set_dot_path_value, validate_variable_payload_size,
};
use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::inject::match_world_entry_by_query;
use tt_ports::prompt_template::{
    PromptTemplateEvalRequest, PromptTemplateEvaluator, PromptTemplateHost, WorldInfoLookupResult,
};
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

use crate::errors::ApplicationError;

use super::loaders::load_world_book_entries;

#[derive(Default)]
pub struct TemplateSessionInit {
    pub evaluate_ejs: bool,
    pub mode: TemplateEvalMode,
    pub character: Option<Arc<Character>>,
    pub chat_messages: Vec<Value>,
    pub active_world_books: Vec<String>,
    pub global_variables: Map<String, Value>,
    pub preset_variables: Map<String, Value>,
    pub character_variables: Map<String, Value>,
    pub local_variables: Map<String, Value>,
    pub message_variables: Map<String, Value>,
    pub materialize_initial_into_local: bool,
    pub macro_engine: MacroEngine,
    pub preset_json: Value,
    pub quick_replies_json: Value,
}

pub struct FinalizedTemplateSession {
    pub mode: TemplateEvalMode,
    pub global_variables: Map<String, Value>,
    pub preset_variables: Map<String, Value>,
    pub character_variables: Map<String, Value>,
    pub local_variables: Map<String, Value>,
    pub message_variables: Map<String, Value>,
    pub global_dirty: bool,
    pub preset_dirty: bool,
    pub character_dirty: bool,
    pub local_dirty: bool,
    pub message_dirty: bool,
    pub mutations: Vec<VariableMutationPreviewDto>,
    pub injects: Vec<TemplateInjectDirectiveDto>,
    pub errors: Vec<String>,
    pub duration_ms: u64,
    pub macro_engine: MacroEngine,
}

impl FinalizedTemplateSession {
    /// Extracts ordered patch operations for `scope` captured during this session so outbox
    /// retries replay only incremental mutations onto live authoritative state (P1-R6-08).
    pub fn scope_variable_ops(&self, scope: &str) -> Vec<GlobalVariableOp> {
        self.mutations
            .iter()
            .filter(|m| m.scope == scope)
            .map(|m| match &m.next_value {
                Some(value) => GlobalVariableOp::Set {
                    key: m.key.clone(),
                    value: value.clone(),
                },
                None => GlobalVariableOp::Delete { key: m.key.clone() },
            })
            .collect()
    }

    /// Extracts ordered global-variable patch operations captured during this session so
    /// SQLite can replay them transactionally against the latest persisted global map.
    pub fn global_variable_ops(&self) -> Vec<GlobalVariableOp> {
        self.scope_variable_ops("global")
    }

    pub fn into_trace(self) -> (Self, Option<TemplateExecutionTraceDto>) {
        let trace = if self.duration_ms > 0
            || !self.mutations.is_empty()
            || !self.errors.is_empty()
            || !self.injects.is_empty()
        {
            Some(TemplateExecutionTraceDto {
                duration_ms: self.duration_ms,
                mutations: self.mutations.clone(),
                errors: self.errors.clone(),
            })
        } else {
            None
        };
        (self, trace)
    }
}

/// Opaque full snapshot of a `TemplateSession`'s mutable transaction overlay for speculative
/// segment evaluation and clean rollback.
#[derive(Clone)]
pub struct TemplateSessionCheckpoint(TransactionOverlay);

/// Result of evaluating a single template/macro segment along with whether evaluation read or
/// mutated per-turn volatile state (used to decide whether content may remain in a frozen prefix).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedSegmentEval {
    pub rendered: String,
    pub accessed_volatile_state: bool,
}

/// Active transaction-bound EJS + Macro evaluation session shared across all segments of one compile.
pub struct TemplateSession {
    pub(super) evaluate_ejs: bool,
    pub(super) evaluator: Arc<dyn PromptTemplateEvaluator>,
    pub(super) state: Arc<TemplateTransactionState>,
    pub(super) elapsed_eval_us: AtomicU64,
    pub(super) segment_timeout: Duration,
    pub(super) compile_timeout_budget: Duration,
}

struct EvalElapsedGuard<'a> {
    started_at: Instant,
    elapsed_eval_us: &'a AtomicU64,
}

impl Drop for EvalElapsedGuard<'_> {
    fn drop(&mut self) {
        let elapsed_us = u64::try_from(self.started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
        let _ =
            self.elapsed_eval_us
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                    Some(current.saturating_add(elapsed_us))
                });
    }
}

impl TemplateSession {
    pub fn mode(&self) -> TemplateEvalMode {
        self.state.mode
    }

    pub fn evaluate_ejs_enabled(&self) -> bool {
        self.evaluate_ejs
    }

    pub fn set_outlet(&self, name: String, value: String) {
        let mut guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.macro_engine.set_outlet(name, value);
    }

    pub fn macro_engine_snapshot(&self) -> MacroEngine {
        let guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.macro_engine.clone()
    }

    /// Captures a complete in-memory snapshot of the transaction overlay so speculative evaluation
    /// can be rolled back without leaking variable mutations, injects, errors, or volatile reads.
    pub fn checkpoint(&self) -> TemplateSessionCheckpoint {
        let guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        TemplateSessionCheckpoint(guard.clone())
    }

    /// Restores the transaction overlay to a previously captured checkpoint, completely reverting
    /// variable maps, dirty flags, mutations, injects, errors, timing, macro state, and volatile reads.
    ///
    /// Returns `true` iff rolling back reverted at least one observable state change since the
    /// checkpoint (variable overlay/dirty flags, mutations, pending injects, errors, or macro
    /// engine state such as outlets/variables). Pure timing or read-only evaluations return `false`.
    pub fn rollback(&self, checkpoint: TemplateSessionCheckpoint) -> bool {
        let mut guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let had_side_effects = guard.has_observable_state_diff(&checkpoint.0);
        *guard = checkpoint.0;
        had_side_effects
    }

    /// Evaluates one text segment: EJS (`<% ... %>` / `@INJECT`) followed by `MacroEngine` expansion,
    /// sharing the single variable overlay across all segments in this compilation.
    pub async fn evaluate_segment(
        &self,
        text: &str,
        source_label: &str,
        cancel: Option<watch::Receiver<bool>>,
    ) -> Result<String, ApplicationError> {
        self.evaluate_segment_in_book(text, source_label, None, cancel)
            .await
    }

    /// Evaluates one text segment while optionally binding `current_world_book` so single-argument
    /// `getwi('entry')` inside a WorldInfo entry inherits its owning book context first.
    pub async fn evaluate_segment_in_book(
        &self,
        text: &str,
        source_label: &str,
        current_world_book: Option<&str>,
        cancel: Option<watch::Receiver<bool>>,
    ) -> Result<String, ApplicationError> {
        self.evaluate_segment_in_book_tracked(text, source_label, current_world_book, cancel)
            .await
            .map(|output| output.rendered)
    }

    /// Evaluates one text segment while optionally binding `current_world_book` and reports
    /// whether EJS or macro evaluation read or mutated per-turn volatile state.
    pub async fn evaluate_segment_in_book_tracked(
        &self,
        text: &str,
        source_label: &str,
        current_world_book: Option<&str>,
        cancel: Option<watch::Receiver<bool>>,
    ) -> Result<TrackedSegmentEval, ApplicationError> {
        if text.is_empty() {
            return Ok(TrackedSegmentEval {
                rendered: String::new(),
                accessed_volatile_state: false,
            });
        }

        let seg_checkpoint = self.checkpoint();
        let (volatile_before, mutations_before, injects_before) = (
            seg_checkpoint.0.volatile_read_count,
            seg_checkpoint.0.mutations.len(),
            seg_checkpoint.0.injects.len(),
        );

        let after_ejs = if self.evaluate_ejs && self.evaluator.has_template_syntax(text) {
            let elapsed = Duration::from_micros(self.elapsed_eval_us.load(Ordering::Relaxed));
            let remaining = self.compile_timeout_budget.saturating_sub(elapsed);
            if remaining.is_zero() {
                let err_msg = format!(
                    "Prompt template `{source_label}` exceeded {} ms total compile budget",
                    self.compile_timeout_budget.as_millis()
                );
                self.record_error(err_msg.clone());
                return Err(ApplicationError::ValidationError(err_msg));
            }
            let timeout = remaining.min(self.segment_timeout);
            let (_tx, default_rx) = watch::channel(false);
            let cancel_rx = cancel.unwrap_or(default_rx);
            let host: Arc<dyn PromptTemplateHost> = Arc::clone(&self.state) as _;
            let eval_result = {
                let _elapsed_guard = EvalElapsedGuard {
                    started_at: Instant::now(),
                    elapsed_eval_us: &self.elapsed_eval_us,
                };
                self.evaluator
                    .evaluate(
                        PromptTemplateEvalRequest {
                            template: text.to_string(),
                            source_label: source_label.to_string(),
                            mode: self.state.mode,
                            timeout,
                            current_world_book: current_world_book.map(ToOwned::to_owned),
                        },
                        host,
                        cancel_rx,
                    )
                    .await
            };
            match eval_result {
                Ok(output) => {
                    let mut guard = self
                        .state
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.total_duration_ms =
                        guard.total_duration_ms.saturating_add(output.duration_ms);
                    if output.accessed_volatile_js {
                        guard.record_volatile_access();
                    }
                    output.rendered
                }
                Err(err) => {
                    self.rollback(seg_checkpoint);
                    self.record_error(err.to_string());
                    return Err(ApplicationError::from(err));
                }
            }
        } else {
            text.to_string()
        };

        // Always run MacroEngine over the rendered text so `{{char}}` / `{{getvar::...}}` /
        // `{{setvar::...}}` interoperate seamlessly with EJS overlay variables.
        let (rendered, macro_accessed_volatile) =
            match self.state.subst_with_source(&after_ejs, source_label) {
                Ok(outcome) => outcome,
                Err(err) => {
                    self.rollback(seg_checkpoint);
                    self.record_error(err.to_string());
                    return Err(ApplicationError::from(err));
                }
            };

        let (volatile_after, mutations_after, injects_after) = {
            let guard = self
                .state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                guard.volatile_read_count,
                guard.mutations.len(),
                guard.injects.len(),
            )
        };

        let accessed_volatile_state = volatile_after > volatile_before
            || mutations_after > mutations_before
            || injects_after > injects_before
            || macro_accessed_volatile;

        Ok(TrackedSegmentEval {
            rendered,
            accessed_volatile_state,
        })
    }

    /// Returns a cloned snapshot of all preloaded WorldInfo entries (including disabled entries)
    /// ordered by `active_world_books` for 3-mode `@INJECT` and `[GENERATE:BEFORE/AFTER]` scanning.
    pub fn active_world_entries_snapshot(&self) -> Vec<(String, Vec<WorldEntry>)> {
        if self.state.lazy_world_books {
            return self
                .state
                .active_world_books
                .iter()
                .map(|book| {
                    let entries = self
                        .state
                        .preloaded_inject_entries_by_book
                        .get(book)
                        .cloned()
                        .unwrap_or_default();
                    (book.clone(), entries)
                })
                .collect();
        }
        let guard = self
            .state
            .world_entries_by_book
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.state
            .active_world_books
            .iter()
            .filter_map(|book| {
                guard
                    .get(book)
                    .map(|entries| (book.clone(), entries.clone()))
            })
            .collect()
    }

    pub fn evaluate_readonly_macro(&self, text: &str) -> Result<String, ApplicationError> {
        let guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .macro_engine
            .render(text, MAX_EXPANDED_TEXT_BYTES)
            .map(|cow| cow.into_owned())
            .map_err(ApplicationError::from)
    }

    pub fn take_injects(&self) -> Vec<TemplateInjectDirectiveDto> {
        let guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.injects.clone()
    }

    pub fn finalize(self) -> FinalizedTemplateSession {
        let mut guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        FinalizedTemplateSession {
            mode: self.state.mode,
            global_variables: std::mem::take(&mut guard.global),
            preset_variables: std::mem::take(&mut guard.preset),
            character_variables: std::mem::take(&mut guard.character),
            local_variables: std::mem::take(&mut guard.local),
            message_variables: std::mem::take(&mut guard.message),
            global_dirty: guard.global_dirty,
            preset_dirty: guard.preset_dirty,
            character_dirty: guard.character_dirty,
            local_dirty: guard.local_dirty,
            message_dirty: guard.message_dirty,
            mutations: std::mem::take(&mut guard.mutations),
            injects: std::mem::take(&mut guard.injects),
            errors: std::mem::take(&mut guard.errors),
            duration_ms: guard.total_duration_ms,
            macro_engine: guard.macro_engine.clone(),
        }
    }

    fn record_error(&self, message: String) {
        let mut guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.errors.push(message);
    }
}

#[derive(Clone)]
pub(super) struct TransactionOverlay {
    pub(super) global: Map<String, Value>,
    pub(super) preset: Map<String, Value>,
    pub(super) character: Map<String, Value>,
    pub(super) local: Map<String, Value>,
    pub(super) message: Map<String, Value>,
    pub(super) cache: Map<String, Value>,
    pub(super) initial: Map<String, Value>,
    pub(super) global_dirty: bool,
    pub(super) preset_dirty: bool,
    pub(super) character_dirty: bool,
    pub(super) local_dirty: bool,
    pub(super) message_dirty: bool,
    pub(super) mutations: Vec<VariableMutationPreviewDto>,
    pub(super) injects: Vec<TemplateInjectDirectiveDto>,
    pub(super) errors: Vec<String>,
    pub(super) total_duration_ms: u64,
    pub(super) volatile_read_count: u64,
    pub(super) macro_engine: MacroEngine,
}

impl TransactionOverlay {
    fn has_observable_state_diff(&self, other: &Self) -> bool {
        self.global != other.global
            || self.preset != other.preset
            || self.character != other.character
            || self.local != other.local
            || self.message != other.message
            || self.cache != other.cache
            || self.initial != other.initial
            || self.global_dirty != other.global_dirty
            || self.preset_dirty != other.preset_dirty
            || self.character_dirty != other.character_dirty
            || self.local_dirty != other.local_dirty
            || self.message_dirty != other.message_dirty
            || self.mutations != other.mutations
            || self.injects != other.injects
            || self.errors != other.errors
            || self.macro_engine != other.macro_engine
    }

    fn record_volatile_access(&mut self) {
        self.volatile_read_count = self.volatile_read_count.saturating_add(1);
    }

    fn vars_for_scope(&self, normalized_scope: &str) -> &Map<String, Value> {
        match normalized_scope {
            "global" => &self.global,
            "preset" => &self.preset,
            "character" => &self.character,
            "message" => &self.message,
            "cache" => &self.cache,
            "initial" => &self.initial,
            _ => &self.local,
        }
    }
}

pub(super) struct TemplateTransactionState {
    pub(super) mode: TemplateEvalMode,
    pub(super) inner: Mutex<TransactionOverlay>,
    pub(super) character: Option<Arc<Character>>,
    pub(super) character_json: Mutex<Option<Value>>,
    pub(super) preset_json: Value,
    pub(super) quick_replies_json: Value,
    pub(super) chat_messages: Vec<Value>,
    pub(super) active_world_books: Vec<String>,
    pub(super) lazy_world_books: bool,
    pub(super) preloaded_inject_entries_by_book: HashMap<String, Vec<WorldEntry>>,
    pub(super) world_entries_by_book: Mutex<HashMap<String, Vec<WorldEntry>>>,
    pub(super) world_info_repository: Arc<dyn WorldInfoRepository>,
    pub(super) tokio_handle: tokio::runtime::Handle,
}

impl TemplateTransactionState {
    fn with_character_json<T>(&self, f: impl FnOnce(&Value) -> T) -> Result<T, DomainError> {
        let mut guard = self
            .character_json
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            let serialized = match self.character.as_deref() {
                Some(c) => serde_json::to_value(c).map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to serialize character `{}` for template context: {err}",
                        c.name
                    ))
                })?,
                None => Value::Null,
            };
            *guard = Some(serialized);
        }
        Ok(f(guard.as_ref().expect("character_json initialized")))
    }
    fn normalize_scope(scope: Option<&str>) -> &'static str {
        match scope.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("global") => "global",
            Some("preset") => "preset",
            Some("character") => "character",
            Some("message") => "message",
            Some("cache") => "cache",
            Some("initial") => "initial",
            _ => "local",
        }
    }

    pub(super) fn sync_macro_vars_from_overlay(overlay: &mut TransactionOverlay) {
        let local = overlay.local.clone();
        let global = overlay.global.clone();
        let preset = overlay.preset.clone();
        let character = overlay.character.clone();
        let message = overlay.message.clone();
        overlay.macro_engine.replace_scope_variables("local", local);
        overlay
            .macro_engine
            .replace_scope_variables("global", global);
        overlay
            .macro_engine
            .replace_scope_variables("preset", preset);
        overlay
            .macro_engine
            .replace_scope_variables("character", character);
        overlay
            .macro_engine
            .replace_scope_variables("message", message);
    }

    fn subst_with_source(
        &self,
        text: &str,
        source_label: &str,
    ) -> Result<(String, bool), DomainError> {
        if !text.contains("{{") {
            return Ok((text.to_string(), false));
        }

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::sync_macro_vars_from_overlay(&mut guard);

        let mut candidate_engine = guard.macro_engine.clone();
        let before_mutations = candidate_engine.mutations().len();
        let (rendered, mut macro_accessed_volatile) =
            candidate_engine.render_mut_tracked(text, MAX_EXPANDED_TEXT_BYTES)?;

        let new_mutations = candidate_engine.mutations()[before_mutations..].to_vec();
        let has_new_mutations = !new_mutations.is_empty();
        if has_new_mutations {
            macro_accessed_volatile = true;
        }
        guard.macro_engine = candidate_engine;
        for m in new_mutations {
            let scope = if m.scope == "global" {
                "global"
            } else {
                "local"
            };
            match (&m.next_value, scope) {
                (Some(val), "global") => {
                    set_path_value(&mut guard.global, &m.key, val.clone());
                    guard.global_dirty = true;
                }
                (None, "global") => {
                    delete_path_value(&mut guard.global, &m.key);
                    guard.global_dirty = true;
                }
                (Some(val), _) => {
                    set_path_value(&mut guard.local, &m.key, val.clone());
                    guard.local_dirty = true;
                }
                (None, _) => {
                    delete_path_value(&mut guard.local, &m.key);
                    guard.local_dirty = true;
                }
            }
            guard.mutations.push(VariableMutationPreviewDto {
                scope: scope.to_string(),
                key: m.key,
                previous_value: m.previous_value,
                next_value: m.next_value,
                source: Some(source_label.to_string()),
            });
        }
        if has_new_mutations {
            Self::sync_macro_vars_from_overlay(&mut guard);
        }

        if macro_accessed_volatile {
            guard.record_volatile_access();
        }

        Ok((rendered, macro_accessed_volatile))
    }

    fn load_book_entries(&self, book: &str) -> Result<Vec<WorldEntry>, DomainError> {
        {
            let guard = self
                .world_entries_by_book
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entries) = guard.get(book) {
                return Ok(entries.clone());
            }
        }
        let repo = Arc::clone(&self.world_info_repository);
        let book_owned = book.to_string();
        let loaded = self
            .tokio_handle
            .block_on(async move { load_world_book_entries(repo.as_ref(), &book_owned).await })?;
        let mut guard = self
            .world_entries_by_book
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(book.to_string(), loaded.clone());
        Ok(loaded)
    }
}

impl PromptTemplateHost for TemplateTransactionState {
    fn get_var(&self, scope: Option<&str>, key: &str) -> Result<Option<Value>, DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let normalized_scope = Self::normalize_scope(scope);
        if normalized_scope != "initial" {
            guard.record_volatile_access();
        }
        let target = guard.vars_for_scope(normalized_scope);
        Ok(get_path_value(target, key).cloned())
    }

    fn get_all_vars(&self, scope: Option<&str>) -> Result<Map<String, Value>, DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let normalized_scope = Self::normalize_scope(scope);
        if normalized_scope != "initial" {
            guard.record_volatile_access();
        }
        Ok(guard.vars_for_scope(normalized_scope).clone())
    }

    fn set_var(
        &self,
        scope: Option<&str>,
        key: &str,
        value: Value,
        source_label: Option<&str>,
    ) -> Result<(), DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_volatile_access();
        // Per spec §4.1.2: `initial` is read-only baseline; runtime writes redirect into `local`
        // without mutating `initial`.
        let effective_scope = match Self::normalize_scope(scope) {
            "global" => "global",
            "preset" => "preset",
            "character" => "character",
            "message" => "message",
            "cache" => "cache",
            "initial" | "local" => "local",
            _ => "local",
        };
        let mut candidate = guard.vars_for_scope(effective_scope).clone();
        let previous = get_path_value(&candidate, key).cloned();
        try_set_dot_path_value(&mut candidate, key, value.clone())?;
        validate_variable_payload_size(&candidate)?;

        match effective_scope {
            "global" => {
                guard.global = candidate;
                guard.global_dirty = true;
            }
            "preset" => {
                guard.preset = candidate;
                guard.preset_dirty = true;
            }
            "character" => {
                guard.character = candidate;
                guard.character_dirty = true;
            }
            "message" => {
                guard.message = candidate;
                guard.message_dirty = true;
            }
            "cache" => {
                guard.cache = candidate;
            }
            _ => {
                guard.local = candidate;
                guard.local_dirty = true;
            }
        }
        if effective_scope != "cache" {
            Self::sync_macro_vars_from_overlay(&mut guard);
        }
        guard.mutations.push(VariableMutationPreviewDto {
            scope: effective_scope.to_string(),
            key: key.to_string(),
            previous_value: previous,
            next_value: Some(value),
            source: source_label.map(ToOwned::to_owned),
        });
        Ok(())
    }

    fn del_var(
        &self,
        scope: Option<&str>,
        key: &str,
        source_label: Option<&str>,
    ) -> Result<bool, DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_volatile_access();
        let effective_scope = match Self::normalize_scope(scope) {
            "global" => "global",
            "preset" => "preset",
            "character" => "character",
            "message" => "message",
            "cache" => "cache",
            _ => "local",
        };
        let removed = match effective_scope {
            "global" => {
                let prev = delete_path_value(&mut guard.global, key);
                if prev.is_some() {
                    guard.global_dirty = true;
                }
                prev
            }
            "preset" => {
                let prev = delete_path_value(&mut guard.preset, key);
                if prev.is_some() {
                    guard.preset_dirty = true;
                }
                prev
            }
            "character" => {
                let prev = delete_path_value(&mut guard.character, key);
                if prev.is_some() {
                    guard.character_dirty = true;
                }
                prev
            }
            "message" => {
                let prev = delete_path_value(&mut guard.message, key);
                if prev.is_some() {
                    guard.message_dirty = true;
                }
                prev
            }
            "cache" => delete_path_value(&mut guard.cache, key),
            _ => {
                let prev = delete_path_value(&mut guard.local, key);
                if prev.is_some() {
                    guard.local_dirty = true;
                }
                prev
            }
        };
        if let Some(prev) = removed {
            if effective_scope != "cache" {
                Self::sync_macro_vars_from_overlay(&mut guard);
            }
            guard.mutations.push(VariableMutationPreviewDto {
                scope: effective_scope.to_string(),
                key: key.to_string(),
                previous_value: Some(prev),
                next_value: None,
                source: source_label.map(ToOwned::to_owned),
            });
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn get_wi(
        &self,
        book_name: Option<&str>,
        key_or_comment: &str,
    ) -> Result<Option<Value>, DomainError> {
        Ok(self
            .get_wi_resolved(book_name, key_or_comment, false, "")?
            .map(|hit| Value::String(hit.content)))
    }

    fn get_wi_resolved(
        &self,
        book_name: Option<&str>,
        key_or_comment: &str,
        is_regex: bool,
        regex_flags: &str,
    ) -> Result<Option<WorldInfoLookupResult>, DomainError> {
        let needle = key_or_comment.trim();
        if needle.is_empty() {
            return Ok(None);
        }
        let target_books: Vec<String> = match book_name.filter(|s| !s.trim().is_empty()) {
            Some(book) => vec![book.to_string()],
            None => self.active_world_books.clone(),
        };

        for book in target_books {
            let entries = self.load_book_entries(&book)?;
            if let Some(found) = entries
                .iter()
                .find(|entry| match_world_entry_by_query(entry, needle, is_regex, regex_flags))
            {
                return Ok(Some(WorldInfoLookupResult {
                    book_name: found.book_name.clone(),
                    content: found.content.clone(),
                }));
            }
        }
        Ok(None)
    }

    fn get_preset(&self, field: Option<&str>) -> Result<Value, DomainError> {
        let Some(field) = field.filter(|s| !s.trim().is_empty()) else {
            return Ok(self.preset_json.clone());
        };
        if let Some(obj) = self.preset_json.as_object()
            && let Some(found) = get_path_value(obj, field)
        {
            return Ok(found.clone());
        }
        Ok(Value::Null)
    }

    fn get_qr(&self, set_name: Option<&str>, label: Option<&str>) -> Result<Value, DomainError> {
        let Some(root) = self.quick_replies_json.as_object() else {
            return Ok(Value::Null);
        };
        let Some(set_name) = set_name.filter(|s| !s.trim().is_empty()) else {
            return Ok(self.quick_replies_json.clone());
        };
        let Some(set_val) = root.get(set_name) else {
            return Ok(Value::Null);
        };
        let Some(label) = label.filter(|s| !s.trim().is_empty()) else {
            return Ok(set_val.clone());
        };
        if let Some(arr) = set_val.get("qrList").and_then(Value::as_array)
            && let Some(hit) = arr
                .iter()
                .find(|item| item.get("label").and_then(Value::as_str) == Some(label))
        {
            return Ok(hit.clone());
        }
        if let Some(arr) = set_val.as_array()
            && let Some(hit) = arr
                .iter()
                .find(|item| item.get("label").and_then(Value::as_str) == Some(label))
        {
            return Ok(hit.clone());
        }
        Ok(Value::Null)
    }

    fn get_char(&self, field: Option<&str>) -> Result<Value, DomainError> {
        self.with_character_json(|character_json| {
            let Some(field) = field.filter(|s| !s.trim().is_empty()) else {
                return character_json.clone();
            };
            if let Some(obj) = character_json.as_object() {
                if let Some(direct) = get_path_value(obj, field) {
                    return direct.clone();
                }
                if let Some(data_obj) = obj.get("data").and_then(Value::as_object)
                    && let Some(nested) = get_path_value(data_obj, field)
                {
                    return nested.clone();
                }
            }
            Value::Null
        })
    }

    fn get_chat(&self, index: Option<i64>) -> Result<Value, DomainError> {
        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.record_volatile_access();
        }
        let Some(idx) = index else {
            return Ok(Value::Array(self.chat_messages.clone()));
        };
        let len = self.chat_messages.len() as i64;
        let resolved = if idx < 0 { len + idx } else { idx };
        if resolved < 0 || resolved >= len {
            return Ok(Value::Null);
        }
        Ok(self.chat_messages[resolved as usize].clone())
    }

    fn subst(&self, text: &str) -> Result<String, DomainError> {
        self.subst_with_source(text, "ejs:subst")
            .map(|(rendered, _)| rendered)
    }

    fn register_inject(&self, directive: TemplateInjectDirectiveDto) -> Result<(), DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_volatile_access();
        guard.injects.push(directive);
        Ok(())
    }
}

/// Merges persistent `@INJECT` directives into `SceneWorkingSet.persistent_injects` by `id`.
pub fn merge_persistent_injects(
    target: &mut Vec<PersistentInject>,
    directives: &[TemplateInjectDirectiveDto],
) {
    for directive in directives.iter().filter(|d| d.persistent) {
        let next = PersistentInject {
            id: directive.id.clone(),
            content: directive.content.clone(),
            priority: directive.priority,
            role: directive.role.clone(),
            static_prefix: directive.static_prefix,
        };
        if let Some(existing) = target.iter_mut().find(|item| item.id == next.id) {
            *existing = next;
        } else {
            target.push(next);
        }
    }
}

pub(super) fn is_initvar_comment(comment: &str) -> bool {
    let comment_lower = comment.to_ascii_lowercase();
    comment_lower.contains("[initvar]") || comment_lower == "initvar"
}

/// Extracts `[initvar]` / `extensions.initial_variables` read-only baseline from character & worldbooks.
pub(super) fn extract_initial_variables(
    character: Option<&Character>,
    world_entries_by_book: &HashMap<String, Vec<WorldEntry>>,
    active_books: &[String],
) -> Map<String, Value> {
    let mut out = Map::new();
    let mut seen_books = HashSet::new();

    for book in active_books {
        if !seen_books.insert(book.as_str()) {
            continue;
        }
        if let Some(entries) = world_entries_by_book.get(book) {
            for entry in entries {
                if entry.disabled {
                    continue;
                }
                if is_initvar_comment(&entry.comment)
                    && let Ok(Value::Object(map)) =
                        serde_json::from_str::<Value>(entry.content.trim())
                {
                    for (k, v) in map {
                        out.insert(k, v);
                    }
                }
            }
        }
    }

    if let Some(ch) = character {
        for ext_key in ["initial_variables", "initvar", "init_vars"] {
            if let Some(Value::Object(map)) = ch.data.extensions.get(ext_key) {
                for (k, v) in map {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }

    out
}

pub(super) fn build_optional_chat_ref(
    character_name: Option<&str>,
    chat_file: Option<&str>,
    group_id: Option<&str>,
) -> Option<AgentChatRef> {
    if let Some(group_id) = group_id.filter(|s| !s.trim().is_empty()) {
        let chat_id = chat_file
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(group_id);
        return Some(AgentChatRef::Group {
            chat_id: chat_id.to_string(),
        });
    }
    if let (Some(ch), Some(file)) = (
        character_name.filter(|s| !s.trim().is_empty()),
        chat_file.filter(|s| !s.trim().is_empty()),
    ) {
        return Some(AgentChatRef::Character {
            character_id: ch.to_string(),
            file_name: file.to_string(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use async_trait::async_trait;
    use serde_json::json;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::macro_engine::MacroCompileInputs;
    use tt_domain::models::world_info::{WorldBookMeta, WorldEntryL1Source};
    use tt_ports::prompt_template::PromptTemplateEvalOutput;
    use tt_ports::repositories::world_info_repository::{WorldBookReplaceMode, WorldEntryFtsHit};

    use super::*;

    struct StubWorldInfoRepo;

    #[async_trait]
    impl WorldInfoRepository for StubWorldInfoRepo {
        async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
            Ok(None)
        }
        async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
            Ok(())
        }
        async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_world_info(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn import_world_info(
            &self,
            _: &Path,
            _: &str,
            _: Option<&str>,
        ) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_world_book_meta(&self, _: &str) -> Result<Option<WorldBookMeta>, DomainError> {
            Ok(None)
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_entries(&self, _: &str) -> Result<Vec<WorldEntry>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_entries_for_books(
            &self,
            _: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_entry(&self, _: &str, _: i64) -> Result<Option<WorldEntry>, DomainError> {
            Ok(None)
        }
        async fn upsert_entry(&self, _: &str, _: WorldEntry) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn upsert_entries_batch(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn replace_book_entries(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
            _: WorldBookReplaceMode,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn update_entry_l1(
            &self,
            _: &str,
            _: i64,
            _: String,
            _: WorldEntryL1Source,
            _: String,
        ) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn search_entries_fts(
            &self,
            _: &str,
            _: Option<&[String]>,
            _: bool,
            _: usize,
        ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
            Ok(Vec::new())
        }
        async fn export_world_info_png(
            &self,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
    }

    struct ScriptedEvaluator;

    #[async_trait]
    impl PromptTemplateEvaluator for ScriptedEvaluator {
        fn has_template_syntax(&self, text: &str) -> bool {
            text.contains("<%")
        }

        async fn evaluate(
            &self,
            request: PromptTemplateEvalRequest,
            host: Arc<dyn PromptTemplateHost>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<PromptTemplateEvalOutput, DomainError> {
            let rendered = match request.template.as_str() {
                "<%static_reads%>" => {
                    let char_name = host.get_char(Some("name"))?;
                    let _preset = host.get_preset(Some("temperature"))?;
                    let _qr = host.get_qr(Some("set"), Some("hi"))?;
                    let _wi = host.get_wi(None, "lore")?;
                    let base = host.get_var(Some("initial"), "base")?;
                    let all_init = host.get_all_vars(Some("INITIAL"))?;
                    format!(
                        "{}:{}:{}",
                        char_name.as_str().unwrap_or_default(),
                        base.and_then(|v| v.as_str().map(ToOwned::to_owned))
                            .unwrap_or_default(),
                        all_init.len()
                    )
                }
                "<%get_var_local%>" => host
                    .get_var(Some("local"), "hp")?
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                "<%get_all_default%>" => host.get_all_vars(None)?.len().to_string(),
                "<%set_var_and_inject%>" => {
                    host.set_var(Some("local"), "hp", json!(42), Some(&request.source_label))?;
                    host.set_var(Some("global"), "day", json!(2), Some(&request.source_label))?;
                    host.register_inject(TemplateInjectDirectiveDto {
                        id: "speculative".to_string(),
                        content: "secret".to_string(),
                        priority: 10,
                        role: "system".to_string(),
                        static_prefix: false,
                        persistent: false,
                        source: Some(request.source_label.clone()),
                    })?;
                    "mutated".to_string()
                }
                "<%del_missing%>" => host
                    .del_var(Some("local"), "nonexistent", Some(&request.source_label))?
                    .to_string(),
                "<%get_chat%>" => host
                    .get_chat(Some(-1))?
                    .get("mes")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                "<%register_inject%>" => {
                    host.register_inject(TemplateInjectDirectiveDto {
                        id: "inj".to_string(),
                        content: "note".to_string(),
                        priority: 0,
                        role: "system".to_string(),
                        static_prefix: false,
                        persistent: false,
                        source: None,
                    })?;
                    "injected".to_string()
                }
                "<%fail%>" => {
                    return Err(DomainError::InvalidData("forced template failure".into()));
                }
                "<%mutate_then_fail%>" => {
                    host.set_var(Some("local"), "hp", json!(1), Some(&request.source_label))?;
                    host.set_var(
                        Some("global"),
                        "day",
                        json!(99),
                        Some(&request.source_label),
                    )?;
                    host.register_inject(TemplateInjectDirectiveDto {
                        id: "doomed".to_string(),
                        content: "never".to_string(),
                        priority: 1,
                        role: "system".to_string(),
                        static_prefix: false,
                        persistent: false,
                        source: Some(request.source_label.clone()),
                    })?;
                    return Err(DomainError::InvalidData("boom after mutation".into()));
                }
                "<%mutate_then_macro_overflow%>" => {
                    host.set_var(Some("local"), "hp", json!(1), Some(&request.source_label))?;
                    host.register_inject(TemplateInjectDirectiveDto {
                        id: "macro_overflow_inject".to_string(),
                        content: "never".to_string(),
                        priority: 1,
                        role: "system".to_string(),
                        static_prefix: false,
                        persistent: false,
                        source: Some(request.source_label.clone()),
                    })?;
                    let repeats = "{{outlet::big}}".repeat(10);
                    format!("{{{{setvar::macro_leak::dirty}}}}{repeats}")
                }
                "<%try_catch_oversized_set_var%>" => {
                    let huge = "x".repeat(
                        tt_domain::models::settings::revision::MAX_VARIABLE_PAYLOAD_BYTES + 1,
                    );
                    let err = host
                        .set_var(
                            Some("local"),
                            "blob",
                            json!(huge),
                            Some(&request.source_label),
                        )
                        .expect_err("oversized set_var must fail");
                    assert!(err.to_string().contains("exceeds host limit"));
                    "caught_oversized".to_string()
                }
                "<%try_catch_subst_overflow%>" => {
                    let repeats = "{{outlet::big}}".repeat(10);
                    let expr = format!("{{{{setvar::subst_leak::dirty}}}}{repeats}");
                    let err = host.subst(&expr).expect_err("oversized subst must fail");
                    assert!(err.to_string().contains("exceeds"));
                    "caught_subst_overflow".to_string()
                }
                "<%volatile_js%>" => {
                    return Ok(PromptTemplateEvalOutput {
                        rendered: "1700000000000".to_string(),
                        duration_ms: 3,
                        injects: Vec::new(),
                        accessed_volatile_js: true,
                    });
                }
                "<%slow_35ms%>" => {
                    tokio::time::sleep(Duration::from_millis(35)).await;
                    "slow_ok".to_string()
                }
                "<%slow_35ms_fail%>" => {
                    tokio::time::sleep(Duration::from_millis(35)).await;
                    return Err(DomainError::InvalidData("slow template failed".into()));
                }
                other => other.to_string(),
            };
            Ok(PromptTemplateEvalOutput {
                rendered,
                duration_ms: 7,
                injects: Vec::new(),
                accessed_volatile_js: false,
            })
        }
    }

    fn build_test_session_with_options(
        evaluate_ejs: bool,
        segment_timeout: Duration,
        compile_timeout_budget: Duration,
    ) -> TemplateSession {
        let mut local = Map::new();
        local.insert("hp".to_string(), json!(100));
        let mut global = Map::new();
        global.insert("day".to_string(), json!(1));
        let mut initial = Map::new();
        initial.insert("base".to_string(), json!("v0"));

        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name: "Alice".to_string(),
            char_name: "Seraphina".to_string(),
            local_variables: local.clone(),
            global_variables: global.clone(),
            ..Default::default()
        });

        let state = Arc::new(TemplateTransactionState {
            mode: TemplateEvalMode::Commit,
            inner: Mutex::new(TransactionOverlay {
                global,
                preset: Map::new(),
                character: Map::new(),
                local,
                message: Map::new(),
                cache: Map::new(),
                initial,
                global_dirty: false,
                preset_dirty: false,
                character_dirty: false,
                local_dirty: false,
                message_dirty: false,
                mutations: Vec::new(),
                injects: Vec::new(),
                errors: Vec::new(),
                total_duration_ms: 0,
                volatile_read_count: 0,
                macro_engine,
            }),
            character: None,
            character_json: Mutex::new(Some(json!({ "name": "Seraphina" }))),
            preset_json: json!({ "temperature": 0.7 }),
            quick_replies_json: json!({ "set": [{ "label": "hi", "message": "hello" }] }),
            chat_messages: vec![json!({ "mes": "latest turn" })],
            active_world_books: Vec::new(),
            lazy_world_books: false,
            preloaded_inject_entries_by_book: HashMap::new(),
            world_entries_by_book: Mutex::new(HashMap::new()),
            world_info_repository: Arc::new(StubWorldInfoRepo),
            tokio_handle: tokio::runtime::Handle::current(),
        });

        TemplateSession {
            evaluate_ejs,
            evaluator: Arc::new(ScriptedEvaluator),
            state,
            elapsed_eval_us: AtomicU64::new(0),
            segment_timeout,
            compile_timeout_budget,
        }
    }

    fn build_test_session() -> TemplateSession {
        build_test_session_with_options(true, Duration::from_secs(1), Duration::from_secs(5))
    }

    #[tokio::test]
    async fn checkpoint_and_rollback_restores_full_overlay_state() {
        let session = build_test_session();

        // Plain text and read-only macro/EJS evaluations produce no observable state side effects,
        // so rollback must return `false` while still restoring timing/read counters cleanly.
        let readonly_cp = session.checkpoint();
        let _ = session
            .evaluate_segment_in_book_tracked("Plain lore for {{char}}", "wi:plain", None, None)
            .await
            .expect("plain macro segment succeeds");
        let _ = session
            .evaluate_segment_in_book_tracked("<%get_var_local%>", "wi:read_only", None, None)
            .await
            .expect("read-only ejs succeeds");
        assert!(
            !session.rollback(readonly_cp),
            "rolling back read-only evaluation must report false"
        );

        let checkpoint = session.checkpoint();

        let tracked = session
            .evaluate_segment_in_book_tracked(
                "<%set_var_and_inject%>",
                "wi:speculative",
                None,
                None,
            )
            .await
            .expect("mutating segment succeeds");
        assert!(tracked.accessed_volatile_state);
        session.set_outlet("custom".to_string(), "transient".to_string());
        let err = session
            .evaluate_segment_in_book_tracked("<%fail%>", "wi:failing", None, None)
            .await;
        assert!(err.is_err());

        {
            let guard = session.state.inner.lock().unwrap();
            assert_eq!(guard.local.get("hp"), Some(&json!(42)));
            assert_eq!(guard.global.get("day"), Some(&json!(2)));
            assert!(guard.local_dirty);
            assert!(guard.global_dirty);
            assert_eq!(guard.mutations.len(), 2);
            assert_eq!(guard.injects.len(), 1);
            assert_eq!(guard.errors.len(), 1);
            assert!(guard.total_duration_ms > 0);
            assert!(guard.volatile_read_count > 0);
        }

        assert!(
            session.rollback(checkpoint),
            "rolling back mutated overlay must report true"
        );

        {
            let guard = session.state.inner.lock().unwrap();
            assert_eq!(guard.volatile_read_count, 0);
        }
        assert!(session.take_injects().is_empty());
        assert_eq!(
            session
                .evaluate_readonly_macro("{{getvar::hp}}|{{outlet::custom}}")
                .expect("macro readonly eval"),
            "100|"
        );

        let finalized = session.finalize();
        assert_eq!(finalized.local_variables.get("hp"), Some(&json!(100)));
        assert_eq!(finalized.global_variables.get("day"), Some(&json!(1)));
        assert!(!finalized.local_dirty);
        assert!(!finalized.global_dirty);
        assert!(finalized.mutations.is_empty());
        assert!(finalized.injects.is_empty());
        assert!(finalized.errors.is_empty());
        assert_eq!(finalized.duration_ms, 0);
    }

    #[tokio::test]
    async fn tracked_segment_eval_distinguishes_static_and_volatile_reads() {
        let session = build_test_session();

        let plain = session
            .evaluate_segment_in_book_tracked("Pure lore text", "wi:plain", None, None)
            .await
            .expect("plain text");
        assert_eq!(
            plain,
            TrackedSegmentEval {
                rendered: "Pure lore text".to_string(),
                accessed_volatile_state: false,
            }
        );

        let static_reads = session
            .evaluate_segment_in_book_tracked("<%static_reads%>", "wi:static", None, None)
            .await
            .expect("static host reads");
        assert_eq!(
            static_reads,
            TrackedSegmentEval {
                rendered: "Seraphina:v0:1".to_string(),
                accessed_volatile_state: false,
            }
        );

        let read_local = session
            .evaluate_segment_in_book_tracked("<%get_var_local%>", "wi:local", None, None)
            .await
            .expect("local var read");
        assert_eq!(read_local.rendered, "100");
        assert!(read_local.accessed_volatile_state);

        let read_all = session
            .evaluate_segment_in_book_tracked("<%get_all_default%>", "wi:all", None, None)
            .await
            .expect("default scope get_all_vars");
        assert_eq!(read_all.rendered, "1");
        assert!(read_all.accessed_volatile_state);

        let mutated = session
            .evaluate_segment_in_book_tracked("<%set_var_and_inject%>", "wi:set", None, None)
            .await
            .expect("set_var + inject");
        assert!(mutated.accessed_volatile_state);

        let deleted_missing = session
            .evaluate_segment_in_book_tracked("<%del_missing%>", "wi:del", None, None)
            .await
            .expect("del_var missing");
        assert_eq!(deleted_missing.rendered, "false");
        assert!(deleted_missing.accessed_volatile_state);

        let read_chat = session
            .evaluate_segment_in_book_tracked("<%get_chat%>", "wi:chat", None, None)
            .await
            .expect("get_chat");
        assert_eq!(read_chat.rendered, "latest turn");
        assert!(read_chat.accessed_volatile_state);

        let injected = session
            .evaluate_segment_in_book_tracked("<%register_inject%>", "wi:inject", None, None)
            .await
            .expect("register_inject");
        assert!(injected.accessed_volatile_state);

        let macro_mut = session
            .evaluate_segment_in_book_tracked("{{setvar::flag::on}}", "wi:macro", None, None)
            .await
            .expect("macro mutation");
        assert!(macro_mut.accessed_volatile_state);

        // Per-segment delta check: a subsequent static segment must not inherit prior volatile state.
        let static_after = session
            .evaluate_segment_in_book_tracked(
                "Still static {{char}}",
                "wi:static_after",
                None,
                None,
            )
            .await
            .expect("static after volatile");
        assert_eq!(
            static_after,
            TrackedSegmentEval {
                rendered: "Still static Seraphina".to_string(),
                accessed_volatile_state: false,
            }
        );

        let volatile_js = session
            .evaluate_segment_in_book_tracked("<%volatile_js%>", "wi:volatile_js", None, None)
            .await
            .expect("volatile js eval");
        assert_eq!(
            volatile_js,
            TrackedSegmentEval {
                rendered: "1700000000000".to_string(),
                accessed_volatile_state: true,
            }
        );
    }

    #[tokio::test]
    async fn set_var_payload_overflow_is_atomic_even_when_js_catches_error() {
        let session = build_test_session();

        let rendered = session
            .evaluate_segment("<%try_catch_oversized_set_var%>", "wi:oversized", None)
            .await
            .expect("swallowed JS error allows segment to succeed");
        assert_eq!(rendered, "caught_oversized");

        assert_eq!(
            session
                .evaluate_readonly_macro("{{getvar::hp}}|{{getvar::blob}}")
                .expect("macro readonly eval"),
            "100|"
        );

        let finalized = session.finalize();
        assert_eq!(finalized.local_variables.get("hp"), Some(&json!(100)));
        assert!(!finalized.local_variables.contains_key("blob"));
        assert!(!finalized.local_dirty);
        assert!(!finalized.global_dirty);
        assert!(finalized.mutations.is_empty());
        assert!(finalized.errors.is_empty());
    }

    #[tokio::test]
    async fn failed_segment_rolls_back_ejs_and_macro_mutations_and_records_errors() {
        let session = build_test_session();
        session.set_outlet("big".to_string(), "a".repeat(2 * 1024 * 1024));

        let ejs_err = session
            .evaluate_segment_in_book_tracked("<%mutate_then_fail%>", "wi:ejs_fail", None, None)
            .await
            .expect_err("EJS error must propagate");
        assert!(ejs_err.to_string().contains("boom after mutation"));

        {
            let guard = session.state.inner.lock().unwrap();
            assert_eq!(guard.local.get("hp"), Some(&json!(100)));
            assert_eq!(guard.global.get("day"), Some(&json!(1)));
            assert!(!guard.local_dirty);
            assert!(!guard.global_dirty);
            assert!(guard.mutations.is_empty());
            assert!(guard.injects.is_empty());
            assert_eq!(guard.volatile_read_count, 0);
            assert_eq!(guard.errors.len(), 1);
        }

        let macro_err = session
            .evaluate_segment_in_book_tracked(
                "<%mutate_then_macro_overflow%>",
                "wi:macro_fail",
                None,
                None,
            )
            .await
            .expect_err("macro overflow must propagate");
        assert!(macro_err.to_string().contains("exceeds"));

        {
            let guard = session.state.inner.lock().unwrap();
            assert_eq!(guard.local.get("hp"), Some(&json!(100)));
            assert!(!guard.local.contains_key("macro_leak"));
            assert!(!guard.local_dirty);
            assert!(guard.mutations.is_empty());
            assert!(guard.injects.is_empty());
            assert_eq!(guard.volatile_read_count, 0);
            assert_eq!(guard.errors.len(), 2);
        }

        // Direct PromptTemplateHost::subst failure caught in JS must also avoid macro_engine split-brain.
        let caught = session
            .evaluate_segment("<%try_catch_subst_overflow%>", "wi:subst_catch", None)
            .await
            .expect("swallowed subst error allows segment to succeed");
        assert_eq!(caught, "caught_subst_overflow");

        assert_eq!(
            session
                .evaluate_readonly_macro(
                    "{{getvar::hp}}|{{getvar::macro_leak}}|{{getvar::subst_leak}}"
                )
                .expect("macro readonly eval"),
            "100||"
        );

        let finalized = session.finalize();
        assert_eq!(finalized.local_variables.get("hp"), Some(&json!(100)));
        assert_eq!(finalized.global_variables.get("day"), Some(&json!(1)));
        assert!(!finalized.local_variables.contains_key("macro_leak"));
        assert!(!finalized.local_variables.contains_key("subst_leak"));
        assert!(!finalized.local_dirty);
        assert!(!finalized.global_dirty);
        assert!(finalized.mutations.is_empty());
        assert!(finalized.injects.is_empty());
        assert_eq!(finalized.errors.len(), 2);
        assert!(finalized.errors[0].contains("boom after mutation"));
        assert!(finalized.errors[1].contains("exceeds"));
    }

    #[tokio::test]
    async fn macro_dotted_setvar_stays_synced_so_subsequent_readonly_rollback_returns_false() {
        let session = build_test_session();

        let set_res = session
            .evaluate_segment_in_book_tracked(
                "{{setvar::stats.hp::50}}",
                "wi:set_dotted",
                None,
                None,
            )
            .await
            .expect("dotted setvar segment succeeds");
        assert!(set_res.accessed_volatile_state);

        let cp = session.checkpoint();
        let read_res = session
            .evaluate_segment_in_book_tracked("{{getvar::stats.hp}}", "wi:read_dotted", None, None)
            .await
            .expect("read-only dotted getvar segment succeeds");
        assert!(read_res.accessed_volatile_state);
        assert!(
            !session.rollback(cp),
            "rolling back read-only segment after prior dotted {{setvar}} must return false"
        );

        let finalized = session.finalize();
        assert_eq!(
            finalized
                .local_variables
                .get("stats")
                .and_then(|v| v.get("hp")),
            Some(&json!("50"))
        );
    }

    #[tokio::test]
    async fn evaluate_ejs_enabled_reflects_session_configuration() {
        let enabled = build_test_session_with_options(
            true,
            Duration::from_millis(500),
            Duration::from_secs(1),
        );
        assert!(enabled.evaluate_ejs_enabled());

        let disabled = build_test_session_with_options(
            false,
            Duration::from_millis(500),
            Duration::from_secs(1),
        );
        assert!(!disabled.evaluate_ejs_enabled());
    }

    #[tokio::test]
    async fn compile_budget_excludes_external_wait_before_fast_ejs_eval() {
        let session = build_test_session_with_options(
            true,
            Duration::from_millis(500),
            Duration::from_millis(60),
        );

        // Simulate a slow external LLM Reconstructor wait exceeding the 60ms compile budget
        // in wall-clock time; template execution budget must remain completely untouched.
        tokio::time::sleep(Duration::from_millis(120)).await;

        let rendered = session
            .evaluate_segment_in_book("<%static_reads%>", "wi:post_llm", Some("Lore"), None)
            .await
            .expect("fast EJS after slow external await must succeed");
        assert_eq!(rendered, "Seraphina:v0:1");
    }

    #[tokio::test]
    async fn compile_budget_enforces_cumulative_eval_time_across_success_failure_and_rollback() {
        // Case 1: consecutive successful slow evaluations exhaust the cumulative 60ms budget.
        let session_ok = build_test_session_with_options(
            true,
            Duration::from_millis(500),
            Duration::from_millis(60),
        );
        assert_eq!(
            session_ok
                .evaluate_segment_in_book("<%slow_35ms%>", "wi:slow:1", None, None)
                .await
                .expect("first slow eval fits budget"),
            "slow_ok"
        );
        assert_eq!(
            session_ok
                .evaluate_segment_in_book("<%slow_35ms%>", "wi:slow:2", None, None)
                .await
                .expect("second slow eval begins before budget reaches zero"),
            "slow_ok"
        );
        let err = session_ok
            .evaluate_segment_in_book("<%static_reads%>", "wi:slow:3", None, None)
            .await
            .expect_err("cumulative eval time exceeding 60ms must fail subsequent eval");
        assert!(
            matches!(err, ApplicationError::ValidationError(_)),
            "expected ValidationError, got: {err:?}"
        );
        assert!(
            err.to_string()
                .contains("exceeded 60 ms total compile budget"),
            "unexpected budget error message: {err}"
        );

        // Case 2: rolled-back and failed evaluations still charge cumulative execution time so
        // hostile templates cannot bypass the total compile budget.
        let session_fail = build_test_session_with_options(
            true,
            Duration::from_millis(500),
            Duration::from_millis(60),
        );
        let cp = session_fail.checkpoint();
        let _ = session_fail
            .evaluate_segment_in_book("<%slow_35ms%>", "wi:rollback:1", None, None)
            .await
            .expect("speculative slow eval succeeds before rollback");
        session_fail.rollback(cp);

        let eval_err = session_fail
            .evaluate_segment_in_book("<%slow_35ms_fail%>", "wi:fail:2", None, None)
            .await
            .expect_err("failing slow eval propagates error");
        assert!(eval_err.to_string().contains("slow template failed"));

        let budget_err = session_fail
            .evaluate_segment_in_book("<%static_reads%>", "wi:after_fail:3", None, None)
            .await
            .expect_err("rolled-back + failed eval time must still exhaust total compile budget");
        assert!(
            matches!(budget_err, ApplicationError::ValidationError(_)),
            "expected ValidationError, got: {budget_err:?}"
        );
        assert!(
            budget_err
                .to_string()
                .contains("exceeded 60 ms total compile budget"),
            "unexpected budget error message: {budget_err}"
        );
    }
}
