//! Active text completion backend adapters (Ollama, llama.cpp, vLLM, and OpenAI-compatible
//! endpoints). Legacy 2023 backends (Ooba, Aphrodite, TabbyAPI, KoboldCpp, HuggingFace TGI,
//! InfermaticAI, DreamGen) are explicitly rejected with a clear retirement error.

use serde_json::{Map, Value, json};

use tt_domain::models::secret::SecretKeys;
use tt_ports::repositories::text_completion_repository::{
    TextCompletionStreamFormat, TextCompletionType,
};

use super::ollama;
use crate::dto::text_completion_dto::TextCompletionTokensDto;
use crate::errors::ApplicationError;
use crate::services::{client_attribution, openrouter};

/// Request fields the page adds for TauriTavern; backends never receive them.
const HOST_FIELDS: &[&str] = &["type", "api_type", "api_server", "secret_id"];

/// https://platform.openai.com/docs/api-reference/completions
const OPENAI_KEYS: &[&str] = &[
    "model",
    "prompt",
    "stream",
    "temperature",
    "top_p",
    "frequency_penalty",
    "presence_penalty",
    "stop",
    "seed",
    "logit_bias",
    "logprobs",
    "max_tokens",
    "n",
    "best_of",
];
const OPENAI_MAX_STOP_SEQUENCES: usize = 4;

/// Featherless uses the vLLM request format.
const VLLM_KEYS: &[&str] = &[
    "model",
    "prompt",
    "best_of",
    "echo",
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "max_tokens",
    "n",
    "presence_penalty",
    "seed",
    "stop",
    "stream",
    "suffix",
    "temperature",
    "top_p",
    "user",
    "use_beam_search",
    "top_k",
    "min_p",
    "repetition_penalty",
    "length_penalty",
    "early_stopping",
    "stop_token_ids",
    "ignore_eos",
    "min_tokens",
    "skip_special_tokens",
    "spaces_between_special_tokens",
    "truncate_prompt_tokens",
    "include_stop_str_in_output",
    "response_format",
    "guided_json",
    "guided_regex",
    "guided_choice",
    "guided_grammar",
    "guided_decoding_backend",
    "guided_whitespace_pattern",
];

/// https://docs.together.ai/reference/completions
const TOGETHERAI_KEYS: &[&str] = &[
    "model",
    "prompt",
    "max_tokens",
    "stop",
    "temperature",
    "top_p",
    "top_k",
    "repetition_penalty",
    "min_p",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "seed",
    "logprobs",
    "n",
    "stream",
];

const OPENROUTER_KEYS: &[&str] = &[
    "model",
    "prompt",
    "stream",
    "max_tokens",
    "temperature",
    "top_k",
    "top_p",
    "top_a",
    "min_p",
    "presence_penalty",
    "frequency_penalty",
    "repetition_penalty",
    "seed",
    "logit_bias",
    "stop",
    "include_reasoning",
];

pub(super) fn ensure_supported(api_type: TextCompletionType) -> Result<(), ApplicationError> {
    match api_type {
        TextCompletionType::Ollama
        | TextCompletionType::LlamaCpp
        | TextCompletionType::Vllm
        | TextCompletionType::Generic
        | TextCompletionType::Featherless
        | TextCompletionType::OpenRouter
        | TextCompletionType::TogetherAi => Ok(()),
        TextCompletionType::Ooba
        | TextCompletionType::Aphrodite
        | TextCompletionType::Tabby
        | TextCompletionType::KoboldCpp
        | TextCompletionType::HuggingFace
        | TextCompletionType::InfermaticAi
        | TextCompletionType::DreamGen => Err(ApplicationError::ValidationError(format!(
            "Legacy text completion backend `{}` has been retired; use Ollama, llama.cpp, vLLM, or OpenAI-compatible endpoints.",
            api_type.display_name()
        ))),
    }
}

pub(super) fn built_in_base_url(api_type: TextCompletionType) -> Option<&'static str> {
    match api_type {
        TextCompletionType::Featherless => Some("https://api.featherless.ai"),
        TextCompletionType::OpenRouter => Some("https://openrouter.ai/api"),
        TextCompletionType::TogetherAi => Some("https://api.together.ai"),
        _ => None,
    }
}

