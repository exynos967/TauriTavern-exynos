use std::sync::Arc;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::dto::chat_completion_dto::{
    ChatCompletionGenerateRequestDto, ChatCompletionStatusRequestDto, ChatCompletionWireRequestDto,
};
use crate::errors::ApplicationError;
use crate::services::generation_runtime::{
    GenerationRuntime, RegisteredRequest, is_quiet, until_cancelled,
};
use crate::services::hashing::hex_lower;
use tt_contracts::observability::{FetchRewriteTraceDto, PromptProvenanceDto};
use tt_domain::ios_policy::{IosPolicyActivationReport, IosPolicyScope};
use tt_domain::models::settings::{PromptCacheTtl, TauriTavernSettings};
use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
pub(crate) use tt_ports::repositories::chat_completion_repository::{
    CACHE_HISTORY_END_FIELD, CACHE_SCOPE_FIELD, CACHE_STATIC_PREFIX_END_FIELD, FETCH_REWRITE_FIELD,
    PROVENANCE_FIELD, STABLE_CHAT_ID_FIELD,
};
use tt_ports::repositories::chat_completion_repository::{
    CHAT_COMPLETION_PROVIDER_STATE_FIELD, ChatCompletionApiConfig,
    ChatCompletionNormalizationReport, ChatCompletionRepository, ChatCompletionSource,
    ChatCompletionStreamDelta, ChatCompletionWireCodec, ChatCompletionWirePayloadRequest,
    CustomApiFormat, GenerationCall,
};
use tt_ports::repositories::prompt_cache_repository::{
    PromptCacheKey, PromptCacheRepository, PromptDigestSnapshot,
};
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;

mod additional_parameters;
mod config;
mod custom_parameters;
pub(crate) mod exchange;
pub(super) mod opencode;
mod prompt_caching;
mod prompt_caching_plan;

use self::additional_parameters::AdditionalParameters;
use self::exchange::{
    ChatCompletionExchange, ChatCompletionProviderFormat, NormalizedChatCompletionResponse,
};

const OPENAI_SOURCE: &str = ChatCompletionSource::OpenAi.key();

fn parse_fetch_rewrite(
    raw: Option<&Value>,
) -> Result<Option<FetchRewriteTraceDto>, ApplicationError> {
    let Some(value) = raw.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let invalid = || {
        ApplicationError::ValidationError(format!(
            "chat_completion.invalid_fetch_rewrite: malformed `{FETCH_REWRITE_FIELD}` payload"
        ))
    };
    let trace: FetchRewriteTraceDto =
        serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    let retained = trace
        .before_message_count
        .checked_sub(trace.messages_removed);
    if retained.is_none_or(|n| {
        n < trace.messages_modified
            || n.checked_add(trace.messages_added) != Some(trace.after_message_count)
    }) {
        return Err(invalid());
    }
    Ok(Some(trace))
}

/// Parses an optional provenance payload once across chat completion and Agent snapshot paths.
/// Explicit absence (`None` or `Value::Null`) is allowed; malformed payloads fail fast.
pub(crate) fn parse_optional_provenance_value(
    raw: Option<&Value>,
    error_code: &str,
) -> Result<Option<PromptProvenanceDto>, ApplicationError> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "{error_code}: malformed `{PROVENANCE_FIELD}` payload: {err}"
                ))
            }),
    }
}
const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";
const FIREWORKS_SESSION_HEADER: &str = "x-session-affinity";
const AGENT_STRUCTURAL_BODY_OVERRIDE_KEYS: &[&str] = &[
    "messages",
    "input",
    "tools",
    "tool_choice",
    "stream",
    "n",
    "previous_response_id",
    CHAT_COMPLETION_PROVIDER_STATE_FIELD,
];

struct ChatCompletionExecution {
    source: ChatCompletionSource,
    provider_format: ChatCompletionProviderFormat,
    body: Value,
    normalization_report: ChatCompletionNormalizationReport,
}

struct PreparedChatCompletionRequest {
    source: ChatCompletionSource,
    config: ChatCompletionApiConfig,
    endpoint_path: String,
    upstream_payload: Value,
    provider_format: ChatCompletionProviderFormat,
    /// The prompt digests this request would leave behind; sending saves them, a preview
    /// drops them.
    prompt_digests: Option<(PromptCacheKey, PromptDigestSnapshot)>,
}

pub struct ChatCompletionService {
    chat_completion_repository: Arc<dyn ChatCompletionRepository>,
    wire_codec: Arc<dyn ChatCompletionWireCodec>,
    secret_repository: Arc<dyn SecretRepository>,
    settings_repository: Arc<dyn SettingsRepository>,
    prompt_cache_repository: Arc<dyn PromptCacheRepository>,
    generation_runtime: Arc<GenerationRuntime>,
    ios_policy: IosPolicyActivationReport,
}

impl ChatCompletionService {
    pub fn new(
        chat_completion_repository: Arc<dyn ChatCompletionRepository>,
        wire_codec: Arc<dyn ChatCompletionWireCodec>,
        secret_repository: Arc<dyn SecretRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
        prompt_cache_repository: Arc<dyn PromptCacheRepository>,
        generation_runtime: Arc<GenerationRuntime>,
        ios_policy: IosPolicyActivationReport,
    ) -> Self {
        Self {
            chat_completion_repository,
            wire_codec,
            secret_repository,
            settings_repository,
            prompt_cache_repository,
            generation_runtime,
            ios_policy,
        }
    }

    fn ios_policy_is_active(&self) -> bool {
        self.ios_policy.scope == IosPolicyScope::Ios
    }

    fn resolve_status_source(
        &self,
        dto: &ChatCompletionStatusRequestDto,
    ) -> Result<Option<ChatCompletionSource>, ApplicationError> {
        if dto.bypass_status_check {
            return Ok(None);
        }

        let source = self.resolve_source(&dto.chat_completion_source)?;
        self.ensure_chat_completion_source_allowed(source)?;
        self.ensure_endpoint_overrides_allowed_for_status(dto)?;

        match source {
            ChatCompletionSource::VertexAi
            | ChatCompletionSource::MiniMax
            | ChatCompletionSource::Perplexity => Ok(None),
            _ => Ok(Some(source)),
        }
    }

    fn resolve_generate_source(
        &self,
        dto: &ChatCompletionGenerateRequestDto,
    ) -> Result<ChatCompletionSource, ApplicationError> {
        let source = self.resolve_source(
            dto.get_string("chat_completion_source")
                .unwrap_or(OPENAI_SOURCE),
        )?;
        self.ensure_chat_completion_source_allowed(source)?;
        self.ensure_endpoint_overrides_allowed_for_payload(&dto.payload)?;
        self.ensure_chat_completion_features_allowed(&dto.payload)?;
        Ok(source)
    }

