use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::dto::llm_connection_dto::SaveLlmConnectionSecretDto;
use crate::errors::ApplicationError;
use tt_domain::models::llm_connection::{
    LLM_CONNECTION_KIND, LLM_CONNECTION_SCHEMA_VERSION, LlmConnectionDefinition, LlmConnectionId,
    LlmConnectionReverseProxy, LlmConnectionSummary,
};
use tt_domain::models::vertex_ai::VertexAiAuthMode;
use tt_ports::repositories::chat_completion_repository::ChatCompletionSource;
use tt_ports::repositories::llm_connection_repository::{
    LlmConnectionRepository, LlmConnectionSecretWrite,
};
use tt_ports::repositories::settings_repository::SettingsRepository;

use super::chat_completion_service::opencode;

pub(crate) const CONNECTION_PAYLOAD_KEYS: &[&str] = &[
    "chat_completion_source",
    "custom_api_format",
    "model",
    "custom_url",
    "secret_id",
    "reverse_proxy",
    "proxy_password",
    "custom_prompt_post_processing",
    "custom_include_headers",
    "custom_include_body",
    "custom_exclude_body",
    "custom_claude_prompt_caching",
    "custom_openai_responses_websocket",
];

const ALLOWED_CUSTOM_API_FORMATS: &[&str] = &[
    "openai_compat",
    "openai_responses",
    "claude_messages",
    "gemini_interactions",
    "gemini_generate_content",
];

const ADAPTER_HINT_ENABLED: &str = "enabled";
const OPENAI_RESPONSES_MODE_WEBSOCKET: &str = "websocket";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceSpecificValueKind {
    NonEmptyString,
    Boolean,
}

#[derive(Debug, Clone, Copy)]
struct SourceSpecificFieldSpec {
    key: &'static str,
    source: ChatCompletionSource,
    kind: SourceSpecificValueKind,
}

const fn spec(key: &'static str, source: ChatCompletionSource) -> SourceSpecificFieldSpec {
    SourceSpecificFieldSpec {
        key,
        source,
        kind: SourceSpecificValueKind::NonEmptyString,
    }
}

const fn spec_bool(key: &'static str, source: ChatCompletionSource) -> SourceSpecificFieldSpec {
    SourceSpecificFieldSpec {
        key,
        source,
        kind: SourceSpecificValueKind::Boolean,
    }
}

const SOURCE_SPECIFIC_FIELD_SPECS: &[SourceSpecificFieldSpec] = {
    use ChatCompletionSource as S;
    &[
        spec("opencode_endpoint", S::OpenCode),
        spec("opencode_api_format", S::OpenCode),
        spec("vertexai_auth_mode", S::VertexAi),
        spec("vertexai_region", S::VertexAi),
        spec("vertexai_express_project_id", S::VertexAi),
        spec("zai_endpoint", S::Zai),
        spec("siliconflow_endpoint", S::SiliconFlow),
        spec("minimax_endpoint", S::MiniMax),
        spec("moonshot_endpoint", S::Moonshot),
        spec("pollinations_endpoint", S::Pollinations),
        spec("workers_ai_account_id", S::WorkersAi),
        spec("nanogpt_provider", S::NanoGpt),
        spec_bool("nanogpt_payg_override", S::NanoGpt),
        spec("aws_bedrock_region", S::AwsBedrock),
        spec_bool("aws_bedrock_use_custom_template", S::AwsBedrock),
        spec("aws_bedrock_custom_template", S::AwsBedrock),
        spec("aws_bedrock_custom_response_path", S::AwsBedrock),
        spec("aws_bedrock_custom_stream_path", S::AwsBedrock),
    ]
};