pub(super) fn models_path(api_type: TextCompletionType) -> &'static str {
    match api_type {
        TextCompletionType::Ollama => "/api/tags",
        // Without `all`, Featherless lists only the trending or pinned models.
        TextCompletionType::Featherless => "/v1/models?all=true",
        TextCompletionType::OpenRouter => "/v1/models?endpoints=/api/v1/completions",
        _ => "/v1/models",
    }
}

pub(super) fn generate_path(api_type: TextCompletionType) -> &'static str {
    match api_type {
        TextCompletionType::LlamaCpp => "/completion",
        TextCompletionType::Ollama => "/api/generate",
        _ => "/v1/completions",
    }
}

pub(super) fn stream_format(api_type: TextCompletionType) -> TextCompletionStreamFormat {
    match api_type {
        TextCompletionType::Ollama => TextCompletionStreamFormat::OllamaNdjson,
        _ => TextCompletionStreamFormat::Sse,
    }
}

pub(super) fn secret_key(api_type: TextCompletionType) -> Option<&'static str> {
    match api_type {
        TextCompletionType::Vllm => Some(SecretKeys::VLLM),
        TextCompletionType::LlamaCpp => Some(SecretKeys::LLAMACPP),
        TextCompletionType::Generic => Some(SecretKeys::GENERIC),
        TextCompletionType::Featherless => Some(SecretKeys::FEATHERLESS),
        TextCompletionType::OpenRouter => Some(SecretKeys::OPENROUTER),
        TextCompletionType::TogetherAi => Some(SecretKeys::TOGETHERAI),
        _ => None,
    }
}

pub(super) fn headers(
    api_type: TextCompletionType,
    api_key: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = match api_type {
        TextCompletionType::OpenRouter => openrouter::attribution_headers().into_iter().collect(),
        TextCompletionType::Featherless => client_attribution::headers()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .into(),
        _ => Vec::new(),
    };
    if api_type != TextCompletionType::Ollama
        && let Some(api_key) = api_key
    {
        headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
    }
    headers
}

pub(super) fn without_host_fields(mut payload: Map<String, Value>) -> Map<String, Value> {
    for field in HOST_FIELDS {
        payload.remove(*field);
    }
    payload
}

pub(super) fn generate_body(
    api_type: TextCompletionType,
    payload: Map<String, Value>,
) -> Result<Value, ApplicationError> {
    let mut payload = without_host_fields(payload);
    match api_type {
        TextCompletionType::Generic => {
            payload.retain(|key, _| OPENAI_KEYS.contains(&key.as_str()));
            if let Some(Value::Array(stop)) = payload.get_mut("stop") {
                stop.truncate(OPENAI_MAX_STOP_SEQUENCES);
            }
        }
        TextCompletionType::Vllm | TextCompletionType::Featherless => {
            payload.retain(|key, _| VLLM_KEYS.contains(&key.as_str()));
        }
        TextCompletionType::TogetherAi => {
            payload.retain(|key, _| TOGETHERAI_KEYS.contains(&key.as_str()));
        }
        TextCompletionType::OpenRouter => {
            let provider = openrouter::provider_preferences(&payload);
            payload.retain(|key, _| OPENROUTER_KEYS.contains(&key.as_str()));
            if let Some(provider) = provider {
                payload.insert("provider".to_string(), provider);
            }
        }
        TextCompletionType::Ollama => return ollama::generate_body(payload),
        _ => {}
    }

    Ok(Value::Object(payload))
}

/// The model list in the OpenAI shape: the `data` array of `{ id, … }` objects.
pub(super) fn models(
    api_type: TextCompletionType,
    response: Value,
) -> Result<Vec<Value>, ApplicationError> {
    match api_type {
        TextCompletionType::Ollama => ollama::models(response),
        TextCompletionType::TogetherAi => match response {
            Value::Array(data) => Ok(data),
            _ => Err(missing_model_list(api_type)),
        },
        _ => match response {
            Value::Object(mut response) => match response.remove("data") {
                Some(Value::Array(data)) => Ok(data),
                _ => Err(missing_model_list(api_type)),
            },
            _ => Err(missing_model_list(api_type)),
        },
    }
}

