//! Unified OpenAI-compatible dialect builders.
//!
//! All 10 OpenAI-compatible chat-completion dialects share the core `openai::build`
//! pipeline (or a slimmed subset for MiniMax) and differ only in model capability gates,
//! reasoning parameters, or prompt post-processing.

use serde_json::{Map, Value, json};

use crate::errors::ApplicationError;
use crate::services::openrouter;

use super::super::model_capabilities::{
    VersionedModel, map_low_high_max_reasoning_effort, map_minimax_reasoning_effort,
    map_openrouter_reasoning_effort, map_xai_reasoning_effort, map_zai_reasoning_effort,
};
use super::content_parts::{
    AudioInputFormatSet, AudioRewriteFallbackPolicy, rewrite_audio_url_parts_to_input_audio,
};
use super::openai;
use super::prompt_post_processing::{
    PromptNames, PromptProcessingType, post_process_prompt, prefix_if_missing,
};
use super::shared::{add_assistant_prefix, insert_if_present, message_content_to_text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenAiCompatDialect {
    Chutes,
    ElectronHub,
    Perplexity,
    WorkersAi,
    Moonshot,
    Xai,
    Zai,
    MiniMax,
    NanoGpt,
    OpenRouter,
}

pub(super) fn build(
    dialect: OpenAiCompatDialect,
    payload: Map<String, Value>,
) -> Result<(String, Value), ApplicationError> {
    match dialect {
        OpenAiCompatDialect::Chutes => build_chutes(payload),
        OpenAiCompatDialect::ElectronHub => build_electronhub(payload),
        OpenAiCompatDialect::Perplexity => build_perplexity(payload),
        OpenAiCompatDialect::WorkersAi => build_workers_ai(payload),
        OpenAiCompatDialect::Moonshot => build_moonshot(payload),
        OpenAiCompatDialect::Xai => build_xai(payload),
        OpenAiCompatDialect::Zai => build_zai(payload),
        OpenAiCompatDialect::MiniMax => build_minimax(payload),
        OpenAiCompatDialect::NanoGpt => build_nanogpt(payload),
        OpenAiCompatDialect::OpenRouter => build_openrouter(payload),
    }
}

fn take_non_null(payload: &mut Map<String, Value>, key: &str) -> Option<Value> {
    payload.remove(key).filter(|value| !value.is_null())
}

fn insert_opt(body: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        body.insert(key.to_string(), value);
    }
}

fn bool_flag(payload: &Map<String, Value>, key: &str) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn build_chutes(mut payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let min_p = take_non_null(&mut payload, "min_p");
    let repetition_penalty = take_non_null(&mut payload, "repetition_penalty");

    let (endpoint, mut body) = openai::build(payload)?;
    if let Some(object) = body.as_object_mut() {
        insert_opt(object, "min_p", min_p);
        insert_opt(object, "repetition_penalty", repetition_penalty);
    }
    Ok((endpoint, body))
}

fn build_electronhub(payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let web_search = bool_flag(&payload, "enable_web_search");
    let (endpoint, mut body) = openai::build(payload)?;
    if web_search && let Some(object) = body.as_object_mut() {
        object.insert("web_search".to_string(), Value::Bool(true));
    }
    Ok((endpoint, body))
}

/// Perplexity takes alternating user and assistant turns after the system prompt, and a bare JSON schema.
fn build_perplexity(mut payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let names = PromptNames::from_payload(&payload);
    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        *messages = post_process_prompt(
            std::mem::take(messages),
            PromptProcessingType::Strict,
            &names,
        );
    }

    let schema = payload
        .remove("json_schema")
        .and_then(|mut json_schema| json_schema.get_mut("value").map(Value::take))
        .filter(|schema| !schema.is_null());

    let (endpoint, mut body) = openai::build(payload)?;
    if let Some(schema) = schema
        && let Some(object) = body.as_object_mut()
    {
        object.insert(
            "response_format".to_string(),
            json!({ "type": "json_schema", "json_schema": { "schema": schema } }),
        );
    }
    Ok((endpoint, body))
}

