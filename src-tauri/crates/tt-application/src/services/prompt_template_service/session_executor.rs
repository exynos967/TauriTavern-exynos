use std::collections::{HashMap, HashSet};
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

/// Active transaction-bound EJS + Macro evaluation session shared across all segments of one compile.
pub struct TemplateSession {
    pub(super) evaluate_ejs: bool,
    pub(super) evaluator: Arc<dyn PromptTemplateEvaluator>,
    pub(super) state: Arc<TemplateTransactionState>,
    pub(super) compile_deadline: Instant,
    pub(super) segment_timeout: Duration,
    pub(super) compile_timeout_budget: Duration,
}

impl TemplateSession {
    pub fn mode(&self) -> TemplateEvalMode {
        self.state.mode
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
        if text.is_empty() {
            return Ok(String::new());
        }

        let after_ejs = if self.evaluate_ejs && self.evaluator.has_template_syntax(text) {
            let remaining = self
                .compile_deadline
                .saturating_duration_since(Instant::now());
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
            let eval_result = self
                .evaluator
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
                .await;
            match eval_result {
                Ok(output) => {
                    let mut guard = self
                        .state
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.total_duration_ms =
                        guard.total_duration_ms.saturating_add(output.duration_ms);
                    output.rendered
                }
                Err(err) => {
                    self.record_error(err.to_string());
                    return Err(ApplicationError::from(err));
                }
            }
        } else {
            text.to_string()
        };

        // Always run MacroEngine over the rendered text so `{{char}}` / `{{getvar::...}}` /
        // `{{setvar::...}}` interoperate seamlessly with EJS overlay variables.
        self.state
            .subst_with_source(&after_ejs, source_label)
            .map_err(ApplicationError::from)
    }

    /// Returns a cloned snapshot of all preloaded WorldInfo entries (including disabled entries)
    /// ordered by `active_world_books` for 3-mode `@INJECT` and `[GENERATE:BEFORE/AFTER]` scanning.
    pub fn active_world_entries_snapshot(&self) -> Vec<(String, Vec<WorldEntry>)> {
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
    pub(super) macro_engine: MacroEngine,
}

pub(super) struct TemplateTransactionState {
    pub(super) mode: TemplateEvalMode,
    pub(super) inner: Mutex<TransactionOverlay>,
    pub(super) character_json: Value,
    pub(super) preset_json: Value,
    pub(super) quick_replies_json: Value,
    pub(super) chat_messages: Vec<Value>,
    pub(super) active_world_books: Vec<String>,
    pub(super) world_entries_by_book: Mutex<HashMap<String, Vec<WorldEntry>>>,
    pub(super) world_info_repository: Arc<dyn WorldInfoRepository>,
    pub(super) tokio_handle: tokio::runtime::Handle,
}

impl TemplateTransactionState {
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

    fn sync_macro_vars_from_overlay(overlay: &mut TransactionOverlay) {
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

    fn subst_with_source(&self, text: &str, source_label: &str) -> Result<String, DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::sync_macro_vars_from_overlay(&mut guard);

        let before_mutations = guard.macro_engine.mutations().len();
        let rendered = if text.contains("{{") {
            guard
                .macro_engine
                .render_mut(text, MAX_EXPANDED_TEXT_BYTES)?
        } else {
            text.to_string()
        };

        let new_mutations = guard.macro_engine.mutations()[before_mutations..].to_vec();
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

        Ok(rendered)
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
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let target = match Self::normalize_scope(scope) {
            "global" => &guard.global,
            "preset" => &guard.preset,
            "character" => &guard.character,
            "message" => &guard.message,
            "cache" => &guard.cache,
            "initial" => &guard.initial,
            _ => &guard.local,
        };
        Ok(get_path_value(target, key).cloned())
    }

    fn get_all_vars(&self, scope: Option<&str>) -> Result<Map<String, Value>, DomainError> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let target = match Self::normalize_scope(scope) {
            "global" => &guard.global,
            "preset" => &guard.preset,
            "character" => &guard.character,
            "message" => &guard.message,
            "cache" => &guard.cache,
            "initial" => &guard.initial,
            _ => &guard.local,
        };
        Ok(target.clone())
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
        let previous = match effective_scope {
            "global" => get_path_value(&guard.global, key).cloned(),
            "preset" => get_path_value(&guard.preset, key).cloned(),
            "character" => get_path_value(&guard.character, key).cloned(),
            "message" => get_path_value(&guard.message, key).cloned(),
            "cache" => get_path_value(&guard.cache, key).cloned(),
            _ => get_path_value(&guard.local, key).cloned(),
        };
        match effective_scope {
            "global" => {
                try_set_dot_path_value(&mut guard.global, key, value.clone())?;
                validate_variable_payload_size(&guard.global)?;
                guard.global_dirty = true;
            }
            "preset" => {
                try_set_dot_path_value(&mut guard.preset, key, value.clone())?;
                validate_variable_payload_size(&guard.preset)?;
                guard.preset_dirty = true;
            }
            "character" => {
                try_set_dot_path_value(&mut guard.character, key, value.clone())?;
                validate_variable_payload_size(&guard.character)?;
                guard.character_dirty = true;
            }
            "message" => {
                try_set_dot_path_value(&mut guard.message, key, value.clone())?;
                validate_variable_payload_size(&guard.message)?;
                guard.message_dirty = true;
            }
            "cache" => {
                try_set_dot_path_value(&mut guard.cache, key, value.clone())?;
                validate_variable_payload_size(&guard.cache)?;
            }
            _ => {
                try_set_dot_path_value(&mut guard.local, key, value.clone())?;
                validate_variable_payload_size(&guard.local)?;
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
        let Some(field) = field.filter(|s| !s.trim().is_empty()) else {
            return Ok(self.character_json.clone());
        };
        if let Some(obj) = self.character_json.as_object() {
            if let Some(direct) = get_path_value(obj, field) {
                return Ok(direct.clone());
            }
            if let Some(data_obj) = obj.get("data").and_then(Value::as_object)
                && let Some(nested) = get_path_value(data_obj, field)
            {
                return Ok(nested.clone());
            }
        }
        Ok(Value::Null)
    }

    fn get_chat(&self, index: Option<i64>) -> Result<Value, DomainError> {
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
    }

    fn register_inject(&self, directive: TemplateInjectDirectiveDto) -> Result<(), DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
                let comment_lower = entry.comment.to_ascii_lowercase();
                if (comment_lower.contains("[initvar]") || comment_lower == "initvar")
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
