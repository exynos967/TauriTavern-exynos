//! Mockable LLM client abstraction and Tavern `ChatCompletionService` adapter
//! for WorldCompiler offline enrichment, online Planned Reconstruction, and evaluation.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tracing::warn;

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::errors::ApplicationError;
use crate::services::chat_completion_service::ChatCompletionService;
use crate::services::chat_completion_service::exchange::NormalizedChatCompletionResponse;
use crate::services::context_compiler_service::resolve_oai_settings_model_id;
use crate::services::llm_connection_service::extract_connection_routing_fields;
use tt_contracts::llm_ir::extract_usage_view;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::settings::{WorldCompilerApi, WorldCompilerSettings};
use tt_domain::models::world_info::distill::sha256_hex;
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
        let at_word_start =
            prev_char.is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')));

        if at_word_start
            && let Some((matched_name, after_name)) =
                match_ascii_ci_prefix(&input[i..], REDACTED_FIELD_NAMES)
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
        let at_word_start =
            prev_char.is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')));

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

/// Provider-agnostic completion request used by offline IR compilation
/// and online Planned Reconstruction / Adaptive Multi-Step Retrieval Agent.
///
/// `followup_messages` holds optional `(role, content)` turns appended AFTER the
/// byte-stable `[system_prompt, user(user_prompt)]` prefix so Steps 2..N of the
/// multi-step Agent preserve prompt KV-prefix cache hits across providers.
#[derive(Debug, Clone, Default)]
pub struct CompilerLlmRequest {
    pub system_prompt: String,
    pub user_prompt: String,
    pub followup_messages: Vec<(String, String)>,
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

/// Safe numeric-only usage snapshot tracked by `ChatCompletionCompilerLlmClient`,
/// reusing host `extract_usage_view` to surface optional provider-reported prompt cache hits.
///
/// Missing `cached_tokens` / `cache_read` is strictly preserved as `None` (NEVER conflated with
/// `Some(0)`) and NEVER subtracted from `total_prompt_tokens`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompilerLlmCacheUsageSnapshot {
    pub calls_completed: usize,
    pub calls_with_cached_tokens: usize,
    pub total_prompt_tokens: usize,
    pub total_completion_tokens: usize,
    pub total_cached_tokens: Option<usize>,
    pub last_cached_tokens: Option<usize>,
}

/// Mockable LLM client trait consumed by `WorldCompilerService`.
#[async_trait]
pub trait WorldCompilerLlmClient: Send + Sync {
    async fn complete(
        &self,
        req: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError>;

    /// Returns a non-secret, deterministic routing identity for this client (model + provider
    /// route, NEVER credentials or raw secret URLs). Used by background offline LLM governance
    /// to isolate failures per route and automatically recover on model/provider switch.
    async fn route_identity(&self) -> String {
        "default".to_string()
    }

    /// Optional safe numeric usage snapshot (including provider-reported `cached_tokens` when
    /// available). Default returns `None` so existing mock implementations need zero changes.
    fn usage_diagnostics_snapshot(&self) -> Option<CompilerLlmCacheUsageSnapshot> {
        None
    }
}

/// Safe, deterministic resolution result for the manual World Compiler LLM route.
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedManualLlmRoute {
    /// Dedicated secondary compiler API (`settings.api`) is fully configured and valid.
    SecondaryApi { api: WorldCompilerApi },
    /// Secondary API is unset (`settings.api == None`), falling back to a frozen snapshot
    /// of the active chat completion connection and resolved model ID.
    ChatFallback {
        model_id: String,
        routing_override: Map<String, Value>,
    },
    /// `settings.api` is `Some(...)` but invalid or incomplete; manual LLM compilation
    /// MUST fail closed and never silently fall back to the main chat API.
    InvalidSecondaryApi { reason: String },
    /// `settings.api` is `None` and no valid model ID is configured in either
    /// `agent_model_override` or `oai_settings`.
    Unavailable,
}

impl ResolvedManualLlmRoute {
    pub fn route_source(&self) -> &'static str {
        match self {
            Self::SecondaryApi { .. } => "secondary_api",
            Self::ChatFallback { .. } => "chat_fallback",
            Self::InvalidSecondaryApi { .. } => "invalid_secondary_api",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn route_label(&self) -> Option<String> {
        match self {
            Self::SecondaryApi { api } => Some(format!("Secondary API · {}", api.model.trim())),
            Self::ChatFallback { model_id, .. } => Some(format!("Chat API · {}", model_id.trim())),
            Self::InvalidSecondaryApi { .. } | Self::Unavailable => None,
        }
    }

    pub fn into_llm_client(
        self,
        chat_completion: Arc<ChatCompletionService>,
        settings_repository: Arc<dyn SettingsRepository>,
    ) -> Result<ChatCompletionCompilerLlmClient, ApplicationError> {
        match self {
            Self::SecondaryApi { api } => Ok(ChatCompletionCompilerLlmClient::from_compiler_api(
                chat_completion,
                settings_repository,
                &api,
            )),
            Self::ChatFallback {
                model_id,
                routing_override,
            } => Ok(ChatCompletionCompilerLlmClient::new_with_routing_override(
                chat_completion,
                settings_repository,
                model_id,
                routing_override,
            )),
            Self::InvalidSecondaryApi { reason } => Err(ApplicationError::ValidationError(
                format!("World Compiler secondary API configuration is invalid: {reason}"),
            )),
            Self::Unavailable => Err(ApplicationError::ValidationError(
                "No valid LLM model is configured for manual semantic compilation.".to_string(),
            )),
        }
    }
}

/// Validates and normalizes a configured secondary `WorldCompilerApi`, failing closed when
/// `base_url`, `model`, or `secret_id` is missing or invalid.
pub(super) fn validate_secondary_compiler_api(
    raw_api: &WorldCompilerApi,
) -> Result<WorldCompilerApi, String> {
    let mut api = raw_api.clone();
    if let Err(err) = api.normalize() {
        return Err(sanitize_text_for_log(&err.to_string()));
    }
    if api.model.trim().is_empty() {
        return Err("Model ID is missing.".to_string());
    }
    if api.secret_id.trim().is_empty() {
        return Err("API secret is missing.".to_string());
    }
    Ok(api)
}

fn extract_frozen_chat_routing_override(settings_doc: Option<&JsonDocument>) -> Map<String, Value> {
    let mut routing = settings_doc
        .and_then(|doc| {
            doc.get::<Map<String, Value>>(&["oai_settings"])
                .ok()
                .flatten()
        })
        .map(|oai| extract_connection_routing_fields(&oai))
        .unwrap_or_default();

    routing.retain(|_, value| !matches!(value, Value::String(s) if s.trim().is_empty()));

    let source = routing
        .get("chat_completion_source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            let has_custom_url = routing
                .get("custom_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            if has_custom_url {
                "custom".to_string()
            } else {
                "deepseek".to_string()
            }
        });

