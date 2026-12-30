//! Mockable LLM client abstraction and Tavern `ChatCompletionService` adapter
//! for WorldCompiler offline enrichment, online Planned Reconstruction, and evaluation.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tracing::warn;

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::errors::ApplicationError;
use crate::services::chat_completion_service::ChatCompletionService;
use crate::services::chat_completion_service::exchange::NormalizedChatCompletionResponse;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_ports::repositories::settings_repository::SettingsRepository;

const LOG_SANITIZED_MAX_CHARS: usize = 160;

/// Redacts common credential patterns (`Bearer`, `sk-`/`key-` tokens, named secret headers/params,
/// and URL basic auth), collapses newlines/whitespace, and caps output to `<= 160` chars.
pub fn sanitize_text_for_log(raw: &str) -> String {
    let redacted = redact_secrets_and_collapse(raw);
    clip_chars_utf8(&redacted, LOG_SANITIZED_MAX_CHARS)
}

/// Formats an `ApplicationError` with its variant classification and secret-redacted detail
/// capped to `<= 160` chars, safe for structured logs and trace diagnostics.
pub fn sanitize_error_for_log(err: &ApplicationError) -> String {
    let (kind, detail) = match err {
        ApplicationError::RateLimited(msg) => ("RateLimited", msg.clone()),
        ApplicationError::Transient(msg) => ("Transient", msg.clone()),
        ApplicationError::UpstreamFailure(failure) => {
            ("UpstreamFailure", format!("{} ({})", failure.code, failure))
        }
        ApplicationError::Cancelled(msg) => ("Cancelled", msg.clone()),
        ApplicationError::InternalError(msg) => ("InternalError", msg.clone()),
        ApplicationError::ValidationError(msg) => ("ValidationError", msg.clone()),
        ApplicationError::Conflict(msg) => ("Conflict", msg.clone()),
        ApplicationError::NotFound(msg) => ("NotFound", msg.clone()),
        ApplicationError::Unauthorized(msg) => ("Unauthorized", msg.clone()),
        ApplicationError::PermissionDenied(msg) => ("PermissionDenied", msg.clone()),
    };

    let clean_detail = redact_secrets_and_collapse(&detail);
    let combined = if clean_detail.is_empty() {
        kind.to_string()
    } else {
        format!("{kind}: {clean_detail}")
    };
    clip_chars_utf8(&combined, LOG_SANITIZED_MAX_CHARS)
}

fn redact_secrets_and_collapse(raw: &str) -> String {
    let step1 = redact_url_basic_auth(raw);
    let step2 = redact_named_secret_fields(&step1);
    let step3 = redact_bearer_tokens(&step2);
    let step4 = redact_prefixed_api_keys(&step3);
    step4.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn redact_url_basic_auth(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(rel_sep) = input[cursor..].find("://") {
        let sep_pos = cursor + rel_sep;
        let after_sep = sep_pos + 3;

        // Verify valid ASCII URL scheme immediately preceding `://`.
        let mut scheme_start = sep_pos;
        for (idx, ch) in input[cursor..sep_pos].char_indices().rev() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.') {
                scheme_start = cursor + idx;
            } else {
                break;
            }
        }
        let scheme = &input[scheme_start..sep_pos];
        let valid_scheme = !scheme.is_empty()
            && scheme
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic());

        if !valid_scheme {
            out.push_str(&input[cursor..after_sep]);
            cursor = after_sep;
            continue;
        }

        // Per RFC 3986 Section 3.2, `userinfo` permits `unreserved / pct-encoded / sub-delims / ":"`
        // (`sub-delims = "!" / "$" / "&" / "'" / "(" / ")" / "*" / "+" / "," / ";" / "="`), and
        // `host` may contain IPv6 `[` / `]`. Terminate authority scanning ONLY on RFC 3986
        // authority delimiters (`/`, `?`, `#`), whitespace, or non-URL enclosing quotes/brackets
        // (`"`, `<`, `>`, `` ` ``, `{`, `}`).
        let mut auth_end = input.len();
        for (rel_idx, ch) in input[after_sep..].char_indices() {
            if ch.is_whitespace()
                || matches!(ch, '/' | '?' | '#' | '"' | '<' | '>' | '`' | '{' | '}')
            {
                auth_end = after_sep + rel_idx;
                break;
            }
        }

        let authority = &input[after_sep..auth_end];
        if let Some(at_rel) = authority.rfind('@')
            && at_rel > 0
        {
            out.push_str(&input[cursor..after_sep]);
            out.push_str("[REDACTED]@");
            out.push_str(&authority[at_rel + 1..]);
            cursor = auth_end;
        } else {
            out.push_str(&input[cursor..after_sep]);
            cursor = after_sep;
        }
    }

    out.push_str(&input[cursor..]);
    out
}