pub(super) fn encode_request(
    api_type: TextCompletionType,
    text: &str,
    model: Option<&str>,
) -> Option<(&'static str, Value)> {
    let with_model = |mut body: Value| {
        if let Some(model) = model {
            body["model"] = json!(model);
        }
        body
    };
    match api_type {
        TextCompletionType::LlamaCpp => Some(("/tokenize", with_model(json!({ "content": text })))),
        TextCompletionType::Vllm => Some(("/tokenize", with_model(json!({ "prompt": text })))),
        _ => None,
    }
}

/// Servers name the count and the ids differently; the first field present wins.
pub(super) fn encoded_tokens(
    api_type: TextCompletionType,
    response: Value,
) -> Result<TextCompletionTokensDto, ApplicationError> {
    let Value::Object(mut response) = response else {
        return Err(ApplicationError::ValidationError(format!(
            "{} returned no token count",
            api_type.display_name()
        )));
    };
    let mut take_field = |key: &str| response.remove(key).filter(|value| !value.is_null());
    let count = match ["length", "count", "value"]
        .into_iter()
        .find_map(&mut take_field)
    {
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|count| usize::try_from(count).ok())
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "{} returned invalid token count",
                        api_type.display_name()
                    ))
                })?,
        ),
        None => None,
    };
    let tokens = take_field("tokens");
    let counts_tokens = tokens.is_some();
    let ids = match tokens.or_else(|| take_field("ids")) {
        Some(ids) => serde_json::from_value::<Vec<u32>>(ids).map_err(|_| {
            ApplicationError::ValidationError(format!(
                "{} returned invalid token ids",
                api_type.display_name()
            ))
        })?,
        None => Vec::new(),
    };
    let count = match count {
        Some(count) => count,
        None if counts_tokens => ids.len(),
        None => {
            return Err(ApplicationError::ValidationError(format!(
                "{} returned no token count",
                api_type.display_name()
            )));
        }
    };
    Ok(TextCompletionTokensDto { count, ids })
}

pub(super) fn missing_model_list(api_type: TextCompletionType) -> ApplicationError {
    ApplicationError::ValidationError(format!(
        "{} returned no model list",
        api_type.display_name()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_tokens_reads_each_servers_response() {
        let tokens = |response: Value| {
            encoded_tokens(TextCompletionType::LlamaCpp, response)
                .map(|tokens| (tokens.count, tokens.ids))
        };

        assert_eq!(
            tokens(json!({ "tokens": [1, 2, 3], "length": 3 })).unwrap(),
            (3, vec![1, 2, 3])
        );
        assert_eq!(
            tokens(json!({ "count": 2, "max_model_len": 8192, "tokens": [7, 8] })).unwrap(),
            (2, vec![7, 8])
        );
        assert_eq!(
            tokens(json!({ "value": 2, "ids": [4, 5] })).unwrap(),
            (2, vec![4, 5])
        );
        assert_eq!(tokens(json!({ "tokens": [9] })).unwrap(), (1, vec![9]));
        assert_eq!(
            tokens(json!({ "value": 2, "ids": null })).unwrap(),
            (2, Vec::new())
        );

        assert!(tokens(json!({ "count": -1, "tokens": [1, 2] })).is_err());
        assert!(tokens(json!({ "ids": [1] })).is_err());
        assert!(tokens(json!({ "tokens": [{ "id": 1, "piece": "a" }] })).is_err());
    }

    #[test]
    fn legacy_2023_text_completion_backends_are_retired() {
        for legacy in [
            TextCompletionType::Ooba,
            TextCompletionType::Aphrodite,
            TextCompletionType::Tabby,
            TextCompletionType::KoboldCpp,
            TextCompletionType::HuggingFace,
            TextCompletionType::InfermaticAi,
            TextCompletionType::DreamGen,
        ] {
            let err = ensure_supported(legacy).expect_err("legacy backend must be retired");
            assert!(
                err.to_string().contains("has been retired"),
                "{legacy:?}: {err}"
            );
        }

        for modern in [
            TextCompletionType::Ollama,
            TextCompletionType::LlamaCpp,
            TextCompletionType::Vllm,
            TextCompletionType::Generic,
            TextCompletionType::Featherless,
            TextCompletionType::OpenRouter,
            TextCompletionType::TogetherAi,
        ] {
            ensure_supported(modern).expect("modern backend must stay supported");
        }
    }
}