fn build_workers_ai(mut payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let repetition_penalty = take_non_null(&mut payload, "repetition_penalty");
    let schema_value = payload
        .get("json_schema")
        .and_then(Value::as_object)
        .and_then(|schema| schema.get("value"))
        .cloned()
        .filter(|value| !value.is_null());

    let (endpoint, mut upstream_payload) = openai::build(payload)?;
    if endpoint != "/chat/completions" {
        return Err(ApplicationError::ValidationError(
            "Cloudflare Workers AI only supports /chat/completions in this build.".to_string(),
        ));
    }

    if let Some(body) = upstream_payload.as_object_mut() {
        insert_opt(body, "repetition_penalty", repetition_penalty);
        if let Some(schema_value) = schema_value {
            body.insert(
                "response_format".to_string(),
                json!({
                    "type": "json_schema",
                    "json_schema": schema_value,
                }),
            );
        }
    }
    Ok((endpoint, upstream_payload))
}

const KIMI_FIXED_SAMPLING_FIELDS: &[&str] = &[
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
];

fn build_moonshot(mut payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let kimi = payload
        .get("model")
        .and_then(Value::as_str)
        .and_then(|model| VersionedModel::parse(model, "kimi-k"));
    let fixed_sampling = kimi.as_ref().is_some_and(|kimi| kimi.version >= (2, 5));
    let k3 = kimi.as_ref().is_some_and(|kimi| kimi.version.0 >= 3);
    let always_thinks = k3
        || kimi
            .as_ref()
            .is_some_and(|kimi| kimi.version == (2, 7) && kimi.is("code"));
    let include_reasoning = bool_flag(&payload, "include_reasoning");
    let reasoning_effort = payload.remove("reasoning_effort");
    let reasoning_effort = if k3 {
        reasoning_effort
            .as_ref()
            .and_then(Value::as_str)
            .map(|value| map_low_high_max_reasoning_effort(value, "Moonshot"))
            .transpose()?
            .flatten()
            .map(|effort| Value::String(effort.to_string()))
    } else {
        reasoning_effort
    };
    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        add_assistant_prefix(messages, "partial");
    }

    let (endpoint, mut upstream_payload) = openai::build(payload)?;
    if endpoint == "/chat/completions"
        && let Some(body) = upstream_payload.as_object_mut()
    {
        if fixed_sampling {
            for field in KIMI_FIXED_SAMPLING_FIELDS {
                body.remove(*field);
            }
        }
        insert_opt(body, "reasoning_effort", reasoning_effort);
        if !always_thinks {
            body.insert(
                "thinking".to_string(),
                json!({ "type": if include_reasoning { "enabled" } else { "disabled" } }),
            );
        }
    }
    Ok((endpoint, upstream_payload))
}

fn build_xai(mut payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let names = PromptNames::from_payload(&payload);
    let reasoning_effort = map_xai_reasoning_effort(
        payload
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )?;

    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        fold_xai_names_into_content(messages, &names);
    }

    let (endpoint, mut upstream_payload) = openai::build(payload)?;
    if let (Some(reasoning_effort), Some(body)) =
        (reasoning_effort, upstream_payload.as_object_mut())
    {
        body.insert(
            "reasoning_effort".to_string(),
            Value::String(reasoning_effort.to_string()),
        );
    }
    Ok((endpoint, upstream_payload))
}

/// xAI rejects `name` values that are not plain identifiers, so character
/// names move into the message content the way the upstream converter does.
fn fold_xai_names_into_content(messages: &mut [Value], names: &PromptNames) {
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        let Some((role, name)) = object
            .get("role")
            .and_then(Value::as_str)
            .zip(object.get("name").and_then(Value::as_str))
            .map(|(role, name)| (role.to_string(), name.to_string()))
        else {
            continue;
        };
        if role == "user" {
            continue;
        }

        let content = message_content_to_text(object.get("content"));
        let prefixed = match (role.as_str(), name.as_str()) {
            ("assistant", _) | ("system", "example_assistant") => {
                Some(prefix_if_missing(&content, &names.char_name, |content| {
                    names.starts_with_group_name(content)
                }))
            }
            ("system", "example_user") => {
                Some(prefix_if_missing(&content, &names.user_name, |_| false))
            }
            _ => None,
        };

        if let Some(prefixed) = prefixed {
            object.insert("content".to_string(), Value::String(prefixed));
        }
        object.remove("name");
    }
}