    routing.insert(
        "chat_completion_source".to_string(),
        Value::String(source.clone()),
    );
    if !source.eq_ignore_ascii_case("custom") {
        routing.remove("custom_url");
        routing.remove("custom_api_format");
    }
    routing
}

/// Shared, deterministic LLM route resolver used by both `inspect_compiler_status` and manual
/// `CompileBook` execution.
///
/// - When `settings.api` is `Some(_)`, validates it strictly and fails closed on any invalid or
///   incomplete configuration (never silently falling back to the main chat API).
/// - When `settings.api` is `None`, loads shared user settings at most once, resolves the active
///   model ID (`agent_model_override` -> `oai_settings`), and freezes the active chat provider
///   routing fields into `routing_override` so mid-compile provider switches never cause drift.
pub async fn resolve_manual_compiler_llm_route(
    settings: &WorldCompilerSettings,
    settings_repository: Option<&dyn SettingsRepository>,
) -> Result<ResolvedManualLlmRoute, ApplicationError> {
    if let Some(raw_api) = settings.api.as_ref() {
        return Ok(match validate_secondary_compiler_api(raw_api) {
            Ok(api) => ResolvedManualLlmRoute::SecondaryApi { api },
            Err(reason) => ResolvedManualLlmRoute::InvalidSecondaryApi { reason },
        });
    }

    let stored_settings = match settings_repository {
        Some(repo) => match repo.load_shared_user_settings().await {
            Ok(stored) => Some(stored),
            Err(DomainError::NotFound(_)) => None,
            Err(err) => return Err(ApplicationError::from(err)),
        },
        None => None,
    };
    let settings_doc = stored_settings.as_deref().map(|stored| &stored.settings);

    let model_id = settings
        .agent_model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| settings_doc.and_then(resolve_oai_settings_model_id));

    let Some(model_id) = model_id else {
        return Ok(ResolvedManualLlmRoute::Unavailable);
    };