    pub fn resolve_status_user_endpoint(
        &self,
        dto: &ChatCompletionStatusRequestDto,
    ) -> Result<Option<Url>, ApplicationError> {
        let Some(source) = self.resolve_status_source(dto)? else {
            return Ok(None);
        };

        config::resolve_user_configured_endpoint(source, &dto.reverse_proxy, &dto.custom_url)
    }

    pub fn resolve_generate_user_endpoint(
        &self,
        dto: &ChatCompletionGenerateRequestDto,
    ) -> Result<Option<Url>, ApplicationError> {
        let source = self.resolve_generate_source(dto)?;
        let custom_url = config::get_payload_string(&dto.payload, "custom_url")?;

        config::resolve_user_configured_endpoint(
            source,
            dto.get_string("reverse_proxy").unwrap_or_default(),
            &custom_url,
        )
    }

    fn ensure_chat_completion_source_allowed(
        &self,
        source: ChatCompletionSource,
    ) -> Result<(), ApplicationError> {
        if !self.ios_policy_is_active() {
            return Ok(());
        }

        if self
            .ios_policy
            .capabilities
            .llm
            .allows_chat_completion_source(source)
        {
            return Ok(());
        }

        Err(ApplicationError::PermissionDenied(format!(
            "iOS policy disabled chat completion source: {}",
            source.key()
        )))
    }

    fn ensure_endpoint_overrides_allowed_for_status(
        &self,
        dto: &ChatCompletionStatusRequestDto,
    ) -> Result<(), ApplicationError> {
        if !self.ios_policy_is_active() {
            return Ok(());
        }

        if self.ios_policy.capabilities.llm.endpoint_overrides {
            return Ok(());
        }

        let mut overridden = Vec::new();
        if !dto.reverse_proxy.trim().is_empty() {
            overridden.push("reverse_proxy");
        }
        if !dto.proxy_password.trim().is_empty() {
            overridden.push("proxy_password");
        }
        if !dto.custom_url.trim().is_empty() {
            overridden.push("custom_url");
        }
        let custom_include_headers = additional_parameters::normalize_custom_parameter_field(
            &dto.custom_include_headers,
            "custom_include_headers",
        )?;
        if !custom_include_headers.trim().is_empty() {
            overridden.push("custom_include_headers");
        }

        if overridden.is_empty() {
            return Ok(());
        }

        Err(ApplicationError::PermissionDenied(format!(
            "iOS policy disabled capability: llm.endpoint_overrides (used: {})",
            overridden.join(", ")
        )))
    }

