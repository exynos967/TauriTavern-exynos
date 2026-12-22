use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio::sync::watch;
use tt_contracts::prompt_template::{TemplateEvalMode, TemplateInjectDirectiveDto};
use tt_domain::errors::DomainError;

/// Resolved WorldInfo entry payload returned to the EJS runtime so nested `getwi` calls
/// inherit the resolved entry's owning world book context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldInfoLookupResult {
    pub book_name: String,
    pub content: String,
}

/// Synchronous host callback interface exposed inside the QuickJS EJS sandbox.
pub trait PromptTemplateHost: Send + Sync {
    fn get_var(&self, scope: Option<&str>, key: &str) -> Result<Option<Value>, DomainError>;
    fn get_all_vars(&self, _scope: Option<&str>) -> Result<Map<String, Value>, DomainError> {
        Ok(Map::new())
    }
    fn set_var(
        &self,
        scope: Option<&str>,
        key: &str,
        value: Value,
        source_label: Option<&str>,
    ) -> Result<(), DomainError>;
    fn del_var(
        &self,
        scope: Option<&str>,
        key: &str,
        source_label: Option<&str>,
    ) -> Result<bool, DomainError>;
    fn get_wi(
        &self,
        book_name: Option<&str>,
        key_or_comment: &str,
    ) -> Result<Option<Value>, DomainError>;
    fn get_wi_resolved(
        &self,
        book_name: Option<&str>,
        key_or_comment: &str,
        _is_regex: bool,
        _regex_flags: &str,
    ) -> Result<Option<WorldInfoLookupResult>, DomainError> {
        let Some(value) = self.get_wi(book_name, key_or_comment)? else {
            return Ok(None);
        };
        let content = match value {
            Value::String(text) => text,
            other => other.to_string(),
        };
        Ok(Some(WorldInfoLookupResult {
            book_name: book_name.unwrap_or_default().to_string(),
            content,
        }))
    }
    fn get_char(&self, field: Option<&str>) -> Result<Value, DomainError>;
    fn get_chat(&self, index: Option<i64>) -> Result<Value, DomainError>;
    fn get_preset(&self, _field: Option<&str>) -> Result<Value, DomainError> {
        Ok(Value::Null)
    }
    fn get_qr(&self, _set_name: Option<&str>, _label: Option<&str>) -> Result<Value, DomainError> {
        Ok(Value::Null)
    }
    fn subst(&self, text: &str) -> Result<String, DomainError>;
    fn register_inject(&self, directive: TemplateInjectDirectiveDto) -> Result<(), DomainError>;
}

#[derive(Debug, Clone)]
pub struct PromptTemplateEvalRequest {
    pub template: String,
    pub source_label: String,
    pub mode: TemplateEvalMode,
    pub timeout: Duration,
    /// Optional owning WorldInfo book name when evaluating a WorldInfo entry so nested
    /// single-argument `getwi('entry')` inherits the current book before falling back.
    pub current_world_book: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PromptTemplateEvalOutput {
    pub rendered: String,
    pub duration_ms: u64,
    pub injects: Vec<TemplateInjectDirectiveDto>,
    pub accessed_volatile_js: bool,
}

/// Outbound port for evaluating ST-Prompt-Template (EJS) scripts in an isolated JS sandbox.
#[async_trait]
pub trait PromptTemplateEvaluator: Send + Sync {
    fn has_template_syntax(&self, text: &str) -> bool;

    async fn evaluate(
        &self,
        request: PromptTemplateEvalRequest,
        host: Arc<dyn PromptTemplateHost>,
        cancel: watch::Receiver<bool>,
    ) -> Result<PromptTemplateEvalOutput, DomainError>;
}
