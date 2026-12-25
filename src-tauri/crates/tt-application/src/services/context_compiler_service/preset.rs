use serde_json::{Map, Value};

use crate::errors::ApplicationError;
use crate::services::agent_profile_service::ensure_profile_model_configured;
use crate::services::chat_completion_service::STABLE_CHAT_ID_FIELD;
use tt_domain::models::agent::profile::{
    AgentModelBindingMode, AgentPresetBindingMode, AgentPresetRef, ResolvedAgentProfile,
};
use tt_domain::models::preset::{PresetDocument, PresetType};

use super::ContextCompilerService;
use super::types::{
    CompileChatContextInput, ContextLimits, DEFAULT_CONTEXT_LIMIT, DEFAULT_RESPONSE_TOKENS,
    DEFAULT_TOKENIZER_MODEL,
};

impl ContextCompilerService {
    pub(super) async fn prepare_chat_generation_parameters(
        &self,
        preset_doc: &PresetDocument,
        request: &CompileChatContextInput,
    ) -> Result<Map<String, Value>, ApplicationError> {
        let mut generation_parameters = preset_doc.generation_parameters_map();
        generation_parameters.insert(
            STABLE_CHAT_ID_FIELD.to_string(),
            Value::String(request.stable_chat_id.clone()),
        );

        if let Some(conn_ref) = request
            .connection_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let model_id = resolve_connection_model_id(
                request.model_id.as_deref(),
                &generation_parameters,
            )
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.connection_model_id_required: connectionRef `{conn_ref}` requires a non-empty modelId (or a preset model field)"
                ))
            })?;
            self.llm_connection_service
                .apply_connection_to_payload(conn_ref, &model_id, &mut generation_parameters)
                .await?;
        } else if let Some(model_id) = request
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            generation_parameters.insert("model".to_string(), Value::String(model_id.to_string()));
        }
        if !generation_parameters.contains_key("chat_completion_source") {
            generation_parameters.insert(
                "chat_completion_source".to_string(),
                Value::String("openai".to_string()),
            );
        }
        Ok(generation_parameters)
    }

    pub(super) async fn load_preset_document(
        &self,
        preset_name: Option<&str>,
        inline_preset: Option<&Value>,
    ) -> Result<(String, PresetDocument), ApplicationError> {
        if let Some(inline) = inline_preset {
            let doc = PresetDocument::from_value(inline)?;
            let name = if doc.name.is_empty() {
                preset_name.unwrap_or("Default").to_string()
            } else {
                doc.name.clone()
            };
            return Ok((name, doc));
        }

        if let Some(name) = preset_name.map(str::trim).filter(|s| !s.is_empty()) {
            return self
                .load_named_openai_preset(name, name.eq_ignore_ascii_case("Default"))
                .await;
        }

        // Resolve user's active OpenAI preset from user settings; only explicit NotFound / unset
        // falls back to built-in Default. Storage, settings-schema, missing custom preset, and
        // preset-parse errors propagate fail-fast with exact locator context.
        let stored = match self.settings_repository.load_shared_user_settings().await {
            Ok(stored) => stored,
            Err(tt_domain::errors::DomainError::NotFound(_)) => {
                return Ok(("Default".to_string(), PresetDocument::default()));
            }
            Err(err) => {
                return Err(ApplicationError::InternalError(format!(
                    "context_compiler.settings_load_failed: failed to load user settings for active OpenAI preset: {err}"
                )));
            }
        };
        let active_name = stored
            .settings
            .get::<String>(&["oai_settings", "preset_settings_openai"])
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_active_preset_setting: invalid `oai_settings.preset_settings_openai`: {err}"
                ))
            })?;
        let Some(active_name) = active_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(("Default".to_string(), PresetDocument::default()));
        };
        self.load_named_openai_preset(active_name, active_name.eq_ignore_ascii_case("Default"))
            .await
    }

    async fn load_named_openai_preset(
        &self,
        name: &str,
        allow_builtin_default_fallback: bool,
    ) -> Result<(String, PresetDocument), ApplicationError> {
        let preset_type = PresetType::OpenAI;
        let loaded = match self
            .preset_repository
            .get_preset(name, &preset_type)
            .await
            .map_err(|err| {
                ApplicationError::InternalError(format!(
                    "context_compiler.preset_load_failed: failed to read preset `{name}` for apiId `openai`: {err}"
                ))
            })? {
            Some(doc) => Some(doc),
            None => self
                .preset_repository
                .get_default_preset(name, &preset_type)
                .await
                .map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "context_compiler.default_preset_load_failed: failed to read default preset `{name}` for apiId `openai`: {err}"
                    ))
                })?,
        };
        let Some(json_doc) = loaded else {
            if allow_builtin_default_fallback {
                return Ok(("Default".to_string(), PresetDocument::default()));
            }
            return Err(ApplicationError::NotFound(format!(
                "context_compiler.preset_not_found: preset `{name}` for apiId `openai` does not exist"
            )));
        };
        let mut doc = PresetDocument::from_json_document(&json_doc).map_err(|err| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_preset_document: failed to parse preset `{name}` for apiId `openai`: {err}"
            ))
        })?;
        if doc.name.is_empty() {
            doc.name = name.to_owned();
        }
        Ok((name.to_owned(), doc))
    }

    pub(super) async fn resolve_profile_preset(
        &self,
        profile: &ResolvedAgentProfile,
        root_snapshot: Option<&Value>,
    ) -> Result<(Option<String>, Option<Value>), ApplicationError> {
        match profile.preset.mode {
            AgentPresetBindingMode::Ref => {
                let preset_ref = profile.preset.ref_.as_ref().ok_or_else(|| {
                    ApplicationError::ValidationError(
                        "context_compiler.profile_preset_ref_required: preset.ref is required"
                            .to_string(),
                    )
                })?;
                if !preset_ref.api_id.eq_ignore_ascii_case("openai") {
                    return Err(ApplicationError::ValidationError(format!(
                        "context_compiler.unsupported_preset_api: unsupported apiId `{}` (only `openai` Chat Completion presets are supported)",
                        preset_ref.api_id
                    )));
                }
                Ok((Some(preset_ref.name.clone()), None))
            }
            AgentPresetBindingMode::CurrentPromptSnapshot => {
                let inline = root_snapshot
                    .and_then(|s| s.pointer("/frozenRunInputSnapshot/currentPreset/settings"))
                    .cloned();
                let name = root_snapshot
                    .and_then(|s| s.pointer("/frozenRunInputSnapshot/currentPreset/name"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                Ok((name, inline))
            }
        }
    }

    pub(super) async fn resolve_profile_model_params(
        &self,
        profile: &ResolvedAgentProfile,
        root_snapshot: Option<&Value>,
    ) -> Result<(Option<String>, Option<String>, Map<String, Value>), ApplicationError> {
        match profile.model.mode {
            AgentModelBindingMode::ConnectionRef => Ok((
                profile.model.connection_ref.clone(),
                profile.model.model_id.clone(),
                Map::new(),
            )),
            AgentModelBindingMode::CurrentPromptSnapshot => {
                let mut fallback = Map::new();
                if let Some(conn) = root_snapshot
                    .and_then(|s| s.pointer("/frozenRunInputSnapshot/currentModelConnection"))
                    .and_then(Value::as_object)
                {
                    let source_obj = conn
                        .get("settings")
                        .and_then(Value::as_object)
                        .unwrap_or(conn);
                    for (k, v) in source_obj {
                        if !matches!(
                            k.as_str(),
                            "messages" | "prompt" | "tools" | "tool_choice" | "stream"
                        ) {
                            fallback.insert(k.clone(), v.clone());
                        }
                    }
                    if !fallback.contains_key("chat_completion_source")
                        && let Some(source) = source_obj.get("source")
                    {
                        fallback.insert("chat_completion_source".to_string(), source.clone());
                    }
                }
                Ok((None, None, fallback))
            }
            AgentModelBindingMode::RequiresConfiguration => {
                ensure_profile_model_configured(profile)?;
                Ok((None, None, Map::new()))
            }
        }
    }
}

/// Extracts `AgentPresetRef` from a captured `currentPreset` JSON object (used by skill scope resolution).
pub(crate) fn current_preset_ref(preset: &Value) -> Result<AgentPresetRef, ApplicationError> {
    let object = preset.as_object().ok_or_else(|| {
        ApplicationError::ValidationError(
            "context_compiler.current_preset_invalid: currentPreset must be an object".to_string(),
        )
    })?;
    let api_id = object
        .get("apiId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("openai");
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApplicationError::ValidationError(
                "context_compiler.current_preset_name_required: currentPreset.name is required"
                    .to_string(),
            )
        })?;
    Ok(AgentPresetRef {
        api_id: api_id.to_owned(),
        name: name.to_owned(),
    })
}