const REDACTED_FIELD_NAMES: &[&str] = &[
    "x-api-key",
    "api_key",
    "api-key",
    "apikey",
    "authorization",
    "access_token",
    "refresh_token",
    "id_token",
    "auth_token",
    "client_secret",
    "api_secret",
    "secret_key",
    "token",
    "secret",
    "key",
];

fn redact_named_secret_fields(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < input.len() {
        let prev_char = out.chars().next_back();
        let at_word_start = prev_char.is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')));

        if at_word_start
            && let Some((matched_name, after_name)) = match_ascii_ci_prefix(&input[i..], REDACTED_FIELD_NAMES)
        {
            let name_end = i + after_name;
            let mut scan = name_end;

            // Allow optional closing quote immediately after JSON key name (e.g. `"api_key": "..."`).
            let had_closing_quote = input[scan..].starts_with(['"', '\'']);
            if had_closing_quote {
                scan += 1;
            }

            // Skip horizontal spaces before `=` or `:`.
            while let Some(ch) = input[scan..].chars().next() {
                if ch == ' ' || ch == '\t' {
                    scan += ch.len_utf8();
                } else {
                    break;
                }
            }

            if let Some(sep) = input[scan..].chars().next()
                && matches!(sep, '=' | ':')
            {
                scan += sep.len_utf8();
                // Skip horizontal spaces after `=` or `:`.
                while let Some(ch) = input[scan..].chars().next() {
                    if ch == ' ' || ch == '\t' {
                        scan += ch.len_utf8();
                    } else {
                        break;
                    }
                }

                let val_start = scan;
                let mut val_end = consume_secret_value(input, val_start);

                // For `authorization: Bearer <token>` / `Basic <token>`, consume both scheme + credential.
                if matched_name.eq_ignore_ascii_case("authorization") && val_end > val_start {
                    let first_tok = &input[val_start..val_end];
                    if matches!(
                        first_tok.to_ascii_lowercase().as_str(),
                        "bearer" | "basic" | "token" | "apikey" | "digest"
                    ) {
                        let mut next = val_end;
                        while let Some(ch) = input[next..].chars().next() {
                            if ch == ' ' || ch == '\t' {
                                next += ch.len_utf8();
                            } else {
                                break;
                            }
                        }
                        if next > val_end {
                            let second_end = consume_secret_value(input, next);
                            if second_end > next {
                                val_end = second_end;
                            }
                        }
                    }
                }

                if val_end > val_start {
                    out.push_str(&input[i..name_end]);
                    if had_closing_quote {
                        out.push('"');
                    }
                    out.push_str("=[REDACTED]");
                    i = val_end;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().expect("non-empty slice");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn redact_bearer_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < input.len() {
        let prev_char = out.chars().next_back();
        let at_word_start = prev_char.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));

        if at_word_start
            && input[i..].len() >= 6
            && input[i..].is_char_boundary(6)
            && input[i..i + 6].eq_ignore_ascii_case("bearer")
        {
            let after_bearer = i + 6;
            let mut scan = after_bearer;
            while let Some(ch) = input[scan..].chars().next() {
                if ch == ' ' || ch == '\t' {
                    scan += ch.len_utf8();
                } else {
                    break;
                }
            }
            if scan > after_bearer {
                let tok_end = consume_secret_value(input, scan);
                if tok_end > scan {
                    out.push_str("Bearer [REDACTED]");
                    i = tok_end;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().expect("non-empty slice");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn redact_prefixed_api_keys(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < input.len() {
        let prev_char = out.chars().next_back();
        let at_word_start = prev_char.is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')));

        if at_word_start
            && let Some((_, prefix_len)) = match_ascii_ci_prefix(&input[i..], &["sk-", "key-"])
        {
            let body_start = i + prefix_len;
            let mut body_end = body_start;
            let mut body_chars = 0usize;
            for (rel_idx, ch) in input[body_start..].char_indices() {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+') {
                    body_end = body_start + rel_idx + ch.len_utf8();
                    body_chars += 1;
                } else {
                    break;
                }
            }
            if body_chars >= 3 {
                out.push_str("[REDACTED_KEY]");
                i = body_end;
                continue;
            }
        }

        let ch = input[i..].chars().next().expect("non-empty slice");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn match_ascii_ci_prefix<'a>(slice: &str, candidates: &[&'a str]) -> Option<(&'a str, usize)> {
    for &cand in candidates {
        let len = cand.len();
        if slice.len() >= len
            && slice.is_char_boundary(len)
            && slice[..len].eq_ignore_ascii_case(cand)
        {
            return Some((cand, len));
        }
    }
    None
}

fn consume_secret_value(input: &str, start: usize) -> usize {
    let Some(first) = input[start..].chars().next() else {
        return start;
    };
    if matches!(first, '"' | '\'') {
        let quote = first;
        let after_open = start + quote.len_utf8();
        let mut escaped = false;
        for (rel_idx, ch) in input[after_open..].char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote {
                return after_open + rel_idx + ch.len_utf8();
            }
            if ch == '\n' || ch == '\r' {
                return after_open + rel_idx;
            }
        }
        return input.len();
    }

    let mut end = start;
    for (rel_idx, ch) in input[start..].char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '&' | ',' | ';' | ')' | ']' | '}' | '>' | '"' | '\'' | '`'
            )
        {
            break;
        }
        end = start + rel_idx + ch.len_utf8();
    }
    end
}

fn clip_chars_utf8(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Provider-agnostic single-turn completion request used by offline IR compilation
/// and online Planned Reconstruction.
#[derive(Debug, Clone)]
pub struct CompilerLlmRequest {
    pub system_prompt: String,
    pub user_prompt: String,
    pub max_tokens: u32,
    pub temperature: f32,
    pub json_mode: bool,
}

/// Normalized text and token-accounting result returned by a compiler LLM client.
#[derive(Debug, Clone, Default)]
pub struct CompilerLlmResponse {
    pub text: String,
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
}

/// Mockable LLM client trait consumed by `WorldCompilerService`.
#[async_trait]
pub trait WorldCompilerLlmClient: Send + Sync {
    async fn complete(
        &self,
        req: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError>;
}

/// Production `WorldCompilerLlmClient` backed by Tavern's `ChatCompletionService`.
///
/// Resolves active routing settings from `oai_settings` via `SettingsRepository`
/// without ever reading or logging secrets (`ChatCompletionService` resolves credentials
/// internally through `SecretRepository`).
pub struct ChatCompletionCompilerLlmClient {
    chat_completion_service: Arc<ChatCompletionService>,
    settings_repository: Arc<dyn SettingsRepository>,
    model_id: String,
    source_override: Option<String>,
}

/// Non-secret OpenAI-compatible provider routing settings extracted from `oai_settings`.
#[derive(Debug, Clone, Default)]
struct ResolvedProviderSettings {
    chat_completion_source: String,
    custom_url: Option<String>,
    custom_api_format: Option<String>,
    reverse_proxy: Option<String>,
    extra_routing_fields: Vec<(&'static str, String)>,
}

const NON_SECRET_ROUTING_FIELDS: &[&str] = &[
    "siliconflow_endpoint",
    "minimax_endpoint",
    "moonshot_endpoint",
    "zai_endpoint",
    "pollinations_endpoint",
    "opencode_endpoint",
    "opencode_api_format",
    "workers_ai_account_id",
    "aws_bedrock_region",
];

impl ChatCompletionCompilerLlmClient {
    pub fn new(
        chat_completion_service: Arc<ChatCompletionService>,
        settings_repository: Arc<dyn SettingsRepository>,
        model_id: impl Into<String>,
        source_override: Option<String>,
    ) -> Self {
        Self {
            chat_completion_service,
            settings_repository,
            model_id: model_id.into(),
            source_override: source_override
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }

    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    pub fn source_override(&self) -> Option<&str> {
        self.source_override.as_deref()
    }

    /// Executes a multi-turn chat completion using the exact same Tavern provider settings
    /// and model binding, enabling A/B harnesses to share one configured provider client
    /// across compiler, reconstructor, and writer roles.
    pub async fn complete_chat_messages(
        &self,
        system_prompt: &str,
        messages: &[(String, String)],
        max_tokens: u32,
        temperature: f32,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        let mut wire_messages = Vec::<Value>::with_capacity(messages.len() + 1);
        if !system_prompt.trim().is_empty() {
            wire_messages.push(json!({
                "role": "system",
                "content": system_prompt,
            }));
        }
        for (role, content) in messages {
            let clean_role = match role.trim().to_ascii_lowercase().as_str() {
                "system" => "system",
                "assistant" => "assistant",
                _ => "user",
            };
            wire_messages.push(json!({
                "role": clean_role,
                "content": content,
            }));
        }

        let payload = self
            .build_payload(wire_messages, max_tokens, temperature, false)
            .await?;
        let dto = ChatCompletionGenerateRequestDto::from_payload(payload);
        let exchange = self
            .chat_completion_service
            .generate_exchange(dto, None)
            .await?;
        Ok(extract_compiler_llm_response(&exchange.normalized_response))
    }

    async fn resolve_provider_settings(&self) -> Result<ResolvedProviderSettings, ApplicationError> {
        let settings_doc = match self.settings_repository.load_shared_user_settings().await {
            Ok(stored) => Some(stored.settings.clone()),
            Err(DomainError::NotFound(_)) => None,
            Err(err) => return Err(ApplicationError::from(err)),
        };

        let custom_url = settings_doc
            .as_ref()
            .and_then(|doc| read_oai_string(doc, "custom_url"));
        let custom_api_format = settings_doc
            .as_ref()
            .and_then(|doc| read_oai_string(doc, "custom_api_format"));
        let reverse_proxy = settings_doc
            .as_ref()
            .and_then(|doc| read_oai_string(doc, "reverse_proxy"));
        let configured_source = settings_doc
            .as_ref()
            .and_then(|doc| read_oai_string(doc, "chat_completion_source"));

        let chat_completion_source = self
            .source_override
            .clone()
            .or(configured_source)
            .unwrap_or_else(|| {
                if custom_url.is_some() {
                    "custom".to_string()
                } else {
                    "deepseek".to_string()
                }
            });

        let mut extra_routing_fields = Vec::new();
        if let Some(doc) = settings_doc.as_ref() {
            for &field in NON_SECRET_ROUTING_FIELDS {
                if let Some(value) = read_oai_string(doc, field) {
                    extra_routing_fields.push((field, value));
                }
            }
        }

        Ok(ResolvedProviderSettings {
            chat_completion_source,
            custom_url,
            custom_api_format,
            reverse_proxy,
            extra_routing_fields,
        })
    }

    async fn build_payload(
        &self,
        messages: Vec<Value>,
        max_tokens: u32,
        temperature: f32,
        json_mode: bool,
    ) -> Result<Map<String, Value>, ApplicationError> {
        let provider = self.resolve_provider_settings().await?;
        let mut payload = Map::new();

        payload.insert(
            "chat_completion_source".to_string(),
            Value::String(provider.chat_completion_source.clone()),
        );
        if provider
            .chat_completion_source
            .eq_ignore_ascii_case("custom")
        {
            if let Some(url) = provider.custom_url {
                payload.insert("custom_url".to_string(), Value::String(url));
            }
            if let Some(format) = provider.custom_api_format {
                payload.insert("custom_api_format".to_string(), Value::String(format));
            }
        }
        if let Some(proxy) = provider.reverse_proxy {
            payload.insert("reverse_proxy".to_string(), Value::String(proxy));
        }
        for (key, value) in provider.extra_routing_fields {
            payload.insert(key.to_string(), Value::String(value));
        }

        payload.insert("model".to_string(), Value::String(self.model_id.clone()));
        payload.insert("messages".to_string(), Value::Array(messages));
        payload.insert("max_tokens".to_string(), json!(max_tokens));
        payload.insert("temperature".to_string(), json!(temperature));
        payload.insert("stream".to_string(), Value::Bool(false));
        // Disable hidden thinking tokens for fast deterministic compiler/writer completions
        // on DeepSeek v4/flash gateways; non-DeepSeek wire builders ignore this field.
        payload.insert("include_reasoning".to_string(), Value::Bool(false));

        if json_mode {
            payload.insert(
                "response_format".to_string(),
                json!({ "type": "json_object" }),
            );
        }

        Ok(payload)
    }
}

#[async_trait]
impl WorldCompilerLlmClient for ChatCompletionCompilerLlmClient {
    async fn complete(
        &self,
        req: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        let mut messages = Vec::<Value>::with_capacity(2);
        if !req.system_prompt.trim().is_empty() {
            messages.push(json!({
                "role": "system",
                "content": req.system_prompt,
            }));
        }
        messages.push(json!({
            "role": "user",
            "content": req.user_prompt,
        }));

        let payload = self
            .build_payload(messages, req.max_tokens, req.temperature, req.json_mode)
            .await?;

        let first_attempt = self
            .chat_completion_service
            .generate_exchange(
                ChatCompletionGenerateRequestDto::from_payload(payload.clone()),
                None,
            )
            .await;

        match first_attempt {
            Ok(exchange) => Ok(extract_compiler_llm_response(&exchange.normalized_response)),
            Err(err) if req.json_mode && is_response_format_rejection(&err) => {
                let safe_err = sanitize_error_for_log(&err);
                warn!(
                    model = %self.model_id,
                    error = %safe_err,
                    "Upstream rejected response_format json_object; retrying without response_format"
                );
                let mut fallback_payload = payload;
                fallback_payload.remove("response_format");
                let exchange = self
                    .chat_completion_service
                    .generate_exchange(
                        ChatCompletionGenerateRequestDto::from_payload(fallback_payload),
                        None,
                    )
                    .await?;
                Ok(extract_compiler_llm_response(&exchange.normalized_response))
            }
            Err(err) => Err(err),
        }
    }
}

fn read_oai_string(doc: &JsonDocument, field: &str) -> Option<String> {
    doc.get::<String>(&["oai_settings", field])
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_response_format_rejection(err: &ApplicationError) -> bool {
    if !matches!(
        err,
        ApplicationError::ValidationError(_) | ApplicationError::UpstreamFailure(_)
    ) {
        return false;
    }
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("response_format")
        || lower.contains("json_object")
        || lower.contains("structured output")
        || lower.contains("unsupported parameter")
        || lower.contains("invalid parameter")
}

pub(crate) fn extract_compiler_llm_response(
    normalized: &NormalizedChatCompletionResponse,
) -> CompilerLlmResponse {
    let text = extract_assistant_text(normalized.assistant_message());
    let raw = normalized.raw();
    let prompt_tokens = raw
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .or_else(|| raw.pointer("/usage/input_tokens").and_then(Value::as_u64))
        .unwrap_or(0) as usize;
    let completion_tokens = raw
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .or_else(|| raw.pointer("/usage/output_tokens").and_then(Value::as_u64))
        .unwrap_or(0) as usize;

    CompilerLlmResponse {
        text,
        prompt_tokens,
        completion_tokens,
    }
}

fn extract_assistant_text(message: &Map<String, Value>) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    Value::String(s) => out.push_str(s),
                    Value::Object(obj) => {
                        if let Some(s) = obj
                            .get("text")
                            .and_then(Value::as_str)
                            .or_else(|| obj.get("content").and_then(Value::as_str))
                        {
                            out.push_str(s);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => String::new(),
    }
}
