//! Unified, data-driven OpenAI-compatible provider payload builder.
//!
//! Driven by [`OpenAiCompatProviderProfile`] from `crate::provider_profile`, eliminating
//! repetitive per-provider match arms while preserving 100% dialect fidelity across
//! OpenAI, OpenRouter, SiliconFlow, Fireworks, Groq, xAI, Moonshot, Z.AI, NanoGPT,
//! ElectronHub, Chutes, Pollinations, Perplexity, Workers AI, and MiniMax.

use serde_json::{Map, Value, json};

use tt_domain::errors::DomainError;
use tt_ports::repositories::chat_completion_repository::ChatCompletionSource;

use crate::provider_profile::{
    JsonSchemaWireStyle, OpenAiCompatProviderProfile, ReasoningEffortPolicy, WebSearchWireStyle,
};

use super::content_parts::{
    AudioInputFormatSet, AudioRewriteFallbackPolicy, rewrite_audio_url_parts_to_input_audio,
};
use super::model_capabilities::{
    VersionedModel, map_low_high_max_reasoning_effort, map_minimax_reasoning_effort,
    map_openrouter_reasoning_effort, map_xai_reasoning_effort, map_zai_reasoning_effort,
};
use super::openai;
use super::prompt_post_processing::{
    PromptNames, PromptProcessingType, post_process_prompt, prefix_if_missing,
};
use super::shared::{add_assistant_prefix, insert_if_present, message_content_to_text};

const KIMI_FIXED_SAMPLING_FIELDS: &[&str] = &[
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
];

const MINIMAX_REQUEST_FIELDS: &[&str] = &[
    "messages",
    "model",
    "temperature",
    "stream",
    "top_p",
    "stop",
];

/// Pre-extracted provider reasoning controls resolved before `openai::build_with_profile`
/// discards provider-specific input keys.
enum ResolvedReasoning {
    None,
    EffortField(Option<Value>),
    ReasoningObject(Option<&'static str>),
    MoonshotKimi {
        fixed_sampling: bool,
        always_thinks: bool,
        include_reasoning: bool,
        effort: Option<Value>,
    },
    ZaiGlm {
        always_thinks: bool,
        include_reasoning: bool,
        effort: Option<&'static str>,
    },
}

pub(super) fn build(
    profile: &'static OpenAiCompatProviderProfile,
    mut payload: Map<String, Value>,
) -> Result<(String, Value), DomainError> {
    if profile.source == ChatCompletionSource::MiniMax {
        return build_minimax(payload);
    }

    // 1. Pre-build prompt shaping driven by profile flags & provider message rules.
    if profile.strict_alternating_turns {
        let names = PromptNames::from_payload(&payload);
        if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
            *messages = post_process_prompt(
                std::mem::take(messages),
                PromptProcessingType::Strict,
                &names,
            );
        }
    }
    if profile.source == ChatCompletionSource::Xai {
        let names = PromptNames::from_payload(&payload);
        if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
            fold_xai_names_into_content(messages, &names);
        }
    }
    if profile.source == ChatCompletionSource::Moonshot
        && let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut)
    {
        add_assistant_prefix(messages, "partial");
    }

    // 2. Capture profile-declared optional parameters before `openai::build_with_profile` strips them.
    let min_p = profile
        .supports_min_p
        .then(|| take_non_null(&mut payload, "min_p"))
        .flatten();
    let top_a = profile
        .supports_top_a
        .then(|| take_non_null(&mut payload, "top_a"))
        .flatten();
    let repetition_penalty = profile
        .supports_repetition_penalty
        .then(|| take_non_null(&mut payload, "repetition_penalty"))
        .flatten();

    let web_search =
        profile.web_search != WebSearchWireStyle::None && bool_flag(&payload, "enable_web_search");
    let custom_schema = extract_custom_schema(profile.json_schema, &mut payload);
    let resolved_reasoning = resolve_reasoning(profile.reasoning_effort, &mut payload)?;

    // Capture the small set of provider-specific controls that cannot be expressed as a flat flag.
    let nanogpt_payg = profile.source == ChatCompletionSource::NanoGpt
        && bool_flag(&payload, "nanogpt_payg_override");
    let openrouter_extras =
        (profile.source == ChatCompletionSource::OpenRouter).then(|| OpenRouterExtras {
            include_reasoning: bool_flag(&payload, "include_reasoning"),
            transforms: map_middleout_transforms(payload.get("middleout")),
            provider_prefs: openrouter_provider_preferences(&payload),
            use_fallback: bool_flag(&payload, "use_fallback"),
        });

    // 3. Run the shared OpenAI wire builder with profile capability flags.
    let (raw_endpoint, mut upstream_payload) =
        openai::build_with_profile(profile, payload, profile.allow_text_completions)?;

    if profile.require_chat_completions_endpoint && raw_endpoint != "/chat/completions" {
        return Err(DomainError::InvalidData(format!(
            "{} only supports /chat/completions in this build.",
            profile.source.display_name()
        )));
    }
    let endpoint = if profile.force_chat_completions_endpoint {
        "/chat/completions".to_string()
    } else {
        raw_endpoint
    };

    // 4. Apply profile-declared post-build wire fields.
    if let Some(body) = upstream_payload.as_object_mut() {
        insert_opt(body, "min_p", min_p);
        insert_opt(body, "top_a", top_a);
        insert_opt(body, "repetition_penalty", repetition_penalty);

        apply_custom_schema(profile.json_schema, custom_schema, body);
        if web_search {
            apply_web_search(profile.web_search, body);
        }
        apply_reasoning(resolved_reasoning, &endpoint, body);

        if nanogpt_payg {
            body.insert(
                "billing_mode".to_string(),
                Value::String("paygo".to_string()),
            );
        }

        if profile.source == ChatCompletionSource::Zai
            && endpoint == "/chat/completions"
            && body.get("stream").and_then(Value::as_bool) == Some(true)
            && body
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| !tools.is_empty())
        {
            body.insert("tool_stream".to_string(), Value::Bool(true));
        }

        if let Some(extras) = openrouter_extras {
            apply_openrouter_extras(body, extras)?;
        }
    }

    Ok((endpoint, upstream_payload))
}