    fn ensure_endpoint_overrides_allowed_for_payload(
        &self,
        payload: &Map<String, Value>,
    ) -> Result<(), ApplicationError> {
        if !self.ios_policy_is_active() {
            return Ok(());
        }

        if self.ios_policy.capabilities.llm.endpoint_overrides {
            return Ok(());
        }

        let mut overridden = Vec::new();
        for key in ["reverse_proxy", "proxy_password", "custom_url"] {
            let Some(value) = payload.get(key) else {
                continue;
            };

            let value = value.as_str().ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "Chat completion request field must be a string: {}",
                    key
                ))
            })?;

            if !value.trim().is_empty() {
                overridden.push(key);
            }
        }

        for key in [
            "custom_include_body",
            "custom_exclude_body",
            "custom_include_headers",
        ] {
            let Some(value) = payload.get(key) else {
                continue;
            };

            let value = additional_parameters::normalize_custom_parameter_field(value, key)?;

            if !value.trim().is_empty() {
                overridden.push(key);
            }
        }

        if overridden.is_empty() {
            return Ok(());
        }

        Err(ApplicationError::PermissionDenied(format!(
            "iOS policy disabled capability: llm.endpoint_overrides (used: {})",
            overridden.join(", ")
        )))
    }

    fn ensure_chat_completion_features_allowed(
        &self,
        payload: &Map<String, Value>,
    ) -> Result<(), ApplicationError> {
        if !self.ios_policy_is_active() {
            return Ok(());
        }

        if let Some(value) = payload.get("enable_web_search") {
            let enabled = value.as_bool().ok_or_else(|| {
                ApplicationError::ValidationError(
                    "Chat completion request field must be a boolean: enable_web_search"
                        .to_string(),
                )
            })?;

            if enabled
                && !self
                    .ios_policy
                    .capabilities
                    .llm
                    .chat_completion_features
                    .web_search
            {
                return Err(ApplicationError::PermissionDenied(
                    "iOS policy disabled capability: llm.chat_completion_features.web_search"
                        .to_string(),
                ));
            }
        }

        let request_images_enabled = match payload.get("request_images") {
            None => false,
            Some(value) => value.as_bool().ok_or_else(|| {
                ApplicationError::ValidationError(
                    "Chat completion request field must be a boolean: request_images".to_string(),
                )
            })?,
        };

        let request_image_resolution = payload.get("request_image_resolution");
        let request_image_aspect_ratio = payload.get("request_image_aspect_ratio");

        let mut request_image_overrides = Vec::new();
        for (key, value) in [
            ("request_image_resolution", request_image_resolution),
            ("request_image_aspect_ratio", request_image_aspect_ratio),
        ] {
            let Some(value) = value else {
                continue;
            };

            let value = value.as_str().ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "Chat completion request field must be a string: {}",
                    key
                ))
            })?;

            if !value.trim().is_empty() {
                request_image_overrides.push(key);
            }
        }

        if (request_images_enabled || !request_image_overrides.is_empty())
            && !self
                .ios_policy
                .capabilities
                .llm
                .chat_completion_features
                .request_images
        {
            let suffix = if request_image_overrides.is_empty() {
                String::new()
            } else {
                format!(" (used: {})", request_image_overrides.join(", "))
            };

            return Err(ApplicationError::PermissionDenied(format!(
                "iOS policy disabled capability: llm.chat_completion_features.request_images{}",
                suffix
            )));
        }

        Ok(())
    }

    pub async fn get_status(
        &self,
        dto: ChatCompletionStatusRequestDto,
    ) -> Result<Value, ApplicationError> {
        let Some(source) = self.resolve_status_source(&dto)? else {
            return Ok(json!({
                "bypass": true,
                "data": []
            }));
        };

        let model_list_source = resolve_status_model_list_source(source, &dto.custom_api_format)?;
        let config =
            config::resolve_status_api_config(source, &dto, &self.secret_repository).await?;

        self.chat_completion_repository
            .list_models(model_list_source, &config)
            .await
            .map_err(ApplicationError::from)
    }

    async fn execute_generate(
        &self,
        dto: ChatCompletionGenerateRequestDto,
        on_delta: Option<&mut (dyn FnMut(ChatCompletionStreamDelta) + Send)>,
    ) -> Result<ChatCompletionExecution, ApplicationError> {
        let prepared = self.prepare_send(dto).await?;
        let provider_format = prepared.provider_format;

        let response = match on_delta {
            Some(on_delta) => {
                self.chat_completion_repository
                    .generate_with_deltas(
                        prepared.source,
                        &prepared.config,
                        &prepared.endpoint_path,
                        &prepared.upstream_payload,
                        on_delta,
                    )
                    .await
            }
            None => {
                self.chat_completion_repository
                    .generate(
                        prepared.source,
                        &prepared.config,
                        &prepared.endpoint_path,
                        &prepared.upstream_payload,
                    )
                    .await
            }
        }
        .map_err(ApplicationError::from)?;

        Ok(ChatCompletionExecution {
            source: prepared.source,
            provider_format,
            body: response.body,
            normalization_report: response.normalization_report,
        })
    }

    pub async fn preview_request(
        &self,
        dto: ChatCompletionGenerateRequestDto,
    ) -> Result<ChatCompletionWireRequestDto, ApplicationError> {
        let stream = dto
            .payload
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prepared = self.prepare_generate_request(dto).await?;
        let request = self
            .chat_completion_repository
            .describe_request(
                prepared.source,
                &prepared.config,
                &prepared.endpoint_path,
                &prepared.upstream_payload,
                if stream {
                    GenerationCall::GenerateStream
                } else {
                    GenerationCall::Generate
                },
            )
            .map_err(ApplicationError::from)?;
        let (http, body) = (request.http, request.body.into_owned());
        Ok(ChatCompletionWireRequestDto {
            source: prepared.source,
            base_url: prepared.config.base_url,
            endpoint_path: prepared.endpoint_path,
            payload: prepared.upstream_payload,
            body,
            http,
        })
    }

    async fn prepare_send(
        &self,
        dto: ChatCompletionGenerateRequestDto,
    ) -> Result<PreparedChatCompletionRequest, ApplicationError> {
        let mut prepared = self.prepare_generate_request(dto).await?;
        if let Some((key, snapshot)) = prepared.prompt_digests.take() {
            self.prompt_cache_repository
                .save_prompt_digests(key, snapshot)
                .await
                .map_err(ApplicationError::from)?;
        }
        Ok(prepared)
    }

    async fn prepare_generate_request(
        &self,
        dto: ChatCompletionGenerateRequestDto,
    ) -> Result<PreparedChatCompletionRequest, ApplicationError> {
        let source = self.resolve_generate_source(&dto)?;
        let additional_parameters = AdditionalParameters::from_payload(&dto.payload)?;
        Self::ensure_agent_body_overrides_allowed(&dto.payload, &additional_parameters)?;
        let provider_format = ChatCompletionProviderFormat::from_payload(source, &dto.payload)?;
        let settings = self.load_tauritavern_settings().await?;
        let prompt_caching_hints =
            prompt_caching_plan::PromptCachingRequestHints::from_payload(&dto.payload)?;
        let provenance = parse_optional_provenance_value(
            dto.payload.get(PROVENANCE_FIELD),
            "chat_completion.invalid_provenance",
        )?;
        let mut config = config::resolve_generate_api_config(
            source,
            &dto,
            &additional_parameters,
            &self.secret_repository,
        )
        .await?;
        config.provenance = provenance;
        config.fetch_rewrite = parse_fetch_rewrite(dto.payload.get(FETCH_REWRITE_FIELD))?;
        apply_chat_session_header(source, &dto.payload, &mut config)?;
        let mut wire_payload = dto.payload;
        for internal_field in [
            STABLE_CHAT_ID_FIELD,
            CACHE_SCOPE_FIELD,
            CACHE_STATIC_PREFIX_END_FIELD,
            CACHE_HISTORY_END_FIELD,
            PROVENANCE_FIELD,
            FETCH_REWRITE_FIELD,
        ] {
            wire_payload.remove(internal_field);
        }
        let mut wire_request =
            ChatCompletionWirePayloadRequest::from_payload(source, provider_format, wire_payload);
        if let Some(canonical_messages) = dto.canonical_messages {
            wire_request = wire_request.with_canonical_messages(canonical_messages);
        }
        let encoded = self
            .wire_codec
            .encode_request(wire_request)
            .map_err(ApplicationError::from)?;
        let endpoint_path = encoded.endpoint_path;
        let mut upstream_payload = encoded.body;
        additional_parameters.apply_body_overrides(&mut upstream_payload)?;
        let mut prepared = PreparedChatCompletionRequest {
            source,
            config,
            endpoint_path,
            upstream_payload,
            provider_format,
            prompt_digests: None,
        };
        self.apply_tauritavern_prompt_caching(&mut prepared, &settings, prompt_caching_hints)
            .await?;
        Ok(prepared)
    }

    pub(crate) async fn generate_exchange(
        &self,
        dto: ChatCompletionGenerateRequestDto,
        on_delta: Option<&mut (dyn FnMut(ChatCompletionStreamDelta) + Send)>,
    ) -> Result<ChatCompletionExchange, ApplicationError> {
        let execution = self.execute_generate(dto, on_delta).await?;
        let normalized_response = NormalizedChatCompletionResponse::from_value(execution.body)?;

        Ok(ChatCompletionExchange {
            source: execution.source,
            provider_format: execution.provider_format,
            normalized_response,
            normalization_report: execution.normalization_report,
        })
    }

    pub async fn generate_request(
        &self,
        request: RegisteredRequest<'_>,
        dto: ChatCompletionGenerateRequestDto,
    ) -> Result<Value, ApplicationError> {
        let quiet = is_quiet(&dto.payload);
        self.generation_runtime
            .run_request(request, quiet, None, async {
                Ok(self.execute_generate(dto, None).await?.body)
            })
            .await
    }

    pub(crate) async fn generate_exchange_with_cancel(
        &self,
        dto: ChatCompletionGenerateRequestDto,
        on_delta: Option<&mut (dyn FnMut(ChatCompletionStreamDelta) + Send)>,
        cancel: GenerationCancelReceiver,
    ) -> Result<ChatCompletionExchange, ApplicationError> {
        until_cancelled(self.generate_exchange(dto, on_delta), cancel).await
    }

    pub async fn generate_stream(
        &self,
        dto: ChatCompletionGenerateRequestDto,
        sender: GenerationStreamSender,
        cancel: GenerationCancelReceiver,
    ) -> Result<(), ApplicationError> {
        let prepared = self.prepare_send(dto).await?;

        self.chat_completion_repository
            .generate_stream(
                prepared.source,
                &prepared.config,
                &prepared.endpoint_path,
                &prepared.upstream_payload,
                sender,
                cancel,
            )
            .await
            .map_err(ApplicationError::from)
    }

    pub async fn start_stream(
        self: &Arc<Self>,
        stream_id: String,
        dto: ChatCompletionGenerateRequestDto,
    ) -> Result<(), ApplicationError> {
        let quiet = is_quiet(&dto.payload);
        let service = self.clone();
        self.generation_runtime
            .start_stream(stream_id, quiet, None, move |sender, cancel| async move {
                service.generate_stream(dto, sender, cancel).await
            })
            .await
    }

    pub async fn close_provider_session(&self, session_id: &str) {
        self.chat_completion_repository
            .close_provider_session(session_id)
            .await;
    }

    fn resolve_source(&self, raw: &str) -> Result<ChatCompletionSource, ApplicationError> {
        ChatCompletionSource::parse(raw).ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "Unsupported chat completion source: {}",
                raw
            ))
        })
    }

    async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, ApplicationError> {
        self.settings_repository
            .load_tauritavern_settings()
            .await
            .map_err(ApplicationError::from)
    }

    fn ensure_agent_body_overrides_allowed(
        payload: &Map<String, Value>,
        additional_parameters: &AdditionalParameters,
    ) -> Result<(), ApplicationError> {
        if !payload.contains_key(CHAT_COMPLETION_PROVIDER_STATE_FIELD) {
            return Ok(());
        }

        additional_parameters
            .ensure_body_overrides_do_not_touch(AGENT_STRUCTURAL_BODY_OVERRIDE_KEYS)
    }

    async fn apply_tauritavern_prompt_caching(
        &self,
        prepared: &mut PreparedChatCompletionRequest,
        settings: &TauriTavernSettings,
        hints: prompt_caching_plan::PromptCachingRequestHints,
    ) -> Result<(), ApplicationError> {
        let cache_ttl = settings.models.claude.prompt_cache_ttl;
        if cache_ttl == PromptCacheTtl::Off {
            return Ok(());
        }

        let ttl = match cache_ttl {
            PromptCacheTtl::Off => return Ok(()),
            PromptCacheTtl::FiveMinutes => "5m",
            PromptCacheTtl::OneHour => "1h",
        };

        let plan = prompt_caching_plan::resolve_prompt_caching_plan(
            prepared.source,
            &prepared.endpoint_path,
            &prepared.config,
            &prepared.upstream_payload,
            &hints,
        )?;
        let Some(plan) = plan else {
            return Ok(());
        };

        if prompt_caching::contains_cache_control(&prepared.upstream_payload) {
            // User-supplied cache_control wins over automatic prompt caching,
            // while provider wire headers (e.g. session affinity) still apply.
            if let Some(cache_scope_key) = plan.cache_scope_key() {
                self.wire_codec.decorate_prompt_cache_wire_headers(
                    prepared.source,
                    &cache_scope_key,
                    &mut prepared.config,
                );
            }
            return Ok(());
        }

        self.wire_codec
            .validate_prompt_cache_ttl(prepared.source, &prepared.endpoint_path, ttl)
            .map_err(ApplicationError::from)?;

        let anchors = prompt_caching::PromptCacheAnchors {
            static_prefix_end_index: hints.static_prefix_end_index,
            history_end_index: hints.history_end_index,
        };

        let cache_scope_key = plan.cache_scope_key();
        match plan {
            prompt_caching_plan::PromptCachingPlan::Claude {
                key,
                anthropic_beta_header_mode,
            } => {
                let previous = self
                    .prompt_cache_repository
                    .load_prompt_digests(key.clone())
                    .await
                    .map_err(ApplicationError::from)?;
                let snapshot = prompt_caching::apply_claude_prompt_caching_with_anchors(
                    &mut prepared.upstream_payload,
                    previous.as_ref(),
                    ttl,
                    anchors,
                );
                prepared.prompt_digests = Some((key, snapshot));
                prepared.config.anthropic_beta_header_mode = anthropic_beta_header_mode;
            }
            prompt_caching_plan::PromptCachingPlan::OpenAiCompatibleClaude { key } => {
                let previous = self
                    .prompt_cache_repository
                    .load_prompt_digests(key.clone())
                    .await
                    .map_err(ApplicationError::from)?;
                let snapshot =
                    prompt_caching::apply_openai_compatible_claude_prompt_caching_with_anchors(
                        &mut prepared.upstream_payload,
                        previous.as_ref(),
                        ttl,
                        anchors,
                    );
                prepared.prompt_digests = Some((key, snapshot));
            }
            prompt_caching_plan::PromptCachingPlan::ExplicitClaude { key } => {
                let previous = self
                    .prompt_cache_repository
                    .load_prompt_digests(key.clone())
                    .await
                    .map_err(ApplicationError::from)?;
                let snapshot = prompt_caching::apply_claude_explicit_prompt_caching_with_anchors(
                    &mut prepared.upstream_payload,
                    previous.as_ref(),
                    ttl,
                    anchors,
                );
                prepared.prompt_digests = Some((key, snapshot));
            }
            prompt_caching_plan::PromptCachingPlan::StatelessWire => {
                self.wire_codec.apply_stateless_prompt_cache(
                    prepared.source,
                    ttl,
                    &mut prepared.upstream_payload,
                );
            }
        }

        if let Some(cache_scope_key) = cache_scope_key {
            self.wire_codec.decorate_prompt_cache_wire_headers(
                prepared.source,
                &cache_scope_key,
                &mut prepared.config,
            );
        }

        Ok(())
    }
}