fn build_zai(payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let version = payload
        .get("model")
        .and_then(Value::as_str)
        .and_then(|model| VersionedModel::parse(model, "glm-"))
        .map(|glm| glm.version);
    let include_reasoning = bool_flag(&payload, "include_reasoning");
    let reasoning_effort = payload.get("reasoning_effort").and_then(Value::as_str);
    let reasoning_effort = match version {
        Some(version) if version >= (5, 3) => reasoning_effort
            .map(|value| map_low_high_max_reasoning_effort(value, "Z.AI"))
            .transpose()?
            .flatten(),
        Some(version) if version >= (5, 2) => reasoning_effort
            .map(map_zai_reasoning_effort)
            .transpose()?
            .flatten(),
        _ => None,
    };
    let always_thinks = version.is_some_and(|version| version >= (5, 3));

    let (endpoint, mut upstream_payload) = openai::build(payload)?;
    if endpoint == "/chat/completions"
        && let Some(body) = upstream_payload.as_object_mut()
    {
        if !always_thinks {
            body.insert(
                "thinking".to_string(),
                json!({ "type": if include_reasoning { "enabled" } else { "disabled" } }),
            );
        }
        if let Some(reasoning_effort) = reasoning_effort {
            body.insert(
                "reasoning_effort".to_string(),
                Value::String(reasoning_effort.to_string()),
            );
        }
        if body.get("stream").and_then(Value::as_bool) == Some(true)
            && body
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| !tools.is_empty())
        {
            body.insert("tool_stream".to_string(), Value::Bool(true));
        }
    }
    Ok((endpoint, upstream_payload))
}

const MINIMAX_REQUEST_FIELDS: &[&str] = &[
    "messages",
    "model",
    "temperature",
    "stream",
    "top_p",
    "stop",
];

fn build_minimax(mut payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let names = PromptNames::from_payload(&payload);
    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        let taken = std::mem::take(messages);
        payload.insert(
            "messages".to_string(),
            Value::Array(post_process_prompt(
                taken,
                PromptProcessingType::MergeTools,
                &names,
            )),
        );
    }

    let mut request = Map::new();
    for key in MINIMAX_REQUEST_FIELDS {
        insert_if_present(&mut request, &payload, key);
    }
    if let Some(max_tokens) = payload.get("max_tokens").filter(|value| !value.is_null()) {
        request.insert("max_completion_tokens".to_string(), max_tokens.clone());
    }
    if payload
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty())
    {
        insert_if_present(&mut request, &payload, "tools");
        insert_if_present(&mut request, &payload, "tool_choice");
    }

    let always_thinks = payload
        .get("model")
        .and_then(Value::as_str)
        .and_then(|model| VersionedModel::parse(model, "minimax-m"))
        .is_some_and(|minimax| minimax.version == (3, 1) && minimax.is("flash"));
    if !always_thinks && payload.get("include_reasoning").and_then(Value::as_bool) == Some(false) {
        request.insert("thinking".to_string(), json!({ "type": "disabled" }));
    }
    if let Some(reasoning_effort) = payload
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(map_minimax_reasoning_effort)
        .transpose()?
        .flatten()
    {
        request.insert(
            "reasoning_effort".to_string(),
            Value::String(reasoning_effort.to_string()),
        );
    }
    // Thinking never appears in `content`.
    request.insert("reasoning_split".to_string(), Value::Bool(true));

    Ok(("/chat/completions".to_string(), Value::Object(request)))
}

const NANOGPT_ONLINE_SUFFIX: &str = ":online";