/// Extracts all connection routing, authentication, proxy, adapter-hint, and
/// source-specific fields written by [`LlmConnectionService::apply_connection_to_payload`],
/// excluding `model` and all chat generation fields (`messages`, `tools`, `stream`,
/// `temperature`, `max_tokens`, etc.).
pub(crate) fn extract_connection_routing_fields(
    payload: &Map<String, Value>,
) -> Map<String, Value> {
    let mut routing = Map::new();
    for &key in CONNECTION_PAYLOAD_KEYS {
        if key == "model" {
            continue;
        }
        if let Some(value) = payload.get(key)
            && !value.is_null()
        {
            routing.insert(key.to_string(), value.clone());
        }
    }
    for spec in SOURCE_SPECIFIC_FIELD_SPECS {
        if let Some(value) = payload.get(spec.key)
            && !value.is_null()
        {
            routing.insert(spec.key.to_string(), value.clone());
        }
    }
    routing
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLlmModelBinding {
    pub mode: String,
    pub connection_ref: String,
    pub connection_display_name: String,
    pub chat_completion_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_api_format: Option<String>,
    pub model_id: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub source_specific: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<ResolvedLlmSecretRef>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLlmSecretRef {
    pub key: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_snapshot: Option<String>,
}

pub struct LlmConnectionService {
    repository: Arc<dyn LlmConnectionRepository>,
    settings_repository: Arc<dyn SettingsRepository>,
}

struct ResolvedConnectionBinding {
    connection_ref: String,
    connection: LlmConnectionDefinition,
    source: ChatCompletionSource,
    custom_api_format: Option<String>,
    reverse_proxy: Option<(String, String)>,
    model_id: String,
}

impl ResolvedConnectionBinding {
    fn model_binding(&self) -> ResolvedLlmModelBinding {
        ResolvedLlmModelBinding {
            mode: "connectionRef".to_string(),
            connection_ref: self.connection_ref.clone(),
            connection_display_name: self.connection.display_name.clone(),
            chat_completion_source: self.source.key().to_string(),
            custom_api_format: self.custom_api_format.clone(),
            model_id: self.model_id.clone(),
            source_specific: self.connection.endpoint.source_specific.clone(),
            secret_ref: self.connection.auth.secret_ref.as_ref().map(|secret_ref| {
                ResolvedLlmSecretRef {
                    key: secret_ref.key.trim().to_string(),
                    id: secret_ref.id.trim().to_string(),
                    label_snapshot: trimmed_option(secret_ref.label_snapshot.as_deref())
                        .map(str::to_string),
                }
            }),
        }
    }
}

impl LlmConnectionService {
    pub fn new(
        repository: Arc<dyn LlmConnectionRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
    ) -> Self {
        Self {
            repository,
            settings_repository,
        }
    }

    pub async fn list_connections(&self) -> Result<Vec<LlmConnectionSummary>, ApplicationError> {
        self.repository
            .list_connections()
            .await
            .map_err(ApplicationError::from)
    }

    pub async fn load_connection(
        &self,
        connection_id: &str,
    ) -> Result<Option<LlmConnectionDefinition>, ApplicationError> {
        let id =
            LlmConnectionId::parse(connection_id).map_err(ApplicationError::ValidationError)?;
        let Some(connection) = self.repository.load_connection(&id).await? else {
            return Ok(None);
        };
        self.validate_connection(&connection)?;
        Ok(Some(connection))
    }

    pub async fn save_connection(
        &self,
        connection: LlmConnectionDefinition,
    ) -> Result<(), ApplicationError> {
        self.save_connection_with_options(connection, false).await
    }

    pub async fn save_connection_with_options(
        &self,
        connection: LlmConnectionDefinition,
        create_only: bool,
    ) -> Result<(), ApplicationError> {
        self.save_connection_with_secret(connection, create_only, None)
            .await
            .map(|_| ())
    }

    pub async fn save_connection_with_secret(
        &self,
        mut connection: LlmConnectionDefinition,
        create_only: bool,
        secret: Option<SaveLlmConnectionSecretDto>,
    ) -> Result<LlmConnectionDefinition, ApplicationError> {
        if let Some(secret_dto) = secret {
            let trimmed_key = secret_dto.key.trim();
            let trimmed_value = secret_dto.value.trim();
            if trimmed_value.is_empty() {
                return Err(ApplicationError::ValidationError(
                    "llm_connection.secret_value_required: secret.value cannot be empty"
                        .to_string(),
                ));
            }
            connection.auth.secret_ref = None;
            let source = self.validate_connection(&connection)?;
            let expected_key = expected_secret_key(&connection, source)?;
            if trimmed_key.is_empty() {
                return Err(ApplicationError::ValidationError(
                    "llm_connection.secret_key_required: secret.key cannot be empty".to_string(),
                ));
            }
            if trimmed_key != expected_key {
                return Err(ApplicationError::ValidationError(format!(
                    "llm_connection.secret_key_mismatch: expected secret.key `{expected_key}` for source `{}`",
                    source.key()
                )));
            }
            let label = secret_dto
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| connection.display_name.trim())
                .to_string();
            let secret_write = LlmConnectionSecretWrite {
                key: expected_key.to_string(),
                value: trimmed_value.to_string(),
                label,
            };
            self.repository
                .save_connection_with_secret(&connection, create_only, Some(&secret_write))
                .await
                .map_err(ApplicationError::from)
        } else {
            self.validate_connection(&connection)?;
            self.repository
                .save_connection_with_secret(&connection, create_only, None)
                .await
                .map_err(ApplicationError::from)
        }
    }

    pub async fn delete_connection(&self, connection_id: &str) -> Result<(), ApplicationError> {
        let id =
            LlmConnectionId::parse(connection_id).map_err(ApplicationError::ValidationError)?;
        self.repository
            .delete_connection(&id)
            .await
            .map_err(ApplicationError::from)
    }

    pub async fn apply_connection_to_payload(
        &self,
        connection_ref: &str,
        model_id: &str,
        payload: &mut Map<String, Value>,
    ) -> Result<ResolvedLlmModelBinding, ApplicationError> {
        let resolved = self
            .resolve_connection_binding(connection_ref, model_id)
            .await?;

        let binding = resolved.model_binding();

        for key in CONNECTION_PAYLOAD_KEYS {
            payload.remove(*key);
        }
        for spec in SOURCE_SPECIFIC_FIELD_SPECS {
            payload.remove(spec.key);
        }

        payload.insert(
            "chat_completion_source".to_string(),
            Value::String(resolved.source.key().to_string()),
        );
        payload.insert("model".to_string(), Value::String(resolved.model_id));

        if let Some(format) = resolved.custom_api_format {
            payload.insert("custom_api_format".to_string(), Value::String(format));
        }

        if let Some(base_url) = trimmed_option(resolved.connection.endpoint.base_url.as_deref()) {
            payload.insert(
                "custom_url".to_string(),
                Value::String(base_url.to_string()),
            );
        }

        for (key, value) in &resolved.connection.endpoint.source_specific {
            payload.insert(key.clone(), value.clone());
        }

        if let Some(secret_ref) = &resolved.connection.auth.secret_ref {
            payload.insert(
                "secret_id".to_string(),
                Value::String(secret_ref.id.trim().to_string()),
            );
        }

        if let Some((url, password)) = resolved.reverse_proxy {
            payload.insert("reverse_proxy".to_string(), Value::String(url));
            payload.insert("proxy_password".to_string(), Value::String(password));
        }

        let hints = &resolved.connection.adapter_hints;
        for (key, value) in [
            (
                "custom_prompt_post_processing",
                hints.prompt_post_processing.as_deref(),
            ),
            (
                "custom_include_headers",
                hints.custom_include_headers.as_deref(),
            ),
            ("custom_include_body", hints.custom_include_body.as_deref()),
            ("custom_exclude_body", hints.custom_exclude_body.as_deref()),
        ] {
            if let Some(value) = trimmed_option(value) {
                payload.insert(key.to_string(), Value::String(value.to_string()));
            }
        }
        if trimmed_option(hints.claude_prompt_caching.as_deref()) == Some(ADAPTER_HINT_ENABLED) {
            payload.insert(
                "custom_claude_prompt_caching".to_string(),
                Value::Bool(true),
            );
        }
        if trimmed_option(hints.openai_responses_mode.as_deref())
            == Some(OPENAI_RESPONSES_MODE_WEBSOCKET)
        {
            payload.insert(
                "custom_openai_responses_websocket".to_string(),
                Value::Bool(true),
            );
        }

        Ok(binding)
    }

    /// The proxy URL and password; `None` when the preset has no URL.
    async fn resolve_reverse_proxy(
        &self,
        proxy: &LlmConnectionReverseProxy,
    ) -> Result<Option<(String, String)>, ApplicationError> {
        let preset = match proxy {
            LlmConnectionReverseProxy::Url { url } => {
                return Ok(Some((url.trim().to_string(), String::new())));
            }
            LlmConnectionReverseProxy::Preset { preset } => preset.trim(),
        };
        let stored = self.settings_repository.load_shared_user_settings().await?;
        let proxies: Option<Value> = stored.settings.get(&["proxies"]).map_err(|error| {
            ApplicationError::ValidationError(format!("Invalid settings proxies: {error}"))
        })?;
        let saved = proxies
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|proxies| {
                proxies
                    .iter()
                    .find(|proxy| proxy.get("name").and_then(Value::as_str) == Some(preset))
            })
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "llm_connection.proxy_preset_missing: proxy preset `{preset}` was not found"
                ))
            })?;
        let url = saved
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if url.is_empty() {
            return Ok(None);
        }
        let password = saved
            .get("password")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(Some((url.to_string(), password.to_string())))
    }

    pub async fn resolve_model_binding(
        &self,
        connection_ref: &str,
        model_id: &str,
    ) -> Result<ResolvedLlmModelBinding, ApplicationError> {
        self.resolve_connection_binding(connection_ref, model_id)
            .await
            .map(|resolved| resolved.model_binding())
    }

    pub fn validate_connection(
        &self,
        connection: &LlmConnectionDefinition,
    ) -> Result<ChatCompletionSource, ApplicationError> {
        validate_connection(connection)
    }

    async fn resolve_connection_binding(
        &self,
        connection_ref: &str,
        model_id: &str,
    ) -> Result<ResolvedConnectionBinding, ApplicationError> {
        let connection_ref = connection_ref.trim();
        if connection_ref.is_empty() {
            return Err(ApplicationError::ValidationError(
                "agent.model_connection_ref_required: model.connectionRef cannot be empty"
                    .to_string(),
            ));
        }
        let model_id = model_id.trim();
        if model_id.is_empty() {
            return Err(ApplicationError::ValidationError(
                "agent.model_id_required: model.modelId cannot be empty".to_string(),
            ));
        }

        let id =
            LlmConnectionId::parse(connection_ref).map_err(ApplicationError::ValidationError)?;
        let connection = self.repository.load_connection(&id).await?.ok_or_else(|| {
            ApplicationError::NotFound(format!(
                "llm_connection.not_found: LLM connection `{}` does not exist",
                id.as_str()
            ))
        })?;
        let source = self.validate_connection(&connection)?;
        let custom_api_format = normalized_custom_api_format(&connection);
        let reverse_proxy = match connection.routing.reverse_proxy.as_ref() {
            Some(proxy) => self.resolve_reverse_proxy(proxy).await?,
            None => None,
        };

        Ok(ResolvedConnectionBinding {
            connection_ref: id.as_str().to_string(),
            connection,
            source,
            custom_api_format,
            reverse_proxy,
            model_id: model_id.to_string(),
        })
    }
}

