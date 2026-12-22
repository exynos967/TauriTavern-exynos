//! Provider-specific prompt-cache wire rules kept at the HTTP wire-codec boundary so
//! `tt-application` stays free of Vertex AI header names and NanoGPT payload shapes.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use tt_domain::errors::DomainError;
use tt_domain::models::claude_model::{
    parse_vertex_ai_claude_endpoint_model, supports_one_hour_prompt_cache,
};
use tt_ports::repositories::chat_completion_repository::{
    ChatCompletionApiConfig, ChatCompletionSource,
};

const VERTEXAI_PROMPT_CACHE_SESSION_HEADER: &str = "X-Vertex-Ai-Session-Id";

pub(crate) fn validate_prompt_cache_ttl(
    source: ChatCompletionSource,
    endpoint_path: &str,
    ttl: &str,
) -> Result<(), DomainError> {
    if source != ChatCompletionSource::VertexAi || ttl != "1h" {
        return Ok(());
    }

    let Some(model) = parse_vertex_ai_claude_endpoint_model(endpoint_path) else {
        return Ok(());
    };

    if !supports_one_hour_prompt_cache(model) {
        return Err(DomainError::InvalidData(format!(
            "Google Vertex AI Claude model {model} does not support 1h prompt cache TTL; use 5m or disable prompt caching."
        )));
    }

    Ok(())
}

pub(crate) fn decorate_prompt_cache_wire_headers(
    source: ChatCompletionSource,
    cache_scope_key: &str,
    config: &mut ChatCompletionApiConfig,
) {
    if source != ChatCompletionSource::VertexAi {
        return;
    }

    if !is_vertexai_global_location_base_url(&config.base_url)
        || has_configured_header(config, VERTEXAI_PROMPT_CACHE_SESSION_HEADER)
    {
        return;
    }

    let digest_input = format!("{}|{}", config.base_url.trim(), cache_scope_key);
    let digest = Sha256::digest(digest_input.as_bytes());
    let session_id = format!("tt-pc-{}", &hex_lower(&digest)[..32]);
    config
        .extra_headers
        .insert(VERTEXAI_PROMPT_CACHE_SESSION_HEADER.to_string(), session_id);
}