fn build_nanogpt(mut payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let min_p = take_non_null(&mut payload, "min_p");
    let top_a = take_non_null(&mut payload, "top_a");
    let repetition_penalty = take_non_null(&mut payload, "repetition_penalty");
    let payg = bool_flag(&payload, "nanogpt_payg_override");
    let web_search = bool_flag(&payload, "enable_web_search");
    let reasoning_effort = payload
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
        .map(map_nanogpt_reasoning_effort)
        .transpose()?;

    let (endpoint, mut upstream_payload) = openai::build(payload)?;
    if endpoint != "/chat/completions" {
        return Err(ApplicationError::ValidationError(
            "NanoGPT only supports /chat/completions in this build.".to_string(),
        ));
    }

    if let Some(body) = upstream_payload.as_object_mut() {
        insert_opt(body, "min_p", min_p);
        insert_opt(body, "top_a", top_a);
        insert_opt(body, "repetition_penalty", repetition_penalty);
        if payg {
            body.insert(
                "billing_mode".to_string(),
                Value::String("paygo".to_string()),
            );
        }
        if web_search
            && let Some(model_value) = body.get_mut("model")
            && let Some(model) = model_value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            && !model.ends_with(NANOGPT_ONLINE_SUFFIX)
        {
            *model_value = Value::String(format!("{model}{NANOGPT_ONLINE_SUFFIX}"));
        }
        if let Some(effort) = reasoning_effort {
            body.insert("reasoning".to_string(), json!({ "effort": effort }));
        }
    }
    Ok((endpoint, upstream_payload))
}

fn map_nanogpt_reasoning_effort(value: &str) -> Result<&'static str, ApplicationError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "min" => Ok("none"),
        "low" => Ok("minimal"),
        "medium" => Ok("low"),
        "high" => Ok("medium"),
        "max" | "xhigh" => Ok("high"),
        other => Err(ApplicationError::ValidationError(format!(
            "Unsupported NanoGPT reasoning_effort: {other}"
        ))),
    }
}

fn build_openrouter(mut payload: Map<String, Value>) -> Result<(String, Value), ApplicationError> {
    let min_p = take_non_null(&mut payload, "min_p");
    let top_a = take_non_null(&mut payload, "top_a");
    let repetition_penalty = take_non_null(&mut payload, "repetition_penalty");
    let include_reasoning = bool_flag(&payload, "include_reasoning");
    let transforms = map_middleout_transforms(payload.get("middleout"));
    let enable_web_search = bool_flag(&payload, "enable_web_search");
    let provider_prefs = openrouter::provider_preferences(&payload);
    let use_fallback = bool_flag(&payload, "use_fallback");
    let reasoning_effort = payload
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(map_openrouter_reasoning_effort)
        .transpose()?
        .flatten();

    let (_, mut upstream_payload) = openai::build(payload)?;
    if let Some(body) = upstream_payload.as_object_mut() {
        rewrite_audio_url_parts_to_input_audio(
            "OpenRouter",
            body.get_mut("messages"),
            AudioInputFormatSet::OpenRouter,
            AudioRewriteFallbackPolicy::Preserve,
        )?;
        insert_opt(body, "min_p", min_p);
        insert_opt(body, "top_a", top_a);
        insert_opt(body, "repetition_penalty", repetition_penalty);
        body.insert(
            "include_reasoning".to_string(),
            Value::Bool(include_reasoning),
        );
        insert_opt(body, "transforms", transforms);
        if enable_web_search {
            body.insert("plugins".to_string(), json!([{ "id": "web" }]));
        }
        insert_opt(body, "provider", provider_prefs);
        if use_fallback {
            body.insert("route".to_string(), Value::String("fallback".to_string()));
        }
        // OpenRouter owns provider-specific reasoning translation behind its router.
        // Normalize only project aliases here, and never apply OpenAI GPT-version
        // gates to routed OpenRouter models.
        body.remove("reasoning_effort");
        if let Some(effort) = reasoning_effort {
            body.insert("reasoning".to_string(), json!({ "effort": effort }));
        }
        move_signatures_into_reasoning_details(body)?;
    }

    Ok(("/chat/completions".to_string(), upstream_payload))
}