fn validate_connection(
    connection: &LlmConnectionDefinition,
) -> Result<ChatCompletionSource, ApplicationError> {
    if connection.schema_version != LLM_CONNECTION_SCHEMA_VERSION {
        return Err(ApplicationError::ValidationError(format!(
            "llm_connection.schema_unsupported: schemaVersion {} is unsupported",
            connection.schema_version
        )));
    }
    if connection.kind != LLM_CONNECTION_KIND {
        return Err(ApplicationError::ValidationError(format!(
            "llm_connection.kind_invalid: kind must be {LLM_CONNECTION_KIND}"
        )));
    }
    if connection.display_name.trim().is_empty() {
        return Err(ApplicationError::ValidationError(
            "llm_connection.display_name_required: displayName cannot be empty".to_string(),
        ));
    }

    let source = ChatCompletionSource::parse(&connection.provider.chat_completion_source)
        .ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "llm_connection.source_unsupported: unsupported chatCompletionSource `{}`",
                connection.provider.chat_completion_source
            ))
        })?;

    validate_custom_api_format(connection, source)?;
    validate_endpoint(connection, source)?;
    validate_source_specific(connection, source)?;
    validate_auth(connection, source)?;
    validate_routing(connection, source)?;
    validate_adapter_hints(connection, source)?;

    Ok(source)
}

fn validate_adapter_hints(
    connection: &LlmConnectionDefinition,
    source: ChatCompletionSource,
) -> Result<(), ApplicationError> {
    let format = normalized_custom_api_format(connection);
    validate_custom_adapter_hint(
        connection.adapter_hints.claude_prompt_caching.as_deref(),
        source,
        format.as_deref(),
        ADAPTER_HINT_ENABLED,
        "claude_messages",
        "claude_prompt_caching",
        "claudePromptCaching",
    )?;
    validate_custom_adapter_hint(
        connection.adapter_hints.openai_responses_mode.as_deref(),
        source,
        format.as_deref(),
        OPENAI_RESPONSES_MODE_WEBSOCKET,
        "openai_responses",
        "openai_responses_mode",
        "openaiResponsesMode",
    )
}

fn validate_custom_adapter_hint(
    value: Option<&str>,
    source: ChatCompletionSource,
    format: Option<&str>,
    expected_value: &str,
    required_format: &str,
    error_key: &str,
    field_name: &str,
) -> Result<(), ApplicationError> {
    let Some(value) = value else {
        return Ok(());
    };
    let value = value.trim();
    if value != expected_value {
        return Err(ApplicationError::ValidationError(format!(
            "llm_connection.{error_key}_unsupported: unsupported adapterHints.{field_name} `{value}`"
        )));
    }
    if source != ChatCompletionSource::Custom || format != Some(required_format) {
        return Err(ApplicationError::ValidationError(format!(
            "llm_connection.{error_key}_format_mismatch: adapterHints.{field_name} requires customApiFormat={required_format}"
        )));
    }
    Ok(())
}

fn validate_custom_api_format(
    connection: &LlmConnectionDefinition,
    source: ChatCompletionSource,
) -> Result<(), ApplicationError> {
    let Some(format) = normalized_custom_api_format(connection) else {
        return Ok(());
    };

    if source != ChatCompletionSource::Custom {
        return Err(ApplicationError::ValidationError(
            "llm_connection.custom_api_format_non_custom: customApiFormat is only valid for chatCompletionSource=custom"
                .to_string(),
        ));
    }
    if !ALLOWED_CUSTOM_API_FORMATS.contains(&format.as_str()) {
        return Err(ApplicationError::ValidationError(format!(
            "llm_connection.custom_api_format_unsupported: unsupported customApiFormat `{format}`"
        )));
    }
    Ok(())
}