pub(crate) fn apply_stateless_prompt_cache(
    source: ChatCompletionSource,
    ttl: &str,
    upstream_payload: &mut Value,
) -> bool {
    if source != ChatCompletionSource::NanoGpt {
        return false;
    }

    let is_claude = upstream_payload
        .as_object()
        .and_then(|object| object.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(is_nanogpt_claude_model_name);
    if !is_claude {
        return false;
    }

    let Some(object) = upstream_payload.as_object_mut() else {
        return false;
    };

    object.insert(
        "cache_control".to_string(),
        json!({
            "enabled": true,
            "ttl": ttl,
        }),
    );

    true
}

fn is_vertexai_global_location_base_url(base_url: &str) -> bool {
    base_url
        .trim()
        .to_ascii_lowercase()
        .contains("/locations/global")
}

fn has_configured_header(config: &ChatCompletionApiConfig, header_name: &str) -> bool {
    config
        .extra_headers
        .keys()
        .chain(config.additional_headers.keys())
        .any(|key| key.eq_ignore_ascii_case(header_name))
}

fn is_nanogpt_claude_model_name(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("claude-")
        || model.starts_with("claude_")
        || model.contains("/claude-")
        || model.contains("/claude_")
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tt_ports::repositories::chat_completion_repository::{
        AnthropicBetaHeaderMode, ChatCompletionApiConfig, ChatCompletionSource,
        ChatCompletionWireCodec,
    };

    use crate::payload::ProviderWirePayloadBuilder;

    fn sample_config(base_url: &str) -> ChatCompletionApiConfig {
        ChatCompletionApiConfig {
            base_url: base_url.to_string(),
            user_configured_endpoint: false,
            api_key: String::new(),
            authorization_header: None,
            vertexai_service_account_json: None,
            extra_headers: Default::default(),
            additional_headers: Default::default(),
            anthropic_beta_header_mode: AnthropicBetaHeaderMode::None,
            aws_bedrock_custom_response_path: None,
            aws_bedrock_custom_stream_path: None,
            provenance: None,
            fetch_rewrite: None,
        }
    }

    #[test]
    fn nanogpt_claude_cache_control_is_inserted_for_claude_models() {
        let codec = ProviderWirePayloadBuilder::new();
        let mut payload = json!({
            "model": "anthropic/claude-3-5-sonnet-latest",
            "messages": [{"role": "user", "content": "hello"}]
        });

        assert!(codec.apply_stateless_prompt_cache(
            ChatCompletionSource::NanoGpt,
            "5m",
            &mut payload
        ));

        assert_eq!(
            payload
                .get("cache_control")
                .and_then(Value::as_object)
                .and_then(|cache_control| cache_control.get("enabled"))
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            payload
                .get("cache_control")
                .and_then(Value::as_object)
                .and_then(|cache_control| cache_control.get("ttl"))
                .and_then(Value::as_str),
            Some("5m")
        );

        let mut non_claude = json!({
            "model": "openai/gpt-4o",
            "messages": [{"role": "user", "content": "hello"}]
        });
        assert!(!codec.apply_stateless_prompt_cache(
            ChatCompletionSource::NanoGpt,
            "5m",
            &mut non_claude,
        ));
        assert!(non_claude.get("cache_control").is_none());
    }

    #[test]
    fn vertexai_claude_rejects_one_hour_cache_for_old_models() {
        let codec = ProviderWirePayloadBuilder::new();
        let error = codec
            .validate_prompt_cache_ttl(
                ChatCompletionSource::VertexAi,
                "/publishers/anthropic/models/claude-3-7-sonnet@20250219:rawPredict",
                "1h",
            )
            .expect_err("old model should reject 1h ttl");

        assert!(error.to_string().contains("does not support 1h"));
        codec
            .validate_prompt_cache_ttl(
                ChatCompletionSource::VertexAi,
                "/publishers/anthropic/models/claude-sonnet-4-5@20250929:streamRawPredict",
                "1h",
            )
            .expect("modern model should allow 1h ttl");
        codec
            .validate_prompt_cache_ttl(
                ChatCompletionSource::VertexAi,
                "/publishers/anthropic/models/claude-3-7-sonnet@20250219:rawPredict",
                "5m",
            )
            .expect("5m ttl should always be allowed");
    }

    #[test]
    fn vertexai_global_prompt_cache_adds_session_header_and_respects_overrides() {
        let codec = ProviderWirePayloadBuilder::new();
        let mut config =
            sample_config("https://aiplatform.googleapis.com/v1/projects/p/locations/global");

        codec.decorate_prompt_cache_wire_headers(
            ChatCompletionSource::VertexAi,
            r#"VertexAiClaude { scope: "scope" }"#,
            &mut config,
        );

        let session_id = config
            .extra_headers
            .get("X-Vertex-Ai-Session-Id")
            .expect("global Vertex AI endpoint should add session header");
        assert!(session_id.starts_with("tt-pc-"));
        assert_eq!(session_id.len(), "tt-pc-".len() + 32);

        let mut regional = sample_config(
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1",
        );
        codec.decorate_prompt_cache_wire_headers(
            ChatCompletionSource::VertexAi,
            "scope",
            &mut regional,
        );
        assert!(regional.extra_headers.is_empty());

        let mut custom_override =
            sample_config("https://aiplatform.googleapis.com/v1/projects/p/locations/global");
        custom_override
            .additional_headers
            .insert("x-vertex-ai-session-id".to_string(), "manual".to_string());
        codec.decorate_prompt_cache_wire_headers(
            ChatCompletionSource::VertexAi,
            "scope",
            &mut custom_override,
        );
        assert!(
            !custom_override
                .extra_headers
                .contains_key("X-Vertex-Ai-Session-Id")
        );
    }
}