// OpenRouter ignores `signature`; it reads `reasoning.encrypted` details.
fn move_signatures_into_reasoning_details(
    body: &mut Map<String, Value>,
) -> Result<(), ApplicationError> {
    let format = reasoning_detail_format(body.get("model").and_then(Value::as_str).unwrap_or(""));
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(());
    };

    for message in messages.iter_mut().filter_map(Value::as_object_mut) {
        let mut signatures = Vec::new();
        if let Some(signature) = take_signature(message) {
            signatures.push((None, signature));
        }
        if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for call in calls.iter_mut().filter_map(Value::as_object_mut) {
                if let Some(signature) = take_signature(call) {
                    let id = call.get("id").and_then(Value::as_str).map(str::to_string);
                    signatures.push((id, signature));
                }
            }
        }
        if signatures.is_empty() {
            continue;
        }

        let details = message.entry("reasoning_details").or_insert(Value::Null);
        if details.is_null() {
            *details = Value::Array(Vec::new());
        }
        let Value::Array(details) = details else {
            return Err(ApplicationError::ValidationError(
                "chat_completion.invalid_reasoning_details: OpenRouter reasoning_details must be an array"
                    .to_string(),
            ));
        };
        for (id, data) in signatures {
            let index = details.len();
            details.push(json!({
                "index": index,
                "id": id.unwrap_or_else(|| format!("signature-{index}")),
                "type": "reasoning.encrypted",
                "data": data,
                "format": format,
            }));
        }
    }
    Ok(())
}

fn take_signature(object: &mut Map<String, Value>) -> Option<String> {
    match object.remove("signature")? {
        Value::String(signature) if !signature.is_empty() => Some(signature),
        _ => None,
    }
}

fn reasoning_detail_format(model: &str) -> &'static str {
    if model.contains("google/gemini") {
        "google-gemini-v1"
    } else if model.contains("anthropic/claude") {
        "anthropic-claude-v1"
    } else if model.contains("openai/gpt") {
        "openai-responses-v1"
    } else if model.contains("x-ai/grok") {
        "xai-responses-v1"
    } else {
        "unknown"
    }
}