fn has_configured_header(config: &ChatCompletionApiConfig, header_name: &str) -> bool {
    config
        .extra_headers
        .keys()
        .chain(config.additional_headers.keys())
        .any(|key| key.eq_ignore_ascii_case(header_name))
}

fn apply_chat_session_header(
    source: ChatCompletionSource,
    payload: &Map<String, Value>,
    config: &mut ChatCompletionApiConfig,
) -> Result<(), ApplicationError> {
    let stable_chat_id = payload
        .get(STABLE_CHAT_ID_FIELD)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());

    match source {
        ChatCompletionSource::OpenCode
            if !has_configured_header(config, OPENCODE_SESSION_HEADER) =>
        {
            let stable_chat_id = stable_chat_id.ok_or_else(|| {
                ApplicationError::ValidationError(
                    "OpenCode requires a stable chat id for x-opencode-session".to_string(),
                )
            })?;
            const ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
                .remove(b'-')
                .remove(b'.')
                .remove(b'_')
                .remove(b'~');
            config.extra_headers.insert(
                OPENCODE_SESSION_HEADER.to_string(),
                utf8_percent_encode(stable_chat_id, ENCODE_SET).to_string(),
            );
        }
        // A group chat id is its file name, so Fireworks receives a digest instead.
        ChatCompletionSource::Fireworks
            if !has_configured_header(config, FIREWORKS_SESSION_HEADER) =>
        {
            if let Some(stable_chat_id) = stable_chat_id {
                let digest = Sha256::digest(stable_chat_id.as_bytes());
                config.extra_headers.insert(
                    FIREWORKS_SESSION_HEADER.to_string(),
                    hex_lower(&digest)[..16].to_string(),
                );
            }
        }
        _ => {}
    }
    Ok(())
}