struct OpenRouterExtras {
    include_reasoning: bool,
    transforms: Option<Value>,
    provider_prefs: Option<Value>,
    use_fallback: bool,
}

fn apply_openrouter_extras(
    body: &mut Map<String, Value>,
    extras: OpenRouterExtras,
) -> Result<(), DomainError> {
    rewrite_audio_url_parts_to_input_audio(
        "OpenRouter",
        body.get_mut("messages"),
        AudioInputFormatSet::OpenRouter,
        AudioRewriteFallbackPolicy::Preserve,
    )?;
    body.insert(
        "include_reasoning".to_string(),
        Value::Bool(extras.include_reasoning),
    );
    insert_opt(body, "transforms", extras.transforms);
    insert_opt(body, "provider", extras.provider_prefs);
    if extras.use_fallback {
        body.insert("route".to_string(), Value::String("fallback".to_string()));
    }
    move_signatures_into_reasoning_details(body)
}

fn extract_custom_schema(
    style: JsonSchemaWireStyle,
    payload: &mut Map<String, Value>,
) -> Option<Value> {
    match style {
        JsonSchemaWireStyle::OpenAiStandard => None,
        JsonSchemaWireStyle::PerplexityBareSchema => payload
            .remove("json_schema")
            .and_then(|mut json_schema| json_schema.get_mut("value").map(Value::take))
            .filter(|schema| !schema.is_null()),
        JsonSchemaWireStyle::WorkersAiRawValue => payload
            .get("json_schema")
            .and_then(Value::as_object)
            .and_then(|schema| schema.get("value"))
            .cloned()
            .filter(|value| !value.is_null()),
    }
}

fn apply_custom_schema(
    style: JsonSchemaWireStyle,
    schema: Option<Value>,
    body: &mut Map<String, Value>,
) {
    let Some(schema) = schema else {
        return;
    };
    match style {
        JsonSchemaWireStyle::OpenAiStandard => {}
        JsonSchemaWireStyle::PerplexityBareSchema => {
            body.insert(
                "response_format".to_string(),
                json!({ "type": "json_schema", "json_schema": { "schema": schema } }),
            );
        }
        JsonSchemaWireStyle::WorkersAiRawValue => {
            body.insert(
                "response_format".to_string(),
                json!({ "type": "json_schema", "json_schema": schema }),
            );
        }
    }
}