fn map_middleout_transforms(value: Option<&Value>) -> Option<Value> {
    let value = value
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_ascii_lowercase)?;

    match value.as_str() {
        "on" => Some(Value::Array(vec![Value::String("middle-out".to_string())])),
        "off" => Some(Value::Array(Vec::new())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::{OpenAiCompatDialect, build};

    fn as_object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("payload must be object")
    }

    #[test]
    fn perplexity_gets_alternating_turns_and_a_bare_schema() {
        let payload = as_object(json!({
            "chat_completion_source": "perplexity",
            "model": "sonar",
            "messages": [
                { "role": "system", "content": "rules" },
                { "role": "assistant", "content": "greeting" },
                { "role": "user", "content": "one" },
                { "role": "user", "content": "two" }
            ],
            "json_schema": {
                "name": "answer",
                "strict": true,
                "value": { "type": "object" }
            }
        }));

        let (endpoint, body) = build(OpenAiCompatDialect::Perplexity, payload).unwrap();
        assert_eq!(endpoint, "/chat/completions");
        let roles = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(roles, ["system", "user", "assistant", "user"]);
        assert_eq!(
            body["response_format"],
            json!({ "type": "json_schema", "json_schema": { "schema": { "type": "object" } } })
        );
        assert_eq!(body.get("json_schema"), None::<&Value>);
    }

    #[test]
    fn workers_ai_uses_cloudflare_json_schema_shape_and_repetition_penalty() {
        let payload = as_object(json!({
            "chat_completion_source": "workers_ai",
            "model": "@cf/meta/llama",
            "messages": [{"role": "user", "content": "hello"}],
            "repetition_penalty": 1.1,
            "json_schema": {
                "name": "ignored",
                "value": {
                    "type": "object",
                    "properties": { "answer": { "type": "string" } }
                }
            }
        }));

        let (endpoint, upstream) = build(OpenAiCompatDialect::WorkersAi, payload).unwrap();
        assert_eq!(endpoint, "/chat/completions");
        assert_eq!(
            upstream.pointer("/response_format/json_schema/type"),
            Some(&Value::String("object".to_string()))
        );
        assert_eq!(
            upstream.get("repetition_penalty").and_then(Value::as_f64),
            Some(1.1)
        );
    }

    #[test]
    fn moonshot_sends_only_the_parameters_each_kimi_model_accepts() {
        for (model, include_reasoning, keeps_sampling, thinking, effort) in [
            ("kimi-k3.1-pro-highspeed", true, false, None, "high"),
            ("kimi-k2.7-code", false, false, None, "medium"),
            ("kimi-k2.6", false, false, Some("disabled"), "medium"),
            ("moonshot-v1-8k", true, true, Some("enabled"), "medium"),
        ] {
            let payload = as_object(json!({
                "model": model,
                "messages": [{"role": "user", "content": "hello"}],
                "include_reasoning": include_reasoning,
                "reasoning_effort": "medium",
                "temperature": 0.42,
                "top_p": 0.88,
                "presence_penalty": 0.2,
                "frequency_penalty": 0.1,
                "n": 2,
                "chat_completion_source": "moonshot"
            }));

            let (endpoint, upstream) = build(OpenAiCompatDialect::Moonshot, payload).unwrap();
            assert_eq!(endpoint, "/chat/completions");
            for field in [
                "temperature",
                "top_p",
                "presence_penalty",
                "frequency_penalty",
            ] {
                assert_eq!(
                    upstream.get(field).is_some(),
                    keeps_sampling,
                    "{model} {field}"
                );
            }
            assert_eq!(upstream["n"], 2, "{model}");
            assert_eq!(
                upstream.pointer("/thinking/type").and_then(Value::as_str),
                thinking,
                "{model}"
            );
            assert_eq!(upstream["reasoning_effort"], effort, "{model}");
        }
    }

    #[test]
    fn moonshot_marks_assistant_prefill_as_partial() {
        let payload = as_object(json!({
            "model": "kimi-k3",
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "prefill"}
            ],
            "chat_completion_source": "moonshot"
        }));

        let (_, upstream) = build(OpenAiCompatDialect::Moonshot, payload).unwrap();
        let partial = upstream["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .and_then(|message| message.get("partial"))
            .and_then(Value::as_bool);
        assert_eq!(partial, Some(true));
    }

    #[test]
    fn xai_folds_names_preserves_multimodal_and_maps_reasoning_effort() {
        let messages = build(
            OpenAiCompatDialect::Xai,
            as_object(json!({
                "model": "grok-4",
                "messages": [
                    {"role": "system", "name": "example_user", "content": "hi"},
                    {"role": "system", "name": "example_assistant", "content": "hello"},
                    {"role": "assistant", "name": "Aqua", "content": "again"},
                    {"role": "user", "name": "Kazuma", "content": "kept"},
                    {"role": "system", "name": "nucleus", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]}
                ],
                "char_name": "Aqua",
                "user_name": "Kazuma",
                "chat_completion_source": "xai"
            })),
        )
        .unwrap()
        .1["messages"]
            .as_array()
            .cloned()
            .unwrap();

        assert_eq!(messages[0]["content"], "Kazuma: hi");
        assert_eq!(messages[1]["content"], "Aqua: hello");
        assert_eq!(messages[2]["content"], "Aqua: again");
        assert_eq!(messages[3]["content"], "kept");
        assert_eq!(messages[3]["name"], "Kazuma");
        assert!(messages[4]["content"].is_array());
        for idx in [0, 1, 2, 4] {
            assert!(messages[idx].get("name").is_none());
        }

        for (requested, expected) in [
            ("min", Some("low")),
            ("low", Some("low")),
            ("medium", Some("medium")),
            ("high", Some("high")),
            ("xhigh", Some("xhigh")),
            ("max", Some("xhigh")),
            ("auto", None),
        ] {
            let (_, upstream) = build(
                OpenAiCompatDialect::Xai,
                as_object(json!({
                    "model": "grok-4.7",
                    "messages": [{"role": "user", "content": "hello"}],
                    "reasoning_effort": requested,
                    "chat_completion_source": "xai"
                })),
            )
            .unwrap();
            assert_eq!(
                upstream.get("reasoning_effort").and_then(Value::as_str),
                expected,
                "effort {requested}"
            );
        }
    }

    #[test]
    fn zai_thinking_controls_and_tool_stream() {
        let (_, upstream) = build(
            OpenAiCompatDialect::Zai,
            as_object(json!({
                "model": "glm-4.6",
                "messages": [{"role": "user", "content": "hello"}],
                "include_reasoning": true,
                "tools": [{"type": "function", "function": {"name": "write_file", "parameters": {"type": "object"}}}],
                "stream": true,
                "chat_completion_source": "zai"
            })),
        )
        .unwrap();
        assert_eq!(
            upstream.pointer("/thinking/type").and_then(Value::as_str),
            Some("enabled")
        );
        assert_eq!(upstream.get("tool_stream"), Some(&Value::Bool(true)));

        for (model, effort, thinking, expected_effort) in [
            ("glm-5.3-flashx-legal", "medium", None, Some("high")),
            ("glm-5.3", "xhigh", None, Some("high")),
            ("glm-5.4", "min", None, Some("low")),
            ("glm-5.2", "xhigh", Some("disabled"), Some("max")),
            ("glm-5.2", "medium", Some("disabled"), Some("medium")),
            ("glm-4.6", "high", Some("disabled"), None),
        ] {
            let (_, upstream) = build(
                OpenAiCompatDialect::Zai,
                as_object(json!({
                    "model": model,
                    "messages": [{"role": "user", "content": "hello"}],
                    "include_reasoning": false,
                    "reasoning_effort": effort,
                    "chat_completion_source": "zai"
                })),
            )
            .unwrap();
            assert_eq!(
                upstream.pointer("/thinking/type").and_then(Value::as_str),
                thinking,
                "{model} {effort}"
            );
            assert_eq!(
                upstream.get("reasoning_effort").and_then(Value::as_str),
                expected_effort,
                "{model} {effort}"
            );
        }
    }

    #[test]
    fn minimax_merges_turns_and_sends_model_thinking_controls() {
        let (endpoint, upstream) = build(
            OpenAiCompatDialect::MiniMax,
            as_object(json!({
                "chat_completion_source": "minimax",
                "model": "MiniMax-M3",
                "messages": [
                    {"role": "user", "content": "one"},
                    {"role": "user", "content": "two"},
                    {"role": "assistant", "content": "three"}
                ],
                "tools": [{"type": "function", "function": {"name": "search", "parameters": {}}}],
                "tool_choice": "auto"
            })),
        )
        .unwrap();
        assert_eq!(endpoint, "/chat/completions");
        assert_eq!(upstream["messages"].as_array().unwrap().len(), 2);
        assert_eq!(upstream["messages"][0]["content"], "one\n\ntwo");
        assert_eq!(upstream["tool_choice"], "auto");

        for (model, thinking) in [
            ("MiniMax-M3", Some("disabled")),
            ("MiniMax-M3.1-Flash", None),
        ] {
            let (_, upstream) = build(
                OpenAiCompatDialect::MiniMax,
                as_object(json!({
                    "chat_completion_source": "minimax",
                    "model": model,
                    "messages": [{"role": "user", "content": "hello"}],
                    "max_tokens": 4096,
                    "include_reasoning": false,
                    "reasoning_effort": "min"
                })),
            )
            .unwrap();
            assert_eq!(
                upstream.pointer("/thinking/type").and_then(Value::as_str),
                thinking,
                "{model}"
            );
            assert_eq!(upstream["reasoning_effort"], "low", "{model}");
            assert_eq!(upstream["reasoning_split"], true, "{model}");
            assert_eq!(upstream["max_completion_tokens"], 4096, "{model}");
            assert!(upstream.get("max_tokens").is_none(), "{model}");
        }
    }

    #[test]
    fn nanogpt_online_suffix_and_reasoning_effort() {
        for model in ["gpt-4o-mini", "gpt-4o-mini:online"] {
            let (endpoint, upstream) = build(
                OpenAiCompatDialect::NanoGpt,
                as_object(json!({
                    "chat_completion_source": "nanogpt",
                    "model": model,
                    "messages": [{"role": "user", "content": "hello"}],
                    "enable_web_search": true,
                    "reasoning_effort": "low"
                })),
            )
            .unwrap();
            assert_eq!(endpoint, "/chat/completions");
            assert_eq!(upstream["model"], "gpt-4o-mini:online");
            assert_eq!(upstream["reasoning"]["effort"], "minimal");
        }
    }

    #[test]
    fn openrouter_provider_fields_and_audio_rewriting() {
        let (endpoint, upstream) = build(
            OpenAiCompatDialect::OpenRouter,
            as_object(json!({
                "chat_completion_source": "openrouter",
                "model": "openai/gpt-4.1-mini",
                "messages": [{"role": "user", "content": "hello"}],
                "include_reasoning": true,
                "reasoning_effort": "high",
                "middleout": "on",
                "enable_web_search": true,
                "provider": ["anthropic", "openai"],
                "allow_fallbacks": false,
                "use_fallback": true,
                "min_p": 0.1,
                "top_a": 0.5,
                "repetition_penalty": 1.2
            })),
        )
        .unwrap();
        assert_eq!(endpoint, "/chat/completions");
        assert_eq!(upstream["include_reasoning"], true);
        assert_eq!(upstream["route"], "fallback");
        assert!(upstream.get("reasoning").is_some());
        assert!(upstream.get("reasoning_effort").is_none());
        assert!(upstream.get("plugins").is_some());
        assert_eq!(upstream["transforms"][0], "middle-out");

        let (_, audio) = build(
            OpenAiCompatDialect::OpenRouter,
            as_object(json!({
                "chat_completion_source": "openrouter",
                "model": "openai/gpt-4o-audio-preview",
                "messages": [{
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "transcribe" },
                        {
                            "type": "audio_url",
                            "audio_url": { "url": "data:audio/mpeg;base64,BBBB" },
                            "cache_control": { "type": "ephemeral" },
                            "provider_magic": true
                        },
                        { "type": "video_url", "video_url": { "url": "data:video/mp4;base64,CCCC" } },
                        { "type": "image_url", "image_url": { "url": "https://example.test/cat.png", "detail": "high" } },
                        { "type": "provider_magic", "payload": { "x": true } },
                        { "type": "audio_url", "audio_url": { "url": "data:audio/webm;base64,AAAA" } },
                        { "type": "audio_url", "audio_url": { "url": "data:audio/mpeg;base64" } },
                        { "type": "audio_url", "audio_url": {} }
                    ]
                }]
            })),
        )
        .unwrap();
        assert_eq!(
            audio.pointer("/messages/0/content/1/type"),
            Some(&json!("input_audio"))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/1/input_audio/format"),
            Some(&json!("mp3"))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/1/input_audio/data"),
            Some(&json!("BBBB"))
        );
        assert!(audio.pointer("/messages/0/content/1/audio_url").is_none());
        assert_eq!(
            audio.pointer("/messages/0/content/1/cache_control/type"),
            Some(&json!("ephemeral"))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/1/provider_magic"),
            Some(&json!(true))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/2/type"),
            Some(&json!("video_url"))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/3/image_url/detail"),
            Some(&json!("high"))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/4/type"),
            Some(&json!("provider_magic"))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/5/type"),
            Some(&json!("audio_url"))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/6/audio_url/url"),
            Some(&json!("data:audio/mpeg;base64"))
        );
        assert_eq!(
            audio.pointer("/messages/0/content/7/audio_url"),
            Some(&json!({}))
        );
    }
}