    let routing_override = extract_frozen_chat_routing_override(settings_doc);
    Ok(ResolvedManualLlmRoute::ChatFallback {
        model_id,
        routing_override,
    })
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
    routing_override: Option<Map<String, Value>>,
    custom_secret_slot: Option<String>,
    usage_stats: Mutex<CompilerLlmCacheUsageSnapshot>,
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
            routing_override: None,
            custom_secret_slot: None,
            usage_stats: Mutex::new(CompilerLlmCacheUsageSnapshot::default()),
        }
    }

    pub fn new_with_routing_override(
        chat_completion_service: Arc<ChatCompletionService>,
        settings_repository: Arc<dyn SettingsRepository>,
        model_id: impl Into<String>,
        routing_override: Map<String, Value>,
    ) -> Self {
        let sanitized_routing = extract_connection_routing_fields(&routing_override);
        let source_override = sanitized_routing
            .get("chat_completion_source")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Self {
            chat_completion_service,
            settings_repository,
            model_id: model_id.into(),
            source_override,
            routing_override: Some(sanitized_routing),
            custom_secret_slot: None,
            usage_stats: Mutex::new(CompilerLlmCacheUsageSnapshot::default()),
        }
    }

    pub fn from_compiler_api(
        chat: Arc<ChatCompletionService>,
        settings: Arc<dyn SettingsRepository>,
        api: &tt_domain::models::settings::WorldCompilerApi,
    ) -> Self {
        let routing = Map::from_iter([
            ("chat_completion_source".into(), json!("custom")),
            ("custom_url".into(), json!(api.base_url)),
            ("custom_api_format".into(), json!("openai_compat")),
            ("secret_id".into(), json!(api.secret_id)),
        ]);
        let mut client = Self::new_with_routing_override(chat, settings, &api.model, routing);
        client.custom_secret_slot = Some(api.secret_slot());
        client
    }

    fn request_dto(&self, payload: Map<String, Value>) -> ChatCompletionGenerateRequestDto {
        let mut dto = ChatCompletionGenerateRequestDto::from_payload(payload);
        dto.custom_secret_slot = self.custom_secret_slot.clone();
        dto
    }

    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    pub fn source_override(&self) -> Option<&str> {
        self.source_override.as_deref()
    }

    pub fn cache_usage_snapshot(&self) -> CompilerLlmCacheUsageSnapshot {
        self.usage_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn format_safe_usage_diagnostic(&self) -> String {
        let snap = self.cache_usage_snapshot();
        let cached_str = snap
            .total_cached_tokens
            .map_or_else(|| "none".to_string(), |v| v.to_string());
        format!(
            "compiler_llm_usage: calls={} prompt_tokens={} completion_tokens={} cached_tokens={} cached_reported_calls={}",
            snap.calls_completed,
            snap.total_prompt_tokens,
            snap.total_completion_tokens,
            cached_str,
            snap.calls_with_cached_tokens,
        )
    }

    fn record_usage_stats(&self, resp: &CompilerLlmResponse, cached_tokens: Option<usize>) {
        let mut stats = self
            .usage_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stats.calls_completed = stats.calls_completed.saturating_add(1);
        stats.total_prompt_tokens = stats.total_prompt_tokens.saturating_add(resp.prompt_tokens);
        stats.total_completion_tokens = stats
            .total_completion_tokens
            .saturating_add(resp.completion_tokens);
        stats.last_cached_tokens = cached_tokens;
        if let Some(cached) = cached_tokens {
            stats.calls_with_cached_tokens = stats.calls_with_cached_tokens.saturating_add(1);
            stats.total_cached_tokens = Some(
                stats
                    .total_cached_tokens
                    .unwrap_or(0)
                    .saturating_add(cached),
            );
        }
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
        let dto = self.request_dto(payload);
        let exchange = self
            .chat_completion_service
            .generate_exchange(dto, None)
            .await?;
        let (resp, cached_tokens) =
            extract_compiler_llm_response_with_cached(&exchange.normalized_response);
        self.record_usage_stats(&resp, cached_tokens);
        Ok(resp)
    }

    async fn resolve_provider_settings(
        &self,
    ) -> Result<ResolvedProviderSettings, ApplicationError> {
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
        let mut payload = if let Some(override_map) = &self.routing_override {
            override_map.clone()
        } else {
            let provider = self.resolve_provider_settings().await?;
            let mut map = Map::new();

            map.insert(
                "chat_completion_source".to_string(),
                Value::String(provider.chat_completion_source.clone()),
            );
            if provider
                .chat_completion_source
                .eq_ignore_ascii_case("custom")
            {
                if let Some(url) = provider.custom_url {
                    map.insert("custom_url".to_string(), Value::String(url));
                }
                if let Some(format) = provider.custom_api_format {
                    map.insert("custom_api_format".to_string(), Value::String(format));
                }
            }
            if let Some(proxy) = provider.reverse_proxy {
                map.insert("reverse_proxy".to_string(), Value::String(proxy));
            }
            for (key, value) in provider.extra_routing_fields {
                map.insert(key.to_string(), Value::String(value));
            }
            map
        };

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
        } else {
            payload.remove("response_format");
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
        let mut messages = Vec::<Value>::with_capacity(2 + req.followup_messages.len());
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
        for (role, content) in &req.followup_messages {
            let clean_role = match role.trim().to_ascii_lowercase().as_str() {
                "assistant" => "assistant",
                "system" => "system",
                _ => "user",
            };
            messages.push(json!({
                "role": clean_role,
                "content": content,
            }));
        }

        let payload = self
            .build_payload(messages, req.max_tokens, req.temperature, req.json_mode)
            .await?;

        let first_attempt = self
            .chat_completion_service
            .generate_exchange(self.request_dto(payload.clone()), None)
            .await;

        match first_attempt {
            Ok(exchange) => {
                let (resp, cached_tokens) =
                    extract_compiler_llm_response_with_cached(&exchange.normalized_response);
                self.record_usage_stats(&resp, cached_tokens);
                Ok(resp)
            }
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
                    .generate_exchange(self.request_dto(fallback_payload), None)
                    .await?;
                let (resp, cached_tokens) =
                    extract_compiler_llm_response_with_cached(&exchange.normalized_response);
                self.record_usage_stats(&resp, cached_tokens);
                Ok(resp)
            }
            Err(err) => Err(err),
        }
    }

    fn usage_diagnostics_snapshot(&self) -> Option<CompilerLlmCacheUsageSnapshot> {
        Some(self.cache_usage_snapshot())
    }

    async fn route_identity(&self) -> String {
        let mut canonical = String::with_capacity(256);
        canonical.push_str("chat_route_v1|model=");
        canonical.push_str(self.model_id.trim());

        if let Some(override_map) = &self.routing_override {
            let mut entries: Vec<(&str, String)> = override_map
                .iter()
                .filter_map(|(k, v)| {
                    let val = match v {
                        Value::String(s) => strip_url_sensitive_parts(s.trim()),
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        _ => return None,
                    };
                    Some((k.as_str(), val))
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in entries {
                canonical.push('|');
                canonical.push_str(k);
                canonical.push('=');
                canonical.push_str(&v);
            }
        } else if let Ok(provider) = self.resolve_provider_settings().await {
            canonical.push_str("|source=");
            canonical.push_str(provider.chat_completion_source.trim());
            if let Some(url) = provider.custom_url.as_deref() {
                canonical.push_str("|custom_url=");
                canonical.push_str(&strip_url_sensitive_parts(url));
            }
            if let Some(fmt) = provider.custom_api_format.as_deref() {
                canonical.push_str("|custom_api_format=");
                canonical.push_str(fmt.trim());
            }
            if let Some(proxy) = provider.reverse_proxy.as_deref() {
                canonical.push_str("|reverse_proxy=");
                canonical.push_str(&strip_url_sensitive_parts(proxy));
            }
            let mut extras = provider.extra_routing_fields;
            extras.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in extras {
                canonical.push('|');
                canonical.push_str(k);
                canonical.push('=');
                canonical.push_str(&strip_url_sensitive_parts(&v));
            }
        } else if let Some(source) = self.source_override.as_deref() {
            canonical.push_str("|source=");
            canonical.push_str(source.trim());
        }

        let digest = sha256_hex(&canonical);
        format!("chat_route:{}", &digest[..24])
    }
}

fn strip_url_sensitive_parts(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if let Some((scheme, rest)) = without_query.split_once("://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);
        let host_part = authority
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority);
        format!("{scheme}://{host_part}{path}")
    } else {
        without_query.to_string()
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

pub(crate) fn extract_compiler_llm_response_with_cached(
    normalized: &NormalizedChatCompletionResponse,
) -> (CompilerLlmResponse, Option<usize>) {
    let text = extract_assistant_text(normalized.assistant_message());
    let raw = normalized.raw();
    let usage_view = extract_usage_view(raw);

    // Preserve total input tokens verbatim without ever subtracting cached_tokens.
    let prompt_tokens = usage_view
        .as_ref()
        .and_then(|u| u.input)
        .or_else(|| raw.pointer("/usage/prompt_tokens").and_then(Value::as_u64))
        .or_else(|| raw.pointer("/usage/input_tokens").and_then(Value::as_u64))
        .unwrap_or(0) as usize;
    let completion_tokens = usage_view
        .as_ref()
        .and_then(|u| u.output)
        .or_else(|| {
            raw.pointer("/usage/completion_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| raw.pointer("/usage/output_tokens").and_then(Value::as_u64))
        .unwrap_or(0) as usize;
    // Preserve missing cached_tokens as `None` (never conflate omission with `Some(0)`).
    let cached_tokens = usage_view
        .as_ref()
        .and_then(|u| u.cache_read)
        .map(|n| n as usize);

    (
        CompilerLlmResponse {
            text,
            prompt_tokens,
            completion_tokens,
        },
        cached_tokens,
    )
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

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::{Map, Value, json};
    use tokio::sync::Mutex;

    use super::{ChatCompletionCompilerLlmClient, CompilerLlmRequest, WorldCompilerLlmClient};
    use crate::services::chat_completion_service::ChatCompletionService;
    use crate::services::generation_runtime::GenerationRuntime;
    use crate::services::llm_connection_service::extract_connection_routing_fields;
    use crate::test_support::TestSecretRepository;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::observability::{RequestDescriptionDto, RequestTransportDto};
    use tt_domain::errors::DomainError;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::persona::Personas;
    use tt_domain::models::secret::SecretKeys;
    use tt_domain::models::settings::revision::{SettingsRevisionTransition, UserSettingsRevision};
    use tt_domain::models::settings::{ChatBackupSettings, SettingsSnapshot, TauriTavernSettings};
    use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
    use tt_ports::repositories::chat_completion_repository::{
        ChatCompletionApiConfig, ChatCompletionNormalizationReport, ChatCompletionRepository,
        ChatCompletionRepositoryGenerateResponse, ChatCompletionSource, ChatCompletionStreamDelta,
        ChatCompletionWireCodec, ChatCompletionWirePayloadRequest, EncodedWirePayload,
        GenerationCall, WireRequest,
    };
    use tt_ports::repositories::prompt_cache_repository::{
        PromptCacheKey, PromptCacheRepository, PromptDigestSnapshot,
    };
    use tt_ports::repositories::secret_repository::SecretRepository;
    use tt_ports::repositories::settings_repository::{
        PresetsSettingsSnapshot, SettingsAggregateSignature, SettingsCommitResult,
        SettingsRepository, StoredUserSettings,
    };

    struct CountingSettingsRepo {
        doc: JsonDocument,
        load_calls: AtomicUsize,
    }

    impl CountingSettingsRepo {
        fn from_json(value: Value) -> Arc<Self> {
            Arc::new(Self {
                doc: JsonDocument::from_serialize(&value).expect("valid settings json"),
                load_calls: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl SettingsRepository for CountingSettingsRepo {
        async fn save_tauritavern_settings(
            &self,
            _: &TauriTavernSettings,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
            Ok(TauriTavernSettings::default())
        }
        async fn reset_tauritavern_settings(
            &self,
            _: ChatBackupSettings,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn save_user_settings(&self, _: JsonDocument) -> Result<Personas, DomainError> {
            unimplemented!()
        }
        async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
            self.load_calls.fetch_add(1, Ordering::SeqCst);
            Ok(StoredUserSettings {
                settings: self.doc.clone(),
                revision: UserSettingsRevision {
                    hash_algorithm: "sha256".to_string(),
                    settings_hash: "stub".to_string(),
                },
                section_hashes: BTreeMap::new(),
            })
        }
        async fn reset_user_settings(&self, _: &[String]) -> Result<(), DomainError> {
            Ok(())
        }
        async fn begin_commit(
            &self,
            _: Option<UserSettingsRevision>,
        ) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish_commit(
            &self,
            _: &str,
            _: u64,
        ) -> Result<SettingsCommitResult, DomainError> {
            unimplemented!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn create_snapshot(&self, _: JsonDocument) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
            Ok(Vec::new())
        }
        async fn load_snapshot(&self, _: &str) -> Result<JsonDocument, DomainError> {
            unimplemented!()
        }
        async fn get_sillytavern_settings_signature(
            &self,
        ) -> Result<SettingsAggregateSignature, DomainError> {
            Ok(SettingsAggregateSignature::default())
        }
        async fn get_themes(&self) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_moving_ui_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_quick_reply_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_reasoning_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            Ok((Vec::new(), Vec::new()))
        }
        async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError> {
            Ok(PresetsSettingsSnapshot::default())
        }
        async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }
        async fn update_global_worldbooks(
            &self,
            names: Vec<String>,
        ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError> {
            let rev = UserSettingsRevision {
                hash_algorithm: "sha256".to_string(),
                settings_hash: "stub".to_string(),
            };
            Ok((
                names,
                SettingsRevisionTransition {
                    previous: rev.clone(),
                    current: rev,
                },
            ))
        }
    }

    struct NoopPromptCacheRepo;

    #[async_trait]
    impl PromptCacheRepository for NoopPromptCacheRepo {
        async fn load_prompt_digests(
            &self,
            _: PromptCacheKey,
        ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
            Ok(None)
        }
        async fn save_prompt_digests(
            &self,
            _: PromptCacheKey,
            _: PromptDigestSnapshot,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct PassThroughWireCodec;

    impl ChatCompletionWireCodec for PassThroughWireCodec {
        fn encode_request(
            &self,
            request: ChatCompletionWirePayloadRequest,
        ) -> Result<EncodedWirePayload, DomainError> {
            Ok(EncodedWirePayload {
                endpoint_path: "/chat/completions".to_string(),
                body: Value::Object(request.payload),
            })
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedGenerateCall {
        source: ChatCompletionSource,
        base_url: String,
        api_key: String,
        additional_headers: std::collections::HashMap<String, String>,
        payload: Value,
    }

    #[derive(Default)]
    struct RecordingChatRepo {
        recorded: Mutex<Vec<RecordedGenerateCall>>,
    }

    #[async_trait]
    impl ChatCompletionRepository for RecordingChatRepo {
        async fn list_models(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
        ) -> Result<Value, DomainError> {
            Ok(json!({ "data": [] }))
        }

        async fn generate(
            &self,
            source: ChatCompletionSource,
            config: &ChatCompletionApiConfig,
            _endpoint_path: &str,
            payload: &Value,
        ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
            self.recorded.lock().await.push(RecordedGenerateCall {
                source,
                base_url: config.base_url.clone(),
                api_key: config.api_key.clone(),
                additional_headers: config.additional_headers.clone(),
                payload: payload.clone(),
            });

            Ok(ChatCompletionRepositoryGenerateResponse::new(
                json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": { "role": "assistant", "content": "{\"ok\":true}" }
                    }],
                    "usage": {
                        "prompt_tokens": 10,
                        "completion_tokens": 5
                    }
                }),
                ChatCompletionNormalizationReport::default(),
            ))
        }

        async fn generate_stream(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
            _: &str,
            _: &Value,
            _: GenerationStreamSender,
            _: GenerationCancelReceiver,
        ) -> Result<(), DomainError> {
            unreachable!()
        }

        async fn generate_with_deltas(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
            _: &str,
            _: &Value,
            _: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
        ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
            unreachable!()
        }

        async fn close_provider_session(&self, _: &str) {}

        fn describe_request<'a>(
            &self,
            _: ChatCompletionSource,
            config: &ChatCompletionApiConfig,
            endpoint_path: &str,
            payload: &'a Value,
            _: GenerationCall,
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

    fn global_provider_b_settings() -> Value {
        json!({
            "oai_settings": {
                "chat_completion_source": "custom",
                "custom_url": "https://global-provider-b.example/v1",
                "custom_api_format": "claude_messages",
                "reverse_proxy": "https://global-proxy-b.example",
                "siliconflow_endpoint": "cn",
                "minimax_endpoint": "cn",
                "moonshot_endpoint": "cn",
                "zai_endpoint": "coding",
                "pollinations_endpoint": "anonymous",
                "opencode_endpoint": "go",
                "opencode_api_format": "gemini",
                "workers_ai_account_id": "global-cf-account-b",
                "aws_bedrock_region": "eu-central-1",
            }
        })
    }

    fn build_chat_service(
        chat_repo: Arc<RecordingChatRepo>,
        settings_repo: Arc<dyn SettingsRepository>,
        secret_repo: Arc<dyn SecretRepository>,
    ) -> Arc<ChatCompletionService> {
        Arc::new(ChatCompletionService::new(
            chat_repo,
            Arc::new(PassThroughWireCodec),
            secret_repo,
            settings_repo,
            Arc::new(NoopPromptCacheRepo),
            Arc::new(GenerationRuntime::new(None, false)),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
                .expect("ignored ios policy"),
        ))
    }

    #[tokio::test]
    async fn compiler_api_uses_its_own_bound_secret_without_global_fallback() {
        let settings = CountingSettingsRepo::from_json(global_provider_b_settings());
        let repo = Arc::new(RecordingChatRepo::default());
        let mut api = tt_domain::models::settings::WorldCompilerApi {
            base_url: "https://side.example/v1".into(),
            model: "side-model".into(),
            secret_id: "side-id".into(),
            embedding_model: None,
        };
        let secrets = Arc::new(TestSecretRepository::with_entries(&[
            (&api.secret_slot(), Some("side-id"), "scoped-token"),
            (SecretKeys::CUSTOM, None, "main-token"),
        ]));
        let chat = build_chat_service(repo.clone(), settings.clone(), secrets);
        let request = || CompilerLlmRequest {
            system_prompt: "system".into(),
            user_prompt: "scene".into(),
            followup_messages: Vec::new(),
            max_tokens: 256,
            temperature: 0.0,
            json_mode: false,
        };
        ChatCompletionCompilerLlmClient::from_compiler_api(chat.clone(), settings.clone(), &api)
            .complete(request())
            .await
            .unwrap();
        api.base_url = "https://other.example/v1".into();
        assert!(
            ChatCompletionCompilerLlmClient::from_compiler_api(chat, settings.clone(), &api)
                .complete(request())
                .await
                .is_err()
        );
        let calls = repo.recorded.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].base_url, "https://side.example/v1");
        assert_eq!(calls[0].api_key, "scoped-token");
        assert_eq!(calls[0].payload["model"], "side-model");
        assert!(!calls[0].payload.to_string().contains("scoped-token"));
        assert_eq!(settings.load_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn routing_override_isolates_custom_connection_a_from_global_provider_b() {
        let settings_repo = CountingSettingsRepo::from_json(global_provider_b_settings());
        let settings_dyn: Arc<dyn SettingsRepository> = settings_repo.clone();
        let chat_repo = Arc::new(RecordingChatRepo::default());
        let secret_repo: Arc<dyn SecretRepository> =
            Arc::new(TestSecretRepository::with_entries(&[
                (SecretKeys::CUSTOM, Some("secret-conn-a"), "sk-conn-a"),
                (SecretKeys::CUSTOM, None, "sk-global-b"),
            ]));
        let chat_service = build_chat_service(chat_repo.clone(), settings_dyn.clone(), secret_repo);

        // Connection A payload with stray chat fields mixed in to verify strict whitelisting.
        let connection_a_payload = json!({
            "chat_completion_source": "custom",
            "custom_url": "https://conn-a.private.example/v1",
            "custom_api_format": "openai_responses",
            "secret_id": "secret-conn-a",
            "reverse_proxy": "https://proxy-conn-a.example",
            "proxy_password": "proxy-password-a",
            "custom_prompt_post_processing": "merge",
            "custom_include_headers": "{\"X-Conn\":\"A\"}",
            "custom_include_body": "{\"tenant\":\"conn-a\"}",
            "custom_exclude_body": "[\"frequency_penalty\"]",
            "custom_claude_prompt_caching": true,
            "custom_openai_responses_websocket": true,
            "model": "stale-chat-model",
            "messages": [{"role": "user", "content": "private chat history"}],
            "tools": [{"type": "function", "function": {"name": "leak_me"}}],
            "stream": true,
            "temperature": 1.8,
            "max_tokens": 9999,
            "response_format": {"type": "json_schema"},
        })
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);

        let client = ChatCompletionCompilerLlmClient::new_with_routing_override(
            chat_service,
            settings_dyn,
            "compiler-model-a",
            connection_a_payload,
        );

        assert_eq!(client.model_id(), "compiler-model-a");
        assert_eq!(client.source_override(), Some("custom"));

        let messages = vec![json!({"role": "user", "content": "Reconstruct brief"})];
        let payload = client
            .build_payload(messages.clone(), 512, 0.0, true)
            .await
            .expect("build_payload should succeed");

        // Global settings repository must NEVER be consulted when routing_override is present.
        assert_eq!(settings_repo.load_calls.load(Ordering::SeqCst), 0);

        // Connection A routing/auth/proxy/adapter hints must be preserved verbatim.
        assert_eq!(payload["chat_completion_source"], "custom");
        assert_eq!(payload["custom_url"], "https://conn-a.private.example/v1");
        assert_eq!(payload["custom_api_format"], "openai_responses");
        assert_eq!(payload["secret_id"], "secret-conn-a");
        assert_eq!(payload["reverse_proxy"], "https://proxy-conn-a.example");
        assert_eq!(payload["proxy_password"], "proxy-password-a");
        assert_eq!(payload["custom_prompt_post_processing"], "merge");
        assert_eq!(payload["custom_include_headers"], "{\"X-Conn\":\"A\"}");
        assert_eq!(payload["custom_include_body"], "{\"tenant\":\"conn-a\"}");
        assert_eq!(payload["custom_exclude_body"], "[\"frequency_penalty\"]");
        assert_eq!(payload["custom_claude_prompt_caching"], true);
        assert_eq!(payload["custom_openai_responses_websocket"], true);

        // Compiler generation fields must be set cleanly; stray chat fields must be stripped.
        assert_eq!(payload["model"], "compiler-model-a");
        assert_eq!(payload["messages"], Value::Array(messages.clone()));
        assert_eq!(payload["max_tokens"], 512);
        assert_eq!(payload["temperature"], 0.0);
        assert_eq!(payload["stream"], false);
        assert_eq!(payload["include_reasoning"], false);
        assert_eq!(payload["response_format"], json!({ "type": "json_object" }));
        assert!(payload.get("tools").is_none());

        // Zero extra routing fields from global Provider B may leak into payload.
        for leaked_global_key in [
            "siliconflow_endpoint",
            "minimax_endpoint",
            "moonshot_endpoint",
            "zai_endpoint",
            "pollinations_endpoint",
            "opencode_endpoint",
            "opencode_api_format",
            "workers_ai_account_id",
            "aws_bedrock_region",
        ] {
            assert!(
                payload.get(leaked_global_key).is_none(),
                "global Provider B field `{leaked_global_key}` leaked into Connection A payload"
            );
        }

        // json_mode=false must omit response_format cleanly.
        let non_json_payload = client
            .build_payload(messages, 256, 0.2, false)
            .await
            .expect("build_payload without json_mode should succeed");
        assert!(non_json_payload.get("response_format").is_none());
        assert_eq!(settings_repo.load_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn routing_override_preserves_source_specific_fields_without_global_oai_leakage() {
        let settings_repo = CountingSettingsRepo::from_json(global_provider_b_settings());
        let settings_dyn: Arc<dyn SettingsRepository> = settings_repo.clone();
        let chat_repo = Arc::new(RecordingChatRepo::default());
        let secret_repo: Arc<dyn SecretRepository> =
            Arc::new(TestSecretRepository::always("unused"));
        let chat_service = build_chat_service(chat_repo, settings_dyn.clone(), secret_repo);

        let bedrock_generation_params = json!({
            "chat_completion_source": "aws_bedrock",
            "model": "chat-bedrock-model",
            "secret_id": "bedrock-secret-a",
            "aws_bedrock_region": "us-west-2",
            "aws_bedrock_use_custom_template": true,
            "aws_bedrock_custom_template": "{\"messages\":{{messages}}}",
            "aws_bedrock_custom_response_path": "output.text",
            "aws_bedrock_custom_stream_path": "delta.text",
            "messages": [{"role": "user", "content": "chat"}],
            "stream": true,
        })
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);

        let routing_override = extract_connection_routing_fields(&bedrock_generation_params);
        let client = ChatCompletionCompilerLlmClient::new_with_routing_override(
            chat_service,
            settings_dyn,
            "us.amazon.nova-pro-v1:0",
            routing_override,
        );

        let payload = client
            .build_payload(
                vec![json!({"role": "user", "content": "Compile"})],
                400,
                0.0,
                false,
            )
            .await
            .expect("build_payload should succeed");

        assert_eq!(settings_repo.load_calls.load(Ordering::SeqCst), 0);
        assert_eq!(payload["chat_completion_source"], "aws_bedrock");
        assert_eq!(payload["secret_id"], "bedrock-secret-a");
        assert_eq!(payload["aws_bedrock_region"], "us-west-2");
        assert_eq!(payload["aws_bedrock_use_custom_template"], true);
        assert_eq!(
            payload["aws_bedrock_custom_template"],
            "{\"messages\":{{messages}}}"
        );
        assert_eq!(payload["aws_bedrock_custom_response_path"], "output.text");
        assert_eq!(payload["aws_bedrock_custom_stream_path"], "delta.text");
        assert_eq!(payload["model"], "us.amazon.nova-pro-v1:0");

        // None of global Provider B's custom URL / format / proxy / other source_specific fields may leak.
        for leaked_global_key in [
            "custom_url",
            "custom_api_format",
            "reverse_proxy",
            "proxy_password",
            "siliconflow_endpoint",
            "workers_ai_account_id",
            "opencode_endpoint",
            "opencode_api_format",
        ] {
            assert!(
                payload.get(leaked_global_key).is_none(),
                "global Provider B field `{leaked_global_key}` leaked into Bedrock Connection A payload"
            );
        }
    }

    #[tokio::test]
    async fn complete_with_routing_override_dispatches_to_connection_a_endpoint_and_secret() {
        let settings_repo = CountingSettingsRepo::from_json(global_provider_b_settings());
        let settings_dyn: Arc<dyn SettingsRepository> = settings_repo.clone();
        let chat_repo = Arc::new(RecordingChatRepo::default());
        let secret_repo: Arc<dyn SecretRepository> =
            Arc::new(TestSecretRepository::with_entries(&[
                (SecretKeys::CUSTOM, Some("secret-conn-a"), "sk-conn-a-only"),
                (SecretKeys::CUSTOM, None, "sk-global-b-wrong"),
            ]));
        let chat_service = build_chat_service(chat_repo.clone(), settings_dyn.clone(), secret_repo);

        let routing_override = extract_connection_routing_fields(
            json!({
                "chat_completion_source": "custom",
                "custom_url": "https://conn-a.isolated.example/v1",
                "custom_api_format": "openai_compat",
                "secret_id": "secret-conn-a",
                "custom_include_headers": "{\"X-Isolation\":\"conn-a\"}",
            })
            .as_object()
            .expect("json object"),
        );

        let client = ChatCompletionCompilerLlmClient::new_with_routing_override(
            chat_service,
            settings_dyn,
            "conn-a-model",
            routing_override,
        );

        let response = client
            .complete(CompilerLlmRequest {
                system_prompt: "System".to_string(),
                user_prompt: "Private scene".to_string(),
                followup_messages: Vec::new(),
                max_tokens: 256,
                temperature: 0.0,
                json_mode: true,
            })
            .await
            .expect("complete with routing_override should succeed");

        assert_eq!(response.text, "{\"ok\":true}");
        assert_eq!(settings_repo.load_calls.load(Ordering::SeqCst), 0);

        let calls = chat_repo.recorded.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].source, ChatCompletionSource::Custom);
        assert_eq!(calls[0].base_url, "https://conn-a.isolated.example/v1");
        assert_eq!(calls[0].api_key, "sk-conn-a-only");
        assert_eq!(
            calls[0]
                .additional_headers
                .get("X-Isolation")
                .map(String::as_str),
            Some("conn-a")
        );
        assert_eq!(calls[0].payload["model"], "conn-a-model");
        assert!(calls[0].payload.get("siliconflow_endpoint").is_none());
        assert!(calls[0].payload.get("reverse_proxy").is_none());
    }

    #[tokio::test]
    async fn chat_completion_compiler_llm_client_route_identity_changes_with_route_and_redacts_secrets()
     {
        let settings_repo = CountingSettingsRepo::from_json(json!({
            "oai_settings": {
                "chat_completion_source": "custom",
                "custom_url": "https://user:sk-super-secret-pass@gateway-a.example/v1?api_key=sk-leak-query",
                "custom_api_format": "openai_compat",
                "reverse_proxy": "https://proxyuser:proxypass@proxy-a.example/api?token=secret-tok"
            }
        }));
        let settings_dyn: Arc<dyn SettingsRepository> = settings_repo.clone();
        let chat_repo = Arc::new(RecordingChatRepo::default());
        let secret_repo: Arc<dyn SecretRepository> =
            Arc::new(TestSecretRepository::with_entries(&[]));
        let chat_service = build_chat_service(chat_repo, settings_dyn.clone(), secret_repo);

        let client_a1 = ChatCompletionCompilerLlmClient::new(
            chat_service.clone(),
            settings_dyn.clone(),
            "model-alpha",
            None,
        );
        let client_a2 = ChatCompletionCompilerLlmClient::new(
            chat_service.clone(),
            settings_dyn.clone(),
            "model-alpha",
            None,
        );
        let client_model_b = ChatCompletionCompilerLlmClient::new(
            chat_service.clone(),
            settings_dyn.clone(),
            "model-beta",
            None,
        );
        let route_override = extract_connection_routing_fields(
            json!({
                "chat_completion_source": "custom",
                "custom_url": "https://gateway-b.example/v1",
                "custom_api_format": "openai_compat"
            })
            .as_object()
            .expect("json object"),
        );
        let client_route_b = ChatCompletionCompilerLlmClient::new_with_routing_override(
            chat_service,
            settings_dyn,
            "model-alpha",
            route_override,
        );

        let id_a1 = client_a1.route_identity().await;
        let id_a2 = client_a2.route_identity().await;
        let id_model_b = client_model_b.route_identity().await;
        let id_route_b = client_route_b.route_identity().await;

        assert_eq!(id_a1, id_a2, "same model+route must be deterministic");
        assert_ne!(
            id_a1, id_model_b,
            "switching model must change route identity"
        );
        assert_ne!(
            id_a1, id_route_b,
            "switching gateway route must change route identity"
        );
        for id in [&id_a1, &id_model_b, &id_route_b] {
            assert!(id.starts_with("chat_route:"), "unexpected format: {id}");
            for secret_piece in [
                "sk-super-secret-pass",
                "sk-leak-query",
                "proxypass",
                "secret-tok",
                "gateway-a.example",
                "gateway-b.example",
                "proxy-a.example",
            ] {
                assert!(
                    !id.contains(secret_piece),
                    "route_identity leaked sensitive value `{secret_piece}`: {id}"
                );
            }
        }
    }

    #[test]
    fn extract_compiler_llm_response_preserves_total_prompt_and_optional_cached_tokens() {
        use super::extract_compiler_llm_response_with_cached;
        use crate::services::chat_completion_service::exchange::NormalizedChatCompletionResponse;

        let make_norm = |mut raw: Value| {
            raw.as_object_mut().expect("json object").insert(
                "choices".to_string(),
                json!([{ "message": { "role": "assistant", "content": "{\"ok\":true}" } }]),
            );
            NormalizedChatCompletionResponse::from_value(raw).expect("valid normalized response")
        };

        // 1. OpenAI-compatible `prompt_tokens_details.cached_tokens`:
        // `prompt_tokens` MUST stay 1200 (never `1200 - 900 = 300`).
        let (resp_oai, cached_oai) = extract_compiler_llm_response_with_cached(&make_norm(json!({
            "usage": {
                "prompt_tokens": 1200,
                "completion_tokens": 80,
                "prompt_tokens_details": { "cached_tokens": 900 }
            }
        })));
        assert_eq!(resp_oai.prompt_tokens, 1200);
        assert_eq!(resp_oai.completion_tokens, 80);
        assert_eq!(cached_oai, Some(900));

        // 2. Anthropic `cache_read_input_tokens`: host `extract_usage_view` normalizes total input
        // (`input_tokens + cache_creation + cache_read` = 300 + 700 = 1000) without subtracting cache.
        let (resp_anth, cached_anth) =
            extract_compiler_llm_response_with_cached(&make_norm(json!({
                "usage": {
                    "input_tokens": 300,
                    "cache_read_input_tokens": 700,
                    "output_tokens": 45
                }
            })));
        assert_eq!(resp_anth.prompt_tokens, 1000);
        assert_eq!(resp_anth.completion_tokens, 45);
        assert_eq!(cached_anth, Some(700));

        // 3. Gemini `usageMetadata.cachedContentTokenCount`:
        let (resp_gem, cached_gem) = extract_compiler_llm_response_with_cached(&make_norm(json!({
            "usageMetadata": {
                "promptTokenCount": 1500,
                "candidatesTokenCount": 60,
                "cachedContentTokenCount": 1100
            }
        })));
        assert_eq!(resp_gem.prompt_tokens, 1500);
        assert_eq!(resp_gem.completion_tokens, 60);
        assert_eq!(cached_gem, Some(1100));

        // 4. Omitted cached_tokens -> MUST remain `None`, NEVER conflated with `Some(0)`.
        let (resp_omitted, cached_omitted) =
            extract_compiler_llm_response_with_cached(&make_norm(json!({
                "usage": {
                    "prompt_tokens": 640,
                    "completion_tokens": 32
                }
            })));
        assert_eq!(resp_omitted.prompt_tokens, 640);
        assert_eq!(resp_omitted.completion_tokens, 32);
        assert_eq!(cached_omitted, None);

        // 5. Explicit zero `cached_tokens: 0` -> MUST stay `Some(0)`, distinct from `None`.
        let (resp_zero, cached_zero) =
            extract_compiler_llm_response_with_cached(&make_norm(json!({
                "usage": {
                    "prompt_tokens": 640,
                    "completion_tokens": 32,
                    "prompt_tokens_details": { "cached_tokens": 0 }
                }
            })));
        assert_eq!(resp_zero.prompt_tokens, 640);
        assert_eq!(cached_zero, Some(0));
    }

    #[test]
    fn chat_completion_compiler_llm_client_usage_diagnostics_distinguish_missing_from_zero() {
        let settings_repo = CountingSettingsRepo::from_json(json!({
            "oai_settings": {
                "chat_completion_source": "custom",
                "custom_url": "https://gateway.example/v1",
                "custom_api_format": "openai_compat"
            }
        }));
        let settings_dyn: Arc<dyn SettingsRepository> = settings_repo;
        let chat_repo = Arc::new(RecordingChatRepo::default());
        let secret_repo: Arc<dyn SecretRepository> =
            Arc::new(TestSecretRepository::with_entries(&[]));
        let chat_service = build_chat_service(chat_repo, settings_dyn.clone(), secret_repo);
        let client =
            ChatCompletionCompilerLlmClient::new(chat_service, settings_dyn, "model-diag", None);

        // Call 1 omits cached_tokens -> total_cached_tokens stays None, diagnostic prints `none`.
        client.record_usage_stats(
            &super::CompilerLlmResponse {
                text: "{}".to_string(),
                prompt_tokens: 1000,
                completion_tokens: 50,
            },
            None,
        );
        let snap1 = client.cache_usage_snapshot();
        assert_eq!(snap1.calls_completed, 1);
        assert_eq!(snap1.total_prompt_tokens, 1000);
        assert_eq!(snap1.total_completion_tokens, 50);
        assert_eq!(snap1.total_cached_tokens, None);
        assert_eq!(snap1.last_cached_tokens, None);
        assert_eq!(snap1.calls_with_cached_tokens, 0);
        assert!(
            client
                .format_safe_usage_diagnostic()
                .contains("cached_tokens=none cached_reported_calls=0")
        );

        // Call 2 explicitly reports cached_tokens = 0 -> Some(0), distinct from None.
        client.record_usage_stats(
            &super::CompilerLlmResponse {
                text: "{}".to_string(),
                prompt_tokens: 1000,
                completion_tokens: 40,
            },
            Some(0),
        );
        let snap2 = client.cache_usage_snapshot();
        assert_eq!(snap2.total_prompt_tokens, 2000);
        assert_eq!(snap2.total_cached_tokens, Some(0));
        assert_eq!(snap2.last_cached_tokens, Some(0));
        assert_eq!(snap2.calls_with_cached_tokens, 1);
        assert!(
            client
                .format_safe_usage_diagnostic()
                .contains("cached_tokens=0 cached_reported_calls=1")
        );

        // Call 3 reports cached_tokens = 750 -> total prompt stays 3000 (not decremented!).
        client.record_usage_stats(
            &super::CompilerLlmResponse {
                text: "{}".to_string(),
                prompt_tokens: 1000,
                completion_tokens: 30,
            },
            Some(750),
        );
        let snap3 = client.cache_usage_snapshot();
        assert_eq!(snap3.calls_completed, 3);
        assert_eq!(snap3.total_prompt_tokens, 3000);
        assert_eq!(snap3.total_completion_tokens, 120);
        assert_eq!(snap3.total_cached_tokens, Some(750));
        assert_eq!(snap3.last_cached_tokens, Some(750));
        assert_eq!(snap3.calls_with_cached_tokens, 2);
        assert!(client.format_safe_usage_diagnostic().contains(
            "prompt_tokens=3000 completion_tokens=120 cached_tokens=750 cached_reported_calls=2"
        ));
    }
}