fn validate_endpoint(
    connection: &LlmConnectionDefinition,
    source: ChatCompletionSource,
) -> Result<(), ApplicationError> {
    if let Some(base_url) = connection.endpoint.base_url.as_deref() {
        if base_url.trim().is_empty() {
            return Err(ApplicationError::ValidationError(
                "llm_connection.base_url_empty: endpoint.baseUrl cannot be empty".to_string(),
            ));
        }
        if source != ChatCompletionSource::Custom {
            return Err(ApplicationError::ValidationError(
                "llm_connection.base_url_non_custom: endpoint.baseUrl is only valid for chatCompletionSource=custom"
                    .to_string(),
            ));
        }
    } else if source == ChatCompletionSource::Custom {
        return Err(ApplicationError::ValidationError(
            "llm_connection.custom_base_url_required: custom connections require endpoint.baseUrl"
                .to_string(),
        ));
    }

    Ok(())
}

fn validate_source_specific(
    connection: &LlmConnectionDefinition,
    source: ChatCompletionSource,
) -> Result<(), ApplicationError> {
    for (key, value) in &connection.endpoint.source_specific {
        let spec = source_specific_field_spec(key).ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "llm_connection.source_specific_unknown: unsupported sourceSpecific key `{key}`"
            ))
        })?;
        if spec.source != source {
            return Err(ApplicationError::ValidationError(format!(
                "llm_connection.source_specific_source_mismatch: sourceSpecific.{key} is not valid for source `{}`",
                source.key()
            )));
        }
        match spec.kind {
            SourceSpecificValueKind::Boolean => {
                if !value.is_boolean() {
                    return Err(ApplicationError::ValidationError(format!(
                        "llm_connection.source_specific_type_invalid: sourceSpecific.{key} must be boolean"
                    )));
                }
            }
            SourceSpecificValueKind::NonEmptyString => {
                if value.as_str().is_none_or(|text| text.trim().is_empty()) {
                    return Err(ApplicationError::ValidationError(format!(
                        "llm_connection.source_specific_type_invalid: sourceSpecific.{key} must be a non-empty string"
                    )));
                }
            }
        }
    }

    if source == ChatCompletionSource::OpenCode {
        opencode::resolve_format(
            connection
                .endpoint
                .source_specific
                .get("opencode_endpoint")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            connection
                .endpoint
                .source_specific
                .get("opencode_api_format")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )?;
    }

    if source == ChatCompletionSource::WorkersAi
        && !connection
            .endpoint
            .source_specific
            .contains_key("workers_ai_account_id")
    {
        return Err(ApplicationError::ValidationError(
            "llm_connection.workers_ai_account_required: sourceSpecific.workers_ai_account_id is required for workers_ai"
                .to_string(),
        ));
    }

    validate_aws_bedrock_source_specific(connection, source)?;
    Ok(())
}

fn source_specific_field_spec(key: &str) -> Option<&'static SourceSpecificFieldSpec> {
    SOURCE_SPECIFIC_FIELD_SPECS
        .iter()
        .find(|spec| spec.key == key)
}

fn validate_aws_bedrock_source_specific(
    connection: &LlmConnectionDefinition,
    source: ChatCompletionSource,
) -> Result<(), ApplicationError> {
    if source != ChatCompletionSource::AwsBedrock {
        return Ok(());
    }
    let use_custom_template = connection
        .endpoint
        .source_specific
        .get("aws_bedrock_use_custom_template")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !use_custom_template {
        return Ok(());
    }
    for key in [
        "aws_bedrock_custom_template",
        "aws_bedrock_custom_response_path",
    ] {
        if connection
            .endpoint
            .source_specific
            .get(key)
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(ApplicationError::ValidationError(format!(
                "llm_connection.aws_bedrock_custom_template_incomplete: sourceSpecific.{key} is required when sourceSpecific.aws_bedrock_use_custom_template is true"
            )));
        }
    }
    Ok(())
}

fn validate_auth(
    connection: &LlmConnectionDefinition,
    source: ChatCompletionSource,
) -> Result<(), ApplicationError> {
    let Some(secret_ref) = &connection.auth.secret_ref else {
        return Ok(());
    };
    if secret_ref.key.trim().is_empty() {
        return Err(ApplicationError::ValidationError(
            "llm_connection.secret_key_required: auth.secretRef.key cannot be empty".to_string(),
        ));
    }
    if secret_ref.id.trim().is_empty() {
        return Err(ApplicationError::ValidationError(
            "llm_connection.secret_id_required: auth.secretRef.id cannot be empty".to_string(),
        ));
    }

    let expected = expected_secret_key(connection, source)?;
    if secret_ref.key.trim() != expected {
        return Err(ApplicationError::ValidationError(format!(
            "llm_connection.secret_key_mismatch: expected auth.secretRef.key `{expected}` for source `{}`",
            source.key()
        )));
    }

    Ok(())
}

fn validate_routing(
    connection: &LlmConnectionDefinition,
    source: ChatCompletionSource,
) -> Result<(), ApplicationError> {
    let Some(reverse_proxy) = connection.routing.reverse_proxy.as_ref() else {
        return Ok(());
    };
    let value = match reverse_proxy {
        LlmConnectionReverseProxy::Url { url } => url,
        LlmConnectionReverseProxy::Preset { preset } => preset,
    };
    if value.trim().is_empty() {
        return Err(ApplicationError::ValidationError(
            "llm_connection.reverse_proxy_empty: reverse proxy URL or preset cannot be empty"
                .to_string(),
        ));
    }
    if !source.supports_reverse_proxy() {
        return Err(ApplicationError::ValidationError(format!(
            "llm_connection.reverse_proxy_unsupported: source `{}` does not support reverse proxy routing",
            source.key()
        )));
    }
    Ok(())
}

fn normalized_custom_api_format(connection: &LlmConnectionDefinition) -> Option<String> {
    connection
        .provider
        .custom_api_format
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
}