fn resolve_status_model_list_source(
    source: ChatCompletionSource,
    custom_api_format: &str,
) -> Result<ChatCompletionSource, ApplicationError> {
    if source != ChatCompletionSource::Custom {
        return Ok(source);
    }

    Ok(CustomApiFormat::parse(custom_api_format)
        .map_err(ApplicationError::from)?
        .model_list_source())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        AdditionalParameters, ChatCompletionService, apply_chat_session_header,
        resolve_status_model_list_source,
    };
    use tt_ports::repositories::chat_completion_repository::{
        AnthropicBetaHeaderMode, CHAT_COMPLETION_PROVIDER_STATE_FIELD, ChatCompletionApiConfig,
        ChatCompletionSource,
    };
    use tt_ports::repositories::prompt_cache_repository::PromptCacheKey;

    #[test]
    fn chat_sessions_derive_their_headers_from_the_stable_chat_id() {
        let config = || ChatCompletionApiConfig {
            base_url: "https://example.test/v1".to_string(),
            user_configured_endpoint: false,
            api_key: "secret".to_string(),
            authorization_header: None,
            vertexai_service_account_json: None,
            extra_headers: Default::default(),
            additional_headers: Default::default(),
            anthropic_beta_header_mode: AnthropicBetaHeaderMode::None,
            aws_bedrock_custom_response_path: None,
            aws_bedrock_custom_stream_path: None,
            provenance: None,
            fetch_rewrite: None,
        };
        let missing_id = json!({});
        let payload = json!({ "_tauritavern_stable_chat_id": " stable-空% \n" });

        let mut opencode = config();
        assert!(
            apply_chat_session_header(
                ChatCompletionSource::OpenCode,
                missing_id.as_object().unwrap(),
                &mut opencode,
            )
            .is_err()
        );
        apply_chat_session_header(
            ChatCompletionSource::OpenCode,
            payload.as_object().unwrap(),
            &mut opencode,
        )
        .unwrap();
        assert_eq!(
            opencode.extra_headers["x-opencode-session"],
            "%20stable-%E7%A9%BA%25%20%0A"
        );

        let mut fireworks = config();
        apply_chat_session_header(
            ChatCompletionSource::Fireworks,
            missing_id.as_object().unwrap(),
            &mut fireworks,
        )
        .unwrap();
        assert!(fireworks.extra_headers.is_empty());
        apply_chat_session_header(
            ChatCompletionSource::Fireworks,
            payload.as_object().unwrap(),
            &mut fireworks,
        )
        .unwrap();
        let affinity = &fireworks.extra_headers["x-session-affinity"];
        assert_eq!(affinity.len(), 16);
        assert!(affinity.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn custom_claude_messages_status_uses_claude_transport() {
        let source =
            resolve_status_model_list_source(ChatCompletionSource::Custom, "claude_messages")
                .expect("status transport should resolve");
        assert_eq!(source, ChatCompletionSource::Claude);
    }

    #[test]
    fn custom_gemini_interactions_status_uses_makersuite_transport() {
        let source =
            resolve_status_model_list_source(ChatCompletionSource::Custom, "gemini_interactions")
                .expect("status transport should resolve");
        assert_eq!(source, ChatCompletionSource::Makersuite);
    }

    #[test]
    fn agent_body_overrides_cannot_change_stream_or_choice_count() {
        for (override_fields, expected_error) in [
            (
                json!({
                    (CHAT_COMPLETION_PROVIDER_STATE_FIELD): {},
                    "custom_include_body": { "stream": true }
                }),
                true,
            ),
            (
                json!({
                    (CHAT_COMPLETION_PROVIDER_STATE_FIELD): {},
                    "custom_exclude_body": ["n"]
                }),
                true,
            ),
            (
                json!({
                    "custom_include_body": { "stream": true },
                    "custom_exclude_body": ["n"]
                }),
                false,
            ),
        ] {
            let payload = override_fields
                .as_object()
                .expect("payload must be an object");
            let parameters = AdditionalParameters::from_payload(payload).expect("override parses");
            assert_eq!(
                ChatCompletionService::ensure_agent_body_overrides_allowed(payload, &parameters)
                    .is_err(),
                expected_error
            );
        }
    }

    #[tokio::test]
    async fn preview_request_matches_the_sent_request_without_sending_or_saving_digests() {
        use std::borrow::Cow;
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use async_trait::async_trait;
        use tokio::sync::Mutex;
        use tt_contracts::observability::{RequestDescriptionDto, RequestTransportDto};
        use tt_domain::errors::DomainError;
        use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
        use tt_domain::models::settings::{PromptCacheTtl, TauriTavernSettings};
        use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
        use tt_ports::repositories::chat_completion_repository::{
            ChatCompletionNormalizationReport, ChatCompletionRepository,
            ChatCompletionRepositoryGenerateResponse, ChatCompletionStreamDelta,
            ChatCompletionWireCodec, ChatCompletionWirePayloadRequest, EncodedWirePayload,
            GenerationCall, WireRequest,
        };
        use tt_ports::repositories::prompt_cache_repository::{
            PromptCacheRepository, PromptDigestSnapshot,
        };

        use super::prompt_caching;
        use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
        use crate::services::agent_run_retention_test_support::TestSettingsRepository;
        use crate::services::generation_runtime::GenerationRuntime;

        #[derive(Debug, Clone, PartialEq)]
        struct RecordedCall {
            source: ChatCompletionSource,
            fetch_rewrite: Option<super::FetchRewriteTraceDto>,
            base_url: String,
            endpoint_path: String,
            payload: Value,
        }

        #[derive(Default)]
        struct RecordingChatRepo {
            calls: Mutex<Vec<RecordedCall>>,
        }

        #[async_trait]
        impl ChatCompletionRepository for RecordingChatRepo {
            async fn list_models(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
            ) -> Result<Value, DomainError> {
                unreachable!()
            }

            async fn generate(
                &self,
                source: ChatCompletionSource,
                config: &ChatCompletionApiConfig,
                endpoint_path: &str,
                payload: &Value,
            ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
                self.calls.lock().await.push(RecordedCall {
                    source,
                    fetch_rewrite: config.fetch_rewrite.clone(),
                    base_url: config.base_url.clone(),
                    endpoint_path: endpoint_path.to_string(),
                    payload: payload.clone(),
                });
                Ok(ChatCompletionRepositoryGenerateResponse::new(
                    json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": { "role": "assistant", "content": "ok" }
                        }]
                    }),
                    ChatCompletionNormalizationReport::default(),
                ))
            }

            async fn generate_stream(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
                _endpoint_path: &str,
                _payload: &Value,
                _sender: GenerationStreamSender,
                _cancel: GenerationCancelReceiver,
            ) -> Result<(), DomainError> {
                unreachable!()
            }

            async fn generate_with_deltas(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
                _endpoint_path: &str,
                _payload: &Value,
                _on_delta: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
            ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
                unreachable!()
            }

            async fn close_provider_session(&self, _session_id: &str) {}

            fn describe_request<'a>(
                &self,
                _source: ChatCompletionSource,
                config: &ChatCompletionApiConfig,
                endpoint_path: &str,
                payload: &'a Value,
                _call: GenerationCall,
            ) -> Result<WireRequest<'a>, DomainError> {
                Ok(WireRequest {
                    http: RequestDescriptionDto {
                        transport: RequestTransportDto::Http,
                        method: "POST".to_string(),
                        url: format!("{}{endpoint_path}", config.base_url),
                        headers: Vec::new(),
                    },
                    body: Cow::Borrowed(payload),
                })
            }
        }

        #[derive(Default)]
        struct RecordingPromptCacheRepo {
            snapshots: Mutex<HashMap<PromptCacheKey, PromptDigestSnapshot>>,
            saves: AtomicUsize,
        }

        #[async_trait]
        impl PromptCacheRepository for RecordingPromptCacheRepo {
            async fn load_prompt_digests(
                &self,
                key: PromptCacheKey,
            ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
                Ok(self.snapshots.lock().await.get(&key).cloned())
            }

            async fn save_prompt_digests(
                &self,
                key: PromptCacheKey,
                snapshot: PromptDigestSnapshot,
            ) -> Result<(), DomainError> {
                self.saves.fetch_add(1, Ordering::SeqCst);
                self.snapshots.lock().await.insert(key, snapshot);
                Ok(())
            }
        }

        struct TestClaudeWireCodec;

        impl ChatCompletionWireCodec for TestClaudeWireCodec {
            fn encode_request(
                &self,
                request: ChatCompletionWirePayloadRequest,
            ) -> Result<EncodedWirePayload, DomainError> {
                let mut body = serde_json::Map::new();
                for key in ["model", "stream", "top_k"] {
                    if let Some(value) = request.payload.get(key) {
                        body.insert(key.to_string(), value.clone());
                    }
                }
                let messages = request
                    .payload
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|msg| {
                        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
                        let text = msg
                            .get("content")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        json!({
                            "role": if role == "system" { "user" } else { role },
                            "content": [{ "type": "text", "text": text }]
                        })
                    })
                    .collect();
                body.insert("messages".to_string(), Value::Array(messages));
                Ok(EncodedWirePayload {
                    endpoint_path: "/messages".to_string(),
                    body: Value::Object(body),
                })
            }
        }

        let chat_repo = Arc::new(RecordingChatRepo::default());
        let cache_repo = Arc::new(RecordingPromptCacheRepo::default());
        let settings_repo = TestSettingsRepository::new();
        let mut settings = TauriTavernSettings::default();
        settings.models.claude.prompt_cache_ttl = PromptCacheTtl::FiveMinutes;
        settings_repo.store_tauritavern_settings(settings).await;

        let runtime = Arc::new(GenerationRuntime::new(None, false));
        let ios_policy =
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
        let service = ChatCompletionService::new(
            chat_repo.clone(),
            Arc::new(TestClaudeWireCodec),
            Arc::new(crate::test_support::TestSecretRepository::always(
                "sk-ant-test",
            )),
            settings_repo,
            cache_repo.clone(),
            runtime.clone(),
            ios_policy,
        );

        let dto_from = |value: Value| {
            ChatCompletionGenerateRequestDto::from_payload(value.as_object().unwrap().clone())
        };

        let turn1 = dto_from(json!({
            "chat_completion_source": "claude",
            "model": "claude-sonnet-4-5",
            "messages": [
                { "role": "system", "content": "System rules" },
                { "role": "user", "content": "Context block" },
                { "role": "assistant", "content": "Reply 1" },
                { "role": "user", "content": "Turn 1 user" }
            ],
            "stream": false
        }));
        let req1 = runtime.register_request("req_1").unwrap();
        service.generate_request(req1, turn1).await.unwrap();
        assert_eq!(chat_repo.calls.lock().await.len(), 1);
        assert_eq!(cache_repo.saves.load(Ordering::SeqCst), 1);

        let rewrite = json!({
            "beforeBytes": 204, "afterBytes": 260,
            "beforeMessageCount": 5, "afterMessageCount": 6,
            "messagesAdded": 1, "messagesRemoved": 0, "messagesModified": 0,
            "changedFields": ["messages"]
        });
        let turn2_json = json!({
            "chat_completion_source": "claude",
            "_tauritavern_fetch_rewrite": rewrite,
            "model": "claude-sonnet-4-5",
            "top_k": 40,
            "custom_include_body": r#"{"metadata":{"user_id":"u_42"},"_tauritavern_fetch_rewrite":"override"}"#,
            "custom_exclude_body": "[\"top_k\"]",
            "messages": [
                { "role": "system", "content": "System rules" },
                { "role": "user", "content": "Context block" },
                { "role": "assistant", "content": "Reply 1" },
                { "role": "user", "content": "Turn 1 user" },
                { "role": "assistant", "content": "Reply 2" },
                { "role": "user", "content": "Turn 2 user" }
            ],
            "stream": false
        });

        let preview = service
            .preview_request(dto_from(turn2_json.clone()))
            .await
            .unwrap();
        assert_eq!(chat_repo.calls.lock().await.len(), 1);
        assert_eq!(cache_repo.saves.load(Ordering::SeqCst), 1);
        assert_eq!(
            preview.payload.pointer("/metadata/user_id"),
            Some(&json!("u_42"))
        );
        assert!(preview.payload.get("top_k").is_none());
        assert!(prompt_caching::contains_cache_control(&preview.payload));

        let req2 = runtime.register_request("req_2").unwrap();
        service
            .generate_request(req2, dto_from(turn2_json))
            .await
            .unwrap();
        assert_eq!(cache_repo.saves.load(Ordering::SeqCst), 2);

        let sent = chat_repo.calls.lock().await[1].clone();
        assert_eq!(serde_json::to_value(sent.fetch_rewrite).unwrap(), rewrite);
        assert!(sent.payload.get(super::FETCH_REWRITE_FIELD).is_none());
        assert_eq!(sent.source, preview.source);
        assert_eq!(sent.base_url, preview.base_url);
        assert_eq!(sent.endpoint_path, preview.endpoint_path);
        assert_eq!(sent.payload, preview.payload);
        assert_eq!(sent.payload, preview.body);
        assert_eq!(
            preview.http.url,
            format!("{}{}", sent.base_url, sent.endpoint_path)
        );
    }

    #[tokio::test]
    async fn chat_completion_service_forwards_canonical_messages_ir_to_wire_codec() {
        use std::borrow::Cow;
        use std::sync::{Arc, Mutex as StdMutex};

        use async_trait::async_trait;
        use tt_contracts::llm_ir::{CanonicalContentPart, CanonicalMessage, CanonicalRole};
        use tt_contracts::observability::{RequestDescriptionDto, RequestTransportDto};
        use tt_domain::errors::DomainError;
        use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
        use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
        use tt_ports::repositories::chat_completion_repository::{
            ChatCompletionRepository, ChatCompletionRepositoryGenerateResponse,
            ChatCompletionStreamDelta, ChatCompletionWireCodec, ChatCompletionWirePayloadRequest,
            EncodedWirePayload, GenerationCall, WireRequest,
        };
        use tt_ports::repositories::prompt_cache_repository::{
            PromptCacheRepository, PromptDigestSnapshot,
        };

        use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
        use crate::services::agent_run_retention_test_support::TestSettingsRepository;
        use crate::services::generation_runtime::GenerationRuntime;

        struct DummyChatRepo;

        #[async_trait]
        impl ChatCompletionRepository for DummyChatRepo {
            async fn list_models(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
            ) -> Result<Value, DomainError> {
                unreachable!()
            }

            async fn generate(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
                _endpoint_path: &str,
                _payload: &Value,
            ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
                unreachable!()
            }

            async fn generate_stream(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
                _endpoint_path: &str,
                _payload: &Value,
                _sender: GenerationStreamSender,
                _cancel: GenerationCancelReceiver,
            ) -> Result<(), DomainError> {
                unreachable!()
            }

            async fn generate_with_deltas(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
                _endpoint_path: &str,
                _payload: &Value,
                _on_delta: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
            ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
                unreachable!()
            }

            async fn close_provider_session(&self, _session_id: &str) {}

            fn describe_request<'a>(
                &self,
                _source: ChatCompletionSource,
                config: &ChatCompletionApiConfig,
                endpoint_path: &str,
                payload: &'a Value,
                _call: GenerationCall,
            ) -> Result<WireRequest<'a>, DomainError> {
                Ok(WireRequest {
                    http: RequestDescriptionDto {
                        transport: RequestTransportDto::Http,
                        method: "POST".to_string(),
                        url: format!("{}{endpoint_path}", config.base_url),
                        headers: Vec::new(),
                    },
                    body: Cow::Borrowed(payload),
                })
            }
        }

        struct NoopPromptCacheRepo;

        #[async_trait]
        impl PromptCacheRepository for NoopPromptCacheRepo {
            async fn load_prompt_digests(
                &self,
                _key: PromptCacheKey,
            ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
                Ok(None)
            }

            async fn save_prompt_digests(
                &self,
                _key: PromptCacheKey,
                _snapshot: PromptDigestSnapshot,
            ) -> Result<(), DomainError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct RecordingWireCodec {
            received_canonical: StdMutex<Vec<Option<Vec<CanonicalMessage>>>>,
        }

        impl ChatCompletionWireCodec for RecordingWireCodec {
            fn encode_request(
                &self,
                request: ChatCompletionWirePayloadRequest,
            ) -> Result<EncodedWirePayload, DomainError> {
                self.received_canonical
                    .lock()
                    .unwrap()
                    .push(request.canonical_messages.clone());
                let messages = request
                    .canonical_messages
                    .map(|msgs| {
                        msgs.into_iter()
                            .map(CanonicalMessage::into_openai_value)
                            .collect()
                    })
                    .unwrap_or_else(|| {
                        request
                            .payload
                            .get("messages")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default()
                    });
                Ok(EncodedWirePayload {
                    endpoint_path: "/chat/completions".to_string(),
                    body: json!({
                        "model": request.payload.get("model").cloned().unwrap_or(Value::Null),
                        "messages": messages,
                    }),
                })
            }
        }

        let wire_codec = Arc::new(RecordingWireCodec::default());
        let service = ChatCompletionService::new(
            Arc::new(DummyChatRepo),
            wire_codec.clone(),
            Arc::new(crate::test_support::TestSecretRepository::always(
                "sk-openai-test",
            )),
            TestSettingsRepository::new(),
            Arc::new(NoopPromptCacheRepo),
            Arc::new(GenerationRuntime::new(None, false)),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        );

        let mut system = CanonicalMessage::new(CanonicalRole::System);
        system
            .parts
            .push(CanonicalContentPart::Text("IR system prompt".to_string()));
        let mut user = CanonicalMessage::new(CanonicalRole::User);
        user.parts
            .push(CanonicalContentPart::Text("IR user turn".to_string()));
        let ir_messages = vec![system, user];

        let ir_dto = ChatCompletionGenerateRequestDto::from_payload(
            json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "messages": [{ "role": "user", "content": "stale fallback should be ignored" }]
            })
            .as_object()
            .cloned()
            .unwrap(),
        )
        .with_canonical_messages(ir_messages.clone());

        let preview = service.preview_request(ir_dto).await.unwrap();
        assert_eq!(preview.body["messages"][0]["role"], "system");
        assert_eq!(preview.body["messages"][0]["content"], "IR system prompt");
        assert_eq!(preview.body["messages"][1]["content"], "IR user turn");

        // Deserialized JSON IPC request keeps canonical_messages as None.
        let ipc_dto: ChatCompletionGenerateRequestDto = serde_json::from_value(json!({
            "chat_completion_source": "openai",
            "model": "gpt-4o",
            "messages": [{ "role": "user", "content": "IPC raw message" }]
        }))
        .unwrap();
        assert!(ipc_dto.canonical_messages.is_none());
        let ipc_preview = service.preview_request(ipc_dto).await.unwrap();
        assert_eq!(
            ipc_preview.body["messages"][0]["content"],
            "IPC raw message"
        );

        let recorded = wire_codec.received_canonical.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0], Some(ir_messages));
        assert_eq!(recorded[1], None);
    }

    #[tokio::test]
    async fn prompt_caching_delegates_ttl_validation_wire_headers_and_stateless_cache_to_wire_codec()
     {
        use std::borrow::Cow;
        use std::sync::{Arc, Mutex as StdMutex};

        use async_trait::async_trait;
        use tt_contracts::observability::{RequestDescriptionDto, RequestTransportDto};
        use tt_domain::errors::DomainError;
        use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
        use tt_domain::models::settings::{PromptCacheTtl, TauriTavernSettings};
        use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
        use tt_ports::repositories::chat_completion_repository::{
            ChatCompletionRepository, ChatCompletionRepositoryGenerateResponse,
            ChatCompletionStreamDelta, ChatCompletionWireCodec, ChatCompletionWirePayloadRequest,
            EncodedWirePayload, GenerationCall, WireRequest,
        };
        use tt_ports::repositories::prompt_cache_repository::{
            PromptCacheRepository, PromptDigestSnapshot,
        };

        use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
        use crate::services::agent_run_retention_test_support::TestSettingsRepository;
        use crate::services::generation_runtime::GenerationRuntime;

        struct CaptureDescribeRepo {
            seen_extra_headers: StdMutex<Vec<std::collections::HashMap<String, String>>>,
        }

        #[async_trait]
        impl ChatCompletionRepository for CaptureDescribeRepo {
            async fn list_models(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
            ) -> Result<Value, DomainError> {
                unreachable!()
            }

            async fn generate(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
                _endpoint_path: &str,
                _payload: &Value,
            ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
                unreachable!()
            }

            async fn generate_stream(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
                _endpoint_path: &str,
                _payload: &Value,
                _sender: GenerationStreamSender,
                _cancel: GenerationCancelReceiver,
            ) -> Result<(), DomainError> {
                unreachable!()
            }

            async fn generate_with_deltas(
                &self,
                _source: ChatCompletionSource,
                _config: &ChatCompletionApiConfig,
                _endpoint_path: &str,
                _payload: &Value,
                _on_delta: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
            ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
                unreachable!()
            }

            async fn close_provider_session(&self, _session_id: &str) {}

            fn describe_request<'a>(
                &self,
                _source: ChatCompletionSource,
                config: &ChatCompletionApiConfig,
                endpoint_path: &str,
                payload: &'a Value,
                _call: GenerationCall,
            ) -> Result<WireRequest<'a>, DomainError> {
                self.seen_extra_headers
                    .lock()
                    .unwrap()
                    .push(config.extra_headers.clone());
                Ok(WireRequest {
                    http: RequestDescriptionDto {
                        transport: RequestTransportDto::Http,
                        method: "POST".to_string(),
                        url: format!("{}{endpoint_path}", config.base_url),
                        headers: Vec::new(),
                    },
                    body: Cow::Borrowed(payload),
                })
            }
        }

        struct NoopPromptCacheRepo;

        #[async_trait]
        impl PromptCacheRepository for NoopPromptCacheRepo {
            async fn load_prompt_digests(
                &self,
                _key: PromptCacheKey,
            ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
                Ok(None)
            }

            async fn save_prompt_digests(
                &self,
                _key: PromptCacheKey,
                _snapshot: PromptDigestSnapshot,
            ) -> Result<(), DomainError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct HookRecordingCodec {
            validated: StdMutex<Vec<(ChatCompletionSource, String, String)>>,
            decorated: StdMutex<Vec<(ChatCompletionSource, String)>>,
            stateless_applied: StdMutex<Vec<(ChatCompletionSource, String)>>,
            reject_1h: bool,
        }

        impl ChatCompletionWireCodec for HookRecordingCodec {
            fn encode_request(
                &self,
                request: ChatCompletionWirePayloadRequest,
            ) -> Result<EncodedWirePayload, DomainError> {
                let endpoint_path = match request.source {
                    ChatCompletionSource::VertexAi => {
                        "/publishers/anthropic/models/claude-3-7-sonnet@20250219:rawPredict"
                            .to_string()
                    }
                    _ => "/chat/completions".to_string(),
                };
                Ok(EncodedWirePayload {
                    endpoint_path,
                    body: Value::Object(request.payload),
                })
            }

            fn validate_prompt_cache_ttl(
                &self,
                source: ChatCompletionSource,
                endpoint_path: &str,
                ttl: &str,
            ) -> Result<(), DomainError> {
                self.validated.lock().unwrap().push((
                    source,
                    endpoint_path.to_string(),
                    ttl.to_string(),
                ));
                if self.reject_1h && ttl == "1h" {
                    return Err(DomainError::InvalidData(
                        "codec rejected 1h ttl".to_string(),
                    ));
                }
                Ok(())
            }

            fn decorate_prompt_cache_wire_headers(
                &self,
                source: ChatCompletionSource,
                cache_scope_key: &str,
                config: &mut ChatCompletionApiConfig,
            ) {
                self.decorated
                    .lock()
                    .unwrap()
                    .push((source, cache_scope_key.to_string()));
                config
                    .extra_headers
                    .insert("X-Codec-Cache-Header".to_string(), "attached".to_string());
            }

            fn apply_stateless_prompt_cache(
                &self,
                source: ChatCompletionSource,
                ttl: &str,
                upstream_payload: &mut Value,
            ) -> bool {
                self.stateless_applied
                    .lock()
                    .unwrap()
                    .push((source, ttl.to_string()));
                if let Some(obj) = upstream_payload.as_object_mut() {
                    obj.insert(
                        "cache_control".to_string(),
                        json!({ "enabled": true, "ttl": ttl }),
                    );
                    return true;
                }
                false
            }
        }

        let settings_repo = TestSettingsRepository::new();
        let mut settings = TauriTavernSettings::default();
        settings.models.claude.prompt_cache_ttl = PromptCacheTtl::OneHour;
        settings_repo.store_tauritavern_settings(settings).await;

        let codec = Arc::new(HookRecordingCodec {
            reject_1h: false,
            ..Default::default()
        });
        let repo = Arc::new(CaptureDescribeRepo {
            seen_extra_headers: StdMutex::new(Vec::new()),
        });
        let service = ChatCompletionService::new(
            repo.clone(),
            codec.clone(),
            Arc::new(crate::test_support::TestSecretRepository::always("secret")),
            settings_repo.clone(),
            Arc::new(NoopPromptCacheRepo),
            Arc::new(GenerationRuntime::new(None, false)),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        );

        let nanogpt_dto = ChatCompletionGenerateRequestDto::from_payload(
            json!({
                "chat_completion_source": "nanogpt",
                "model": "anthropic/claude-sonnet-4-5",
                "messages": [{ "role": "user", "content": "hello" }]
            })
            .as_object()
            .cloned()
            .unwrap(),
        );
        let nanogpt_preview = service.preview_request(nanogpt_dto).await.unwrap();
        assert_eq!(
            nanogpt_preview.payload["cache_control"],
            json!({ "enabled": true, "ttl": "1h" })
        );
        assert_eq!(
            codec.stateless_applied.lock().unwrap().as_slice(),
            &[(ChatCompletionSource::NanoGpt, "1h".to_string())]
        );

        let vertex_dto = ChatCompletionGenerateRequestDto::from_payload(
            json!({
                "chat_completion_source": "vertexai",
                "reverse_proxy": "https://proxy.example.com/projects/p/locations/global",
                "model": "claude-3-7-sonnet@20250219",
                "messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi" }] }]
            })
            .as_object()
            .cloned()
            .unwrap(),
        );
        service.preview_request(vertex_dto.clone()).await.unwrap();
        assert_eq!(codec.decorated.lock().unwrap().len(), 1);
        assert_eq!(
            repo.seen_extra_headers
                .lock()
                .unwrap()
                .last()
                .and_then(|h| h.get("X-Codec-Cache-Header"))
                .map(String::as_str),
            Some("attached")
        );

        let rejecting_service = ChatCompletionService::new(
            repo,
            Arc::new(HookRecordingCodec {
                reject_1h: true,
                ..Default::default()
            }),
            Arc::new(crate::test_support::TestSecretRepository::always("secret")),
            settings_repo,
            Arc::new(NoopPromptCacheRepo),
            Arc::new(GenerationRuntime::new(None, false)),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        );
        let err = rejecting_service
            .preview_request(vertex_dto)
            .await
            .expect_err("wire codec TTL rejection must surface as validation error");
        assert!(err.to_string().contains("codec rejected 1h ttl"));
    }
}