pub(super) fn resolve_context_limits(
    preset: &PresetDocument,
    params: &Map<String, Value>,
) -> ContextLimits {
    resolve_context_limits_with_overrides(preset, params, None, None)
}

pub(super) fn resolve_context_limits_with_overrides(
    preset: &PresetDocument,
    params: &Map<String, Value>,
    max_context_override: Option<usize>,
    max_response_tokens_override: Option<usize>,
) -> ContextLimits {
    let context = max_context_override
        .filter(|&n| n > 0)
        .or_else(|| preset.openai_max_context.filter(|&n| n > 0))
        .unwrap_or(DEFAULT_CONTEXT_LIMIT);
    let response = max_response_tokens_override
        .filter(|&n| n > 0 && n < context)
        .or_else(|| preset.openai_max_tokens.filter(|&n| n > 0 && n < context))
        .unwrap_or_else(|| DEFAULT_RESPONSE_TOKENS.min(context / 2).max(1));
    let tokenizer_model = params
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TOKENIZER_MODEL)
        .to_owned();
    ContextLimits {
        context,
        response,
        tokenizer_model,
    }
}

const PRESET_MODEL_FALLBACK_KEYS: &[&str] = &[
    "model",
    "custom_model_id",
    "openai_model",
    "claude_model",
    "google_model",
    "deepseek_model",
    "openrouter_model",
    "xai_model",
    "groq_model",
    "mistralai_model",
    "moonshot_model",
    "siliconflow_model",
    "zai_model",
    "minimax_model",
    "vertexai_model",
];