fn expected_secret_key(
    connection: &LlmConnectionDefinition,
    source: ChatCompletionSource,
) -> Result<&'static str, ApplicationError> {
    if source != ChatCompletionSource::VertexAi {
        return Ok(source.secret_key());
    }

    let mode = connection
        .endpoint
        .source_specific
        .get("vertexai_auth_mode")
        .and_then(Value::as_str)
        .unwrap_or_default();
    VertexAiAuthMode::parse(mode)
        .map(VertexAiAuthMode::secret_key)
        .map_err(|_| {
            ApplicationError::ValidationError(format!(
                "llm_connection.vertexai_auth_mode_unsupported: unsupported vertexai_auth_mode `{}`",
                mode.trim()
            ))
        })
}

fn trimmed_option(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use crate::services::agent_run_retention_test_support::TestSettingsRepository;
    use serde_json::{Map, json};

    use super::{LlmConnectionService, extract_connection_routing_fields, validate_connection};
    use tt_domain::models::llm_connection::{
        LLM_CONNECTION_KIND, LLM_CONNECTION_SCHEMA_VERSION, LlmConnectionAdapterHints,
        LlmConnectionAuth, LlmConnectionCapabilities, LlmConnectionDefinition,
        LlmConnectionEndpoint, LlmConnectionId, LlmConnectionProvider, LlmConnectionRouting,
        LlmConnectionSecretRef,
    };

    fn openrouter_connection() -> LlmConnectionDefinition {
        LlmConnectionDefinition {
            schema_version: LLM_CONNECTION_SCHEMA_VERSION,
            kind: LLM_CONNECTION_KIND.to_string(),
            id: LlmConnectionId::parse("openrouter-main").unwrap(),
            display_name: "OpenRouter Main".to_string(),
            description: None,
            provider: LlmConnectionProvider {
                chat_completion_source: "openrouter".to_string(),
                custom_api_format: None,
            },
            endpoint: LlmConnectionEndpoint::default(),
            auth: LlmConnectionAuth {
                secret_ref: Some(LlmConnectionSecretRef {
                    key: "api_key_openrouter".to_string(),
                    id: "secret-1".to_string(),
                    label_snapshot: Some("Main".to_string()),
                }),
            },
            routing: LlmConnectionRouting::default(),
            adapter_hints: LlmConnectionAdapterHints::default(),
            capabilities: LlmConnectionCapabilities::default(),
        }
    }

    fn bedrock_connection() -> LlmConnectionDefinition {
        let mut connection = openrouter_connection();
        connection.id = LlmConnectionId::parse("bedrock-main").unwrap();
        connection.display_name = "Bedrock Main".to_string();
        connection.provider.chat_completion_source = "aws_bedrock".to_string();
        connection.auth.secret_ref.as_mut().unwrap().key = "api_key_aws_bedrock".to_string();
        connection
            .endpoint
            .source_specific
            .insert("aws_bedrock_region".to_string(), json!("us-west-2"));
        connection
    }

    fn custom_connection(format: &str) -> LlmConnectionDefinition {
        let mut connection = openrouter_connection();
        connection.id = LlmConnectionId::parse("custom-main").unwrap();
        connection.display_name = "Custom Main".to_string();
        connection.provider.chat_completion_source = "custom".to_string();
        connection.provider.custom_api_format = Some(format.to_string());
        connection.endpoint.base_url = Some("https://example.test/v1".to_string());
        connection.auth.secret_ref.as_mut().unwrap().key = "api_key_custom".to_string();
        connection
    }

    struct TestRepo {
        connection: LlmConnectionDefinition,
    }

    #[async_trait::async_trait]
    impl tt_ports::repositories::llm_connection_repository::LlmConnectionRepository for TestRepo {
        async fn list_connections(
            &self,
        ) -> Result<
            Vec<tt_domain::models::llm_connection::LlmConnectionSummary>,
            tt_domain::errors::DomainError,
        > {
            Ok(vec![self.connection.summary()])
        }

        async fn load_connection(
            &self,
            _id: &tt_domain::models::llm_connection::LlmConnectionId,
        ) -> Result<Option<LlmConnectionDefinition>, tt_domain::errors::DomainError> {
            Ok(Some(self.connection.clone()))
        }

        async fn save_connection(
            &self,
            _connection: &LlmConnectionDefinition,
        ) -> Result<(), tt_domain::errors::DomainError> {
            Ok(())
        }

        async fn delete_connection(
            &self,
            _id: &tt_domain::models::llm_connection::LlmConnectionId,
        ) -> Result<(), tt_domain::errors::DomainError> {
            Ok(())
        }
    }

    #[test]
    fn validate_rejects_secret_namespace_mismatch() {
        let mut connection = openrouter_connection();
        connection.auth.secret_ref.as_mut().unwrap().key = "api_key_openai".to_string();

        let error = validate_connection(&connection).unwrap_err();
        assert!(error.to_string().contains("secret_key_mismatch"));
    }

    #[test]
    fn validate_rejects_source_specific_provider_mismatch() {
        let mut connection = openrouter_connection();
        connection.endpoint.source_specific.insert(
            "workers_ai_account_id".to_string(),
            json!("cloudflare-account"),
        );

        let error = validate_connection(&connection).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("source_specific_source_mismatch")
        );
    }

    #[test]
    fn validate_opencode_source_specific_contract() {
        let mut connection = openrouter_connection();
        connection.provider.chat_completion_source = "opencode".to_string();
        connection.auth.secret_ref.as_mut().unwrap().key = "api_key_opencode".to_string();
        connection
            .endpoint
            .source_specific
            .insert("opencode_api_format".to_string(), json!("gemini"));

        for endpoint in ["zen", "go"] {
            connection
                .endpoint
                .source_specific
                .insert("opencode_endpoint".to_string(), json!(endpoint));
            validate_connection(&connection).expect("every OpenCode service should support Gemini");
        }
    }

    #[test]
    fn validate_accepts_bedrock_source_specific_contract() {
        let mut connection = bedrock_connection();
        connection
            .endpoint
            .source_specific
            .insert("aws_bedrock_use_custom_template".to_string(), json!(true));
        connection.endpoint.source_specific.insert(
            "aws_bedrock_custom_template".to_string(),
            json!("{\"messages\":{{messages}}}"),
        );
        connection.endpoint.source_specific.insert(
            "aws_bedrock_custom_response_path".to_string(),
            json!("output.text"),
        );

        validate_connection(&connection).expect("bedrock sourceSpecific should validate");
    }

    #[test]
    fn validate_rejects_incomplete_bedrock_custom_template_contract() {
        let mut connection = bedrock_connection();
        connection
            .endpoint
            .source_specific
            .insert("aws_bedrock_use_custom_template".to_string(), json!(true));

        let error = validate_connection(&connection).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("aws_bedrock_custom_template_incomplete")
        );
    }

    #[test]
    fn validate_adapter_hints_require_the_matching_custom_format() {
        let mut responses = custom_connection("openai_responses");
        responses.adapter_hints.openai_responses_mode = Some(String::new());
        let error = validate_connection(&responses).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("openai_responses_mode_unsupported")
        );

        responses.adapter_hints.openai_responses_mode = Some("websocket".to_string());
        validate_connection(&responses).expect("Responses WebSocket hint should validate");

        responses.provider.custom_api_format = Some("openai_compat".to_string());
        let error = validate_connection(&responses).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("openai_responses_mode_format_mismatch")
        );

        let mut claude = custom_connection("claude_messages");
        claude.adapter_hints.claude_prompt_caching = Some("enabled".to_string());
        validate_connection(&claude).expect("Claude prompt caching hint should validate");
    }

    #[tokio::test]
    async fn apply_responses_connection_materializes_websocket_opt_in() {
        let mut connection = custom_connection("openai_responses");
        connection.adapter_hints.openai_responses_mode = Some("websocket".to_string());
        let service = LlmConnectionService::new(
            std::sync::Arc::new(TestRepo { connection }),
            TestSettingsRepository::new(),
        );
        let mut payload = json!({
            "custom_claude_prompt_caching": true,
            "custom_openai_responses_websocket": false,
            "enable_web_search": true,
            "messages": []
        })
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);

        service
            .apply_connection_to_payload("custom-main", "deepseek-chat", &mut payload)
            .await
            .expect("connection overlay");

        assert_eq!(payload["custom_openai_responses_websocket"], true);
        assert_eq!(payload["enable_web_search"], true);
        assert!(payload.get("custom_claude_prompt_caching").is_none());
    }

    #[tokio::test]
    async fn apply_connection_overlays_and_clears_stale_payload_fields() {
        let service = LlmConnectionService::new(
            std::sync::Arc::new(TestRepo {
                connection: openrouter_connection(),
            }),
            TestSettingsRepository::new(),
        );
        let mut payload = json!({
            "chat_completion_source": "custom",
            "custom_api_format": "gemini_interactions",
            "custom_url": "https://old.example/v1",
            "model": "old-model",
            "messages": []
        })
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);

        let resolved = service
            .apply_connection_to_payload("openrouter-main", "anthropic/claude-sonnet", &mut payload)
            .await
            .expect("connection overlay");

        assert_eq!(resolved.chat_completion_source, "openrouter");
        assert_eq!(
            payload
                .get("chat_completion_source")
                .and_then(|v| v.as_str()),
            Some("openrouter")
        );
        assert_eq!(
            payload.get("model").and_then(|v| v.as_str()),
            Some("anthropic/claude-sonnet")
        );
        assert!(payload.get("custom_api_format").is_none());
        assert!(payload.get("custom_url").is_none());
        assert_eq!(
            payload.get("secret_id").and_then(|v| v.as_str()),
            Some("secret-1")
        );
    }

    #[tokio::test]
    async fn apply_bedrock_connection_overlays_source_specific_and_clears_stale_fields() {
        let service = LlmConnectionService::new(
            std::sync::Arc::new(TestRepo {
                connection: bedrock_connection(),
            }),
            TestSettingsRepository::new(),
        );
        let mut payload = json!({
            "chat_completion_source": "workers_ai",
            "workers_ai_account_id": "stale-account",
            "nanogpt_payg_override": true,
            "aws_bedrock_region": "eu-central-1",
            "messages": []
        })
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);

        let resolved = service
            .apply_connection_to_payload("bedrock-main", "us.amazon.nova-pro-v1:0", &mut payload)
            .await
            .expect("connection overlay");

        assert_eq!(resolved.chat_completion_source, "aws_bedrock");
        assert_eq!(
            payload.get("aws_bedrock_region").and_then(|v| v.as_str()),
            Some("us-west-2")
        );
        assert!(payload.get("workers_ai_account_id").is_none());
        assert!(payload.get("nanogpt_payg_override").is_none());
    }

    #[derive(Default)]
    struct MutableTestRepo {
        items: std::sync::Mutex<std::collections::HashMap<String, LlmConnectionDefinition>>,
    }

    #[async_trait::async_trait]
    impl tt_ports::repositories::llm_connection_repository::LlmConnectionRepository
        for MutableTestRepo
    {
        async fn list_connections(
            &self,
        ) -> Result<
            Vec<tt_domain::models::llm_connection::LlmConnectionSummary>,
            tt_domain::errors::DomainError,
        > {
            Ok(self
                .items
                .lock()
                .unwrap()
                .values()
                .map(LlmConnectionDefinition::summary)
                .collect())
        }

        async fn load_connection(
            &self,
            id: &LlmConnectionId,
        ) -> Result<Option<LlmConnectionDefinition>, tt_domain::errors::DomainError> {
            Ok(self.items.lock().unwrap().get(id.as_str()).cloned())
        }

        async fn save_connection(
            &self,
            connection: &LlmConnectionDefinition,
        ) -> Result<(), tt_domain::errors::DomainError> {
            self.items
                .lock()
                .unwrap()
                .insert(connection.id.as_str().to_string(), connection.clone());
            Ok(())
        }

        async fn delete_connection(
            &self,
            id: &LlmConnectionId,
        ) -> Result<(), tt_domain::errors::DomainError> {
            self.items.lock().unwrap().remove(id.as_str());
            Ok(())
        }
    }

    #[tokio::test]
    async fn save_connection_with_options_create_only_rejects_duplicate_and_allows_upsert() {
        let repo = std::sync::Arc::new(MutableTestRepo::default());
        let service = LlmConnectionService::new(repo.clone(), TestSettingsRepository::new());

        let initial = openrouter_connection();
        service
            .save_connection_with_options(initial.clone(), true)
            .await
            .expect("initial create_only save succeeds");

        let mut duplicate = initial.clone();
        duplicate.display_name = "Conflicting Overwrite".to_string();
        let err = service
            .save_connection_with_options(duplicate.clone(), true)
            .await
            .expect_err("duplicate create_only save must fail with Conflict");
        assert!(
            matches!(err, crate::errors::ApplicationError::Conflict(_)),
            "expected ApplicationError::Conflict, got: {err:?}"
        );

        let unchanged = service
            .load_connection("openrouter-main")
            .await
            .expect("load after rejected create")
            .expect("connection still present");
        assert_eq!(unchanged.display_name, "OpenRouter Main");

        service
            .save_connection_with_options(duplicate, false)
            .await
            .expect("upsert with create_only=false succeeds");
        let updated = service
            .load_connection("openrouter-main")
            .await
            .expect("load after upsert")
            .expect("connection present");
        assert_eq!(updated.display_name, "Conflicting Overwrite");
    }

    #[derive(Default)]
    struct RecordingAtomicRepo {
        calls: std::sync::Mutex<
            Vec<(
                LlmConnectionDefinition,
                bool,
                Option<tt_ports::repositories::llm_connection_repository::LlmConnectionSecretWrite>,
            )>,
        >,
    }

    #[async_trait::async_trait]
    impl tt_ports::repositories::llm_connection_repository::LlmConnectionRepository
        for RecordingAtomicRepo
    {
        async fn list_connections(
            &self,
        ) -> Result<
            Vec<tt_domain::models::llm_connection::LlmConnectionSummary>,
            tt_domain::errors::DomainError,
        > {
            Ok(Vec::new())
        }

        async fn load_connection(
            &self,
            _id: &LlmConnectionId,
        ) -> Result<Option<LlmConnectionDefinition>, tt_domain::errors::DomainError> {
            Ok(None)
        }

        async fn save_connection(
            &self,
            _connection: &LlmConnectionDefinition,
        ) -> Result<(), tt_domain::errors::DomainError> {
            Ok(())
        }

        async fn save_connection_with_secret(
            &self,
            connection: &LlmConnectionDefinition,
            create_only: bool,
            secret: Option<
                &tt_ports::repositories::llm_connection_repository::LlmConnectionSecretWrite,
            >,
        ) -> Result<LlmConnectionDefinition, tt_domain::errors::DomainError> {
            self.calls
                .lock()
                .unwrap()
                .push((connection.clone(), create_only, secret.cloned()));
            Ok(connection.clone())
        }

        async fn delete_connection(
            &self,
            _id: &LlmConnectionId,
        ) -> Result<(), tt_domain::errors::DomainError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn save_connection_with_secret_validates_before_touching_repository() {
        let repo = std::sync::Arc::new(RecordingAtomicRepo::default());
        let service = LlmConnectionService::new(repo.clone(), TestSettingsRepository::new());

        // 1. Empty secret value rejects before calling repo.
        let err = service
            .save_connection_with_secret(
                openrouter_connection(),
                true,
                Some(crate::dto::llm_connection_dto::SaveLlmConnectionSecretDto {
                    key: "api_key_openrouter".to_string(),
                    value: "   ".to_string(),
                    label: None,
                }),
            )
            .await
            .expect_err("blank secret.value must fail validation");
        assert!(err.to_string().contains("secret_value_required"));

        // 2. Empty secret key rejects before calling repo.
        let err = service
            .save_connection_with_secret(
                openrouter_connection(),
                true,
                Some(crate::dto::llm_connection_dto::SaveLlmConnectionSecretDto {
                    key: "  ".to_string(),
                    value: "sk-valid".to_string(),
                    label: None,
                }),
            )
            .await
            .expect_err("blank secret.key must fail validation");
        assert!(err.to_string().contains("secret_key_required"));

        // 3. Mismatched secret key rejects before calling repo.
        let err = service
            .save_connection_with_secret(
                openrouter_connection(),
                true,
                Some(crate::dto::llm_connection_dto::SaveLlmConnectionSecretDto {
                    key: "api_key_openai".to_string(),
                    value: "sk-valid".to_string(),
                    label: Some("Wrong Slot".to_string()),
                }),
            )
            .await
            .expect_err("mismatched secret.key must fail validation");
        assert!(err.to_string().contains("secret_key_mismatch"));

        // 4. Invalid connection fields (custom without base_url) reject before calling repo.
        let mut invalid_custom = custom_connection("openai_compat");
        invalid_custom.endpoint.base_url = None;
        let err = service
            .save_connection_with_secret(
                invalid_custom,
                true,
                Some(crate::dto::llm_connection_dto::SaveLlmConnectionSecretDto {
                    key: "api_key_custom".to_string(),
                    value: "sk-custom-valid".to_string(),
                    label: Some("Custom".to_string()),
                }),
            )
            .await
            .expect_err("custom connection without base_url must fail validation");
        assert!(err.to_string().contains("custom_base_url_required"));

        assert_eq!(
            repo.calls.lock().unwrap().len(),
            0,
            "repository must never be invoked when validation fails"
        );

        // 5. Valid atomic save clears stale auth.secret_ref, trims secret inputs, and defaults label to display_name.
        service
            .save_connection_with_secret(
                openrouter_connection(),
                true,
                Some(crate::dto::llm_connection_dto::SaveLlmConnectionSecretDto {
                    key: " api_key_openrouter ".to_string(),
                    value: " sk-or-fresh ".to_string(),
                    label: Some("   ".to_string()),
                }),
            )
            .await
            .expect("valid atomic save should delegate to repository");

        let calls = repo.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].0.auth.secret_ref.is_none());
        assert!(calls[0].1);
        assert_eq!(
            calls[0].2.as_ref(),
            Some(
                &tt_ports::repositories::llm_connection_repository::LlmConnectionSecretWrite {
                    key: "api_key_openrouter".to_string(),
                    value: "sk-or-fresh".to_string(),
                    label: "OpenRouter Main".to_string(),
                }
            )
        );
    }

    #[tokio::test]
    async fn extract_connection_routing_fields_keeps_whitelist_and_drops_chat_fields() {
        let mut connection = custom_connection("openai_responses");
        connection.adapter_hints.prompt_post_processing = Some("merge".to_string());
        connection.adapter_hints.custom_include_headers =
            Some("{\"X-Tenant\":\"conn-a\"}".to_string());
        connection.adapter_hints.custom_include_body = Some("{\"seed\":42}".to_string());
        connection.adapter_hints.custom_exclude_body = Some("[\"top_k\"]".to_string());
        connection.adapter_hints.openai_responses_mode = Some("websocket".to_string());

        let service = LlmConnectionService::new(
            std::sync::Arc::new(TestRepo { connection }),
            TestSettingsRepository::new(),
        );
        let mut payload = json!({
            "messages": [{"role": "user", "content": "secret chat"}],
            "tools": [{"type": "function", "function": {"name": "search"}}],
            "stream": true,
            "temperature": 1.2,
            "max_tokens": 2048,
            "response_format": {"type": "json_schema"},
            "enable_web_search": true,
        })
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);

        service
            .apply_connection_to_payload("custom-main", "gpt-5-mini", &mut payload)
            .await
            .expect("apply_connection_to_payload should succeed");

        let extracted = extract_connection_routing_fields(&payload);

        assert_eq!(extracted["chat_completion_source"], "custom");
        assert_eq!(extracted["custom_api_format"], "openai_responses");
        assert_eq!(extracted["custom_url"], "https://example.test/v1");
        assert_eq!(extracted["secret_id"], "secret-1");
        assert_eq!(extracted["custom_prompt_post_processing"], "merge");
        assert_eq!(
            extracted["custom_include_headers"],
            "{\"X-Tenant\":\"conn-a\"}"
        );
        assert_eq!(extracted["custom_include_body"], "{\"seed\":42}");
        assert_eq!(extracted["custom_exclude_body"], "[\"top_k\"]");
        assert_eq!(extracted["custom_openai_responses_websocket"], true);

        for excluded in [
            "model",
            "messages",
            "tools",
            "stream",
            "temperature",
            "max_tokens",
            "response_format",
            "enable_web_search",
        ] {
            assert!(
                extracted.get(excluded).is_none(),
                "chat/model field `{excluded}` must not be extracted into connection routing"
            );
        }

        // Verify reverse_proxy + proxy_password extraction on a reverse-proxy-capable provider.
        let mut proxied = openrouter_connection();
        proxied.id = LlmConnectionId::parse("openai-proxied").unwrap();
        proxied.display_name = "OpenAI Proxied".to_string();
        proxied.provider.chat_completion_source = "openai".to_string();
        proxied.auth.secret_ref.as_mut().unwrap().key = "api_key_openai".to_string();
        proxied.routing.reverse_proxy = Some(
            tt_domain::models::llm_connection::LlmConnectionReverseProxy::Url {
                url: "https://proxy.example.test/v1".to_string(),
            },
        );
        let proxied_service = LlmConnectionService::new(
            std::sync::Arc::new(TestRepo {
                connection: proxied,
            }),
            TestSettingsRepository::new(),
        );
        let mut proxied_payload = json!({
            "messages": [{"role": "user", "content": "secret chat"}],
            "temperature": 0.7,
        })
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);
        proxied_service
            .apply_connection_to_payload("openai-proxied", "gpt-5-mini", &mut proxied_payload)
            .await
            .expect("proxied apply_connection_to_payload should succeed");

        let extracted_proxied = extract_connection_routing_fields(&proxied_payload);
        assert_eq!(extracted_proxied["chat_completion_source"], "openai");
        assert_eq!(extracted_proxied["secret_id"], "secret-1");
        assert_eq!(
            extracted_proxied["reverse_proxy"],
            "https://proxy.example.test/v1"
        );
        assert_eq!(extracted_proxied["proxy_password"], "");
        assert!(extracted_proxied.get("model").is_none());
        assert!(extracted_proxied.get("messages").is_none());
        assert!(extracted_proxied.get("temperature").is_none());
    }

    #[test]
    fn extract_connection_routing_fields_covers_source_specific_and_skips_nulls() {
        let payload = json!({
            "chat_completion_source": "aws_bedrock",
            "model": "us.amazon.nova-pro-v1:0",
            "secret_id": "bedrock-sec",
            "custom_claude_prompt_caching": true,
            "aws_bedrock_region": "us-west-2",
            "aws_bedrock_use_custom_template": true,
            "aws_bedrock_custom_template": "{\"messages\":{{messages}}}",
            "aws_bedrock_custom_response_path": "output.text",
            "aws_bedrock_custom_stream_path": "delta.text",
            "nanogpt_payg_override": false,
            "vertexai_auth_mode": "express",
            "vertexai_region": "us-central1",
            "vertexai_express_project_id": "proj-1",
            "opencode_endpoint": "zen",
            "opencode_api_format": "gemini",
            "custom_url": null,
            "reverse_proxy": null,
            "messages": [{"role": "user", "content": "private"}],
        })
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);

        let extracted = extract_connection_routing_fields(&payload);

        assert_eq!(extracted["chat_completion_source"], "aws_bedrock");
        assert_eq!(extracted["secret_id"], "bedrock-sec");
        assert_eq!(extracted["custom_claude_prompt_caching"], true);
        assert_eq!(extracted["aws_bedrock_region"], "us-west-2");
        assert_eq!(extracted["aws_bedrock_use_custom_template"], true);
        assert_eq!(
            extracted["aws_bedrock_custom_template"],
            "{\"messages\":{{messages}}}"
        );
        assert_eq!(extracted["aws_bedrock_custom_response_path"], "output.text");
        assert_eq!(extracted["aws_bedrock_custom_stream_path"], "delta.text");
        assert_eq!(extracted["nanogpt_payg_override"], false);
        assert_eq!(extracted["vertexai_auth_mode"], "express");
        assert_eq!(extracted["vertexai_region"], "us-central1");
        assert_eq!(extracted["vertexai_express_project_id"], "proj-1");
        assert_eq!(extracted["opencode_endpoint"], "zen");
        assert_eq!(extracted["opencode_api_format"], "gemini");

        assert!(extracted.get("model").is_none());
        assert!(extracted.get("messages").is_none());
        assert!(extracted.get("custom_url").is_none());
        assert!(extracted.get("reverse_proxy").is_none());
    }
}