fn apply_web_search(style: WebSearchWireStyle, body: &mut Map<String, Value>) {
    match style {
        WebSearchWireStyle::None => {}
        WebSearchWireStyle::BooleanField(field) => {
            body.insert(field.to_string(), Value::Bool(true));
        }
        WebSearchWireStyle::OpenRouterWebPlugin => {
            body.insert("plugins".to_string(), json!([{ "id": "web" }]));
        }
        WebSearchWireStyle::ModelSuffix(suffix) => {
            if let Some(model_value) = body.get_mut("model")
                && let Some(model) = model_value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                && !model.ends_with(suffix)
            {
                *model_value = Value::String(format!("{model}{suffix}"));
            }
        }
    }
}

fn resolve_reasoning(
    policy: ReasoningEffortPolicy,
    payload: &mut Map<String, Value>,
) -> Result<ResolvedReasoning, DomainError> {
    match policy {
        ReasoningEffortPolicy::None
        | ReasoningEffortPolicy::Passthrough
        | ReasoningEffortPolicy::PassthroughUnlessAnonymousPollinations
        | ReasoningEffortPolicy::OpenAiNormalized
        | ReasoningEffortPolicy::MiniMax => Ok(ResolvedReasoning::None),
        ReasoningEffortPolicy::Xai => {
            let effort = map_xai_reasoning_effort(
                payload
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )?
            .map(|value| Value::String(value.to_string()));
            Ok(ResolvedReasoning::EffortField(effort))
        }
        ReasoningEffortPolicy::NanoGptObject => {
            let effort = payload
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
                .map(map_nanogpt_reasoning_effort)
                .transpose()?;
            Ok(ResolvedReasoning::ReasoningObject(effort))
        }
        ReasoningEffortPolicy::OpenRouterObject => {
            let effort = payload
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .map(map_openrouter_reasoning_effort)
                .transpose()?
                .flatten();
            Ok(ResolvedReasoning::ReasoningObject(effort))
        }
        ReasoningEffortPolicy::MoonshotKimi => {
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
            let include_reasoning = bool_flag(payload, "include_reasoning");
            let reasoning_effort = payload.remove("reasoning_effort");
            let effort = if k3 {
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
            Ok(ResolvedReasoning::MoonshotKimi {
                fixed_sampling,
                always_thinks,
                include_reasoning,
                effort,
            })
        }
        ReasoningEffortPolicy::ZaiGlm => {
            let version = payload
                .get("model")
                .and_then(Value::as_str)
                .and_then(|model| VersionedModel::parse(model, "glm-"))
                .map(|glm| glm.version);
            let include_reasoning = bool_flag(payload, "include_reasoning");
            let reasoning_effort = payload.get("reasoning_effort").and_then(Value::as_str);
            let effort = match version {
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
            Ok(ResolvedReasoning::ZaiGlm {
                always_thinks,
                include_reasoning,
                effort,
            })
        }
    }
}

fn apply_reasoning(resolved: ResolvedReasoning, endpoint: &str, body: &mut Map<String, Value>) {
    match resolved {
        ResolvedReasoning::None => {}
        ResolvedReasoning::EffortField(effort) => {
            insert_opt(body, "reasoning_effort", effort);
        }
        ResolvedReasoning::ReasoningObject(effort) => {
            body.remove("reasoning_effort");
            if let Some(effort) = effort {
                body.insert("reasoning".to_string(), json!({ "effort": effort }));
            }
        }
        ResolvedReasoning::MoonshotKimi {
            fixed_sampling,
            always_thinks,
            include_reasoning,
            effort,
        } if endpoint == "/chat/completions" => {
            if fixed_sampling {
                for field in KIMI_FIXED_SAMPLING_FIELDS {
                    body.remove(*field);
                }
            }
            insert_opt(body, "reasoning_effort", effort);
            if !always_thinks {
                body.insert(
                    "thinking".to_string(),
                    json!({ "type": if include_reasoning { "enabled" } else { "disabled" } }),
                );
            }
        }
        ResolvedReasoning::ZaiGlm {
            always_thinks,
            include_reasoning,
            effort,
        } if endpoint == "/chat/completions" => {
            if !always_thinks {
                body.insert(
                    "thinking".to_string(),
                    json!({ "type": if include_reasoning { "enabled" } else { "disabled" } }),
                );
            }
            if let Some(effort) = effort {
                body.insert(
                    "reasoning_effort".to_string(),
                    Value::String(effort.to_string()),
                );
            }
        }
        ResolvedReasoning::MoonshotKimi { .. } | ResolvedReasoning::ZaiGlm { .. } => {}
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

fn build_minimax(mut payload: Map<String, Value>) -> Result<(String, Value), DomainError> {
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
        .is_some_and(|minimax| minimax.version >= (3, 1));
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

fn map_nanogpt_reasoning_effort(value: &str) -> Result<&'static str, DomainError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "min" => Ok("none"),
        "low" => Ok("minimal"),
        "medium" => Ok("low"),
        "high" => Ok("medium"),
        "max" | "xhigh" => Ok("high"),
        other => Err(DomainError::InvalidData(format!(
            "Unsupported NanoGPT reasoning_effort: {other}"
        ))),
    }
}

fn openrouter_provider_preferences(payload: &Map<String, Value>) -> Option<Value> {
    let order = payload
        .get("provider")
        .and_then(Value::as_array)
        .filter(|providers| !providers.is_empty())
        .cloned();
    let quantizations = payload
        .get("quantizations")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .cloned();

    if order.is_none() && quantizations.is_none() {
        return None;
    }

    let mut provider = Map::new();
    if let Some(order) = order {
        let allow_fallbacks = payload
            .get("allow_fallbacks")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        provider.insert("allow_fallbacks".to_string(), Value::Bool(allow_fallbacks));
        provider.insert("order".to_string(), Value::Array(order));
    }
    if let Some(quantizations) = quantizations {
        provider.insert("quantizations".to_string(), Value::Array(quantizations));
    }

    Some(Value::Object(provider))
}

// OpenRouter ignores `signature`; it reads `reasoning.encrypted` details.
fn move_signatures_into_reasoning_details(
    body: &mut Map<String, Value>,
) -> Result<(), DomainError> {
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
            return Err(DomainError::InvalidData(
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

    use super::build;
    use crate::provider_profile::openai_compat_provider_profile;
    use tt_ports::repositories::chat_completion_repository::ChatCompletionSource;

    fn as_object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("payload must be object")
    }

    fn build_source(
        source: ChatCompletionSource,
        payload: Map<String, Value>,
    ) -> Result<(String, Value), tt_domain::errors::DomainError> {
        build(
            openai_compat_provider_profile(source).expect("profile must exist"),
            payload,
        )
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

        let (endpoint, body) = build_source(ChatCompletionSource::Perplexity, payload).unwrap();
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

        let (endpoint, upstream) = build_source(ChatCompletionSource::WorkersAi, payload).unwrap();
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
    fn chutes_and_electronhub_apply_declared_profile_fields() {
        let (_, chutes) = build_source(
            ChatCompletionSource::Chutes,
            as_object(json!({
                "chat_completion_source": "chutes",
                "model": "deepseek-v3",
                "messages": [{"role": "user", "content": "hi"}],
                "min_p": 0.05,
                "repetition_penalty": 1.15,
                "reasoning_effort": "high"
            })),
        )
        .unwrap();
        assert_eq!(chutes["min_p"], 0.05);
        assert_eq!(chutes["repetition_penalty"], 1.15);
        assert_eq!(chutes["reasoning_effort"], "high");

        let (_, electronhub) = build_source(
            ChatCompletionSource::ElectronHub,
            as_object(json!({
                "chat_completion_source": "electronhub",
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "hi"}],
                "enable_web_search": true,
                "reasoning_effort": "medium"
            })),
        )
        .unwrap();
        assert_eq!(electronhub["web_search"], true);
        assert_eq!(electronhub["reasoning_effort"], "medium");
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

            let (endpoint, upstream) =
                build_source(ChatCompletionSource::Moonshot, payload).unwrap();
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

        let (_, upstream) = build_source(ChatCompletionSource::Moonshot, payload).unwrap();
        let partial = upstream["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .and_then(|message| message.get("partial"))
            .and_then(Value::as_bool);
        assert_eq!(partial, Some(true));
    }

    #[test]
    fn xai_folds_names_preserves_multimodal_and_maps_reasoning_effort() {
        let messages = build_source(
            ChatCompletionSource::Xai,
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
            let (_, upstream) = build_source(
                ChatCompletionSource::Xai,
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
        let (_, upstream) = build_source(
            ChatCompletionSource::Zai,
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
            let (_, upstream) = build_source(
                ChatCompletionSource::Zai,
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
        let (endpoint, upstream) = build_source(
            ChatCompletionSource::MiniMax,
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
            ("MiniMax-M3.1", None),
            ("MiniMax-M3.1-Flash", None),
            ("MiniMax-M4", None),
            ("MiniMax-M4-Highspeed", None),
        ] {
            let (_, upstream) = build_source(
                ChatCompletionSource::MiniMax,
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
    fn minimax_always_thinking_models_omit_thinking_toggle_and_validate_reasoning_effort() {
        for model in ["MiniMax-M4", "MiniMax-M4-Highspeed", "MiniMax-M3.1"] {
            for include_reasoning in [Some(true), Some(false), None] {
                let mut payload = as_object(json!({
                    "chat_completion_source": "minimax",
                    "model": model,
                    "messages": [{"role": "user", "content": "hello"}],
                }));
                if let Some(flag) = include_reasoning {
                    payload.insert("include_reasoning".to_string(), Value::Bool(flag));
                }
                let (_, upstream) = build_source(ChatCompletionSource::MiniMax, payload).unwrap();
                assert!(
                    upstream.get("thinking").is_none(),
                    "{model} include_reasoning={include_reasoning:?} should omit thinking"
                );
                assert_eq!(upstream["reasoning_split"], true, "{model}");
            }
        }

        // Non-always-thinking MiniMax-M3 omits thinking when include_reasoning is true or omitted,
        // and disables it only when include_reasoning is explicitly false.
        for (include_reasoning, expected) in [
            (Some(true), None),
            (None, None),
            (Some(false), Some("disabled")),
        ] {
            let mut payload = as_object(json!({
                "chat_completion_source": "minimax",
                "model": "MiniMax-M3",
                "messages": [{"role": "user", "content": "hello"}],
            }));
            if let Some(flag) = include_reasoning {
                payload.insert("include_reasoning".to_string(), Value::Bool(flag));
            }
            let (_, upstream) = build_source(ChatCompletionSource::MiniMax, payload).unwrap();
            assert_eq!(
                upstream.pointer("/thinking/type").and_then(Value::as_str),
                expected,
                "MiniMax-M3 include_reasoning={include_reasoning:?}"
            );
        }

        for (requested, expected) in [
            ("", None),
            ("auto", None),
            ("min", Some("low")),
            ("minimal", Some("low")),
            ("low", Some("low")),
            ("medium", Some("medium")),
            ("high", Some("high")),
            ("xhigh", Some("xhigh")),
            ("max", Some("max")),
        ] {
            assert_eq!(
                super::map_minimax_reasoning_effort(requested).expect("valid minimax effort"),
                expected,
                "map_minimax_reasoning_effort({requested:?})"
            );
            let (_, upstream) = build_source(
                ChatCompletionSource::MiniMax,
                as_object(json!({
                    "chat_completion_source": "minimax",
                    "model": "MiniMax-M4",
                    "messages": [{"role": "user", "content": "hello"}],
                    "reasoning_effort": requested,
                })),
            )
            .unwrap();
            assert_eq!(
                upstream.get("reasoning_effort").and_then(Value::as_str),
                expected,
                "MiniMax-M4 reasoning_effort={requested:?}"
            );
        }

        let direct_err = super::map_minimax_reasoning_effort("none")
            .expect_err("MiniMax must reject none reasoning_effort");
        assert!(
            direct_err
                .to_string()
                .contains("Unsupported MiniMax reasoning_effort: none")
        );

        let build_err = build_source(
            ChatCompletionSource::MiniMax,
            as_object(json!({
                "chat_completion_source": "minimax",
                "model": "MiniMax-M4",
                "messages": [{"role": "user", "content": "hello"}],
                "reasoning_effort": "none",
            })),
        )
        .expect_err("MiniMax build must reject none reasoning_effort");
        assert!(
            build_err
                .to_string()
                .contains("Unsupported MiniMax reasoning_effort: none")
        );
    }

    #[test]
    fn nanogpt_online_suffix_and_reasoning_effort() {
        for model in ["gpt-4o-mini", "gpt-4o-mini:online"] {
            let (endpoint, upstream) = build_source(
                ChatCompletionSource::NanoGpt,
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
        let (endpoint, upstream) = build_source(
            ChatCompletionSource::OpenRouter,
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

        let (_, audio) = build_source(
            ChatCompletionSource::OpenRouter,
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