pub(super) fn resolve_connection_model_id(
    explicit_model_id: Option<&str>,
    generation_parameters: &Map<String, Value>,
) -> Option<String> {
    if let Some(model_id) = explicit_model_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(model_id.to_string());
    }
    for key in PRESET_MODEL_FALLBACK_KEYS {
        if let Some(value) = generation_parameters
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(value.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolve_connection_model_id_prefers_explicit_then_preset_fields() {
        let mut params = Map::new();
        params.insert("openai_model".to_string(), json!("gpt-4o-mini"));
        assert_eq!(
            resolve_connection_model_id(Some("  claude-sonnet-4  "), &params).as_deref(),
            Some("claude-sonnet-4")
        );
        assert_eq!(
            resolve_connection_model_id(None, &params).as_deref(),
            Some("gpt-4o-mini")
        );
        assert_eq!(resolve_connection_model_id(Some("   "), &Map::new()), None);
    }

    #[test]
    fn resolve_context_limits_with_overrides_prefers_valid_live_overrides() {
        let preset = PresetDocument {
            openai_max_context: Some(8_192),
            openai_max_tokens: Some(512),
            ..Default::default()
        };
        let mut params = Map::new();
        params.insert("model".to_string(), json!("claude-sonnet-4"));

        let live =
            resolve_context_limits_with_overrides(&preset, &params, Some(32_768), Some(4_096));
        assert_eq!(live.context, 32_768);
        assert_eq!(live.response, 4_096);
        assert_eq!(live.tokenizer_model, "claude-sonnet-4");

        // Zero or out-of-range overrides fall back to preset values.
        let fallback_to_preset =
            resolve_context_limits_with_overrides(&preset, &params, Some(0), Some(8_192));
        assert_eq!(fallback_to_preset.context, 8_192);
        assert_eq!(fallback_to_preset.response, 512);

        // When live max_context shrinks below preset.openai_max_tokens, response falls back safely.
        let shrunk = resolve_context_limits_with_overrides(&preset, &params, Some(256), None);
        assert_eq!(shrunk.context, 256);
        assert_eq!(shrunk.response, 128);

        // Without overrides or preset limits, defaults apply.
        let defaults = resolve_context_limits(&PresetDocument::default(), &Map::new());
        assert_eq!(defaults.context, DEFAULT_CONTEXT_LIMIT);
        assert_eq!(defaults.response, DEFAULT_RESPONSE_TOKENS);
        assert_eq!(defaults.tokenizer_model, DEFAULT_TOKENIZER_MODEL);
    }
}
