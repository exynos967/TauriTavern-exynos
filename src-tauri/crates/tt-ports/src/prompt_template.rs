use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::watch;
use tt_contracts::prompt_template::{TemplateEvalMode, TemplateInjectDirectiveDto};
use tt_domain::errors::DomainError;

/// Synchronous host callback interface exposed inside the QuickJS EJS sandbox.
pub trait PromptTemplateHost: Send + Sync {
    fn get_var(&self, scope: Option<&str>, key: &str) -> Result<Option<Value>, DomainError>;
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
    fn get_char(&self, field: Option<&str>) -> Result<Value, DomainError>;
    fn get_chat(&self, index: Option<i64>) -> Result<Value, DomainError>;
    fn subst(&self, text: &str) -> Result<String, DomainError>;
    fn register_inject(&self, directive: TemplateInjectDirectiveDto) -> Result<(), DomainError>;
}

#[derive(Debug, Clone)]
pub struct PromptTemplateEvalRequest {
    pub template: String,
    pub source_label: String,
    pub mode: TemplateEvalMode,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Default)]
pub struct PromptTemplateEvalOutput {
    pub rendered: String,
    pub duration_ms: u64,
    pub injects: Vec<TemplateInjectDirectiveDto>,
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
