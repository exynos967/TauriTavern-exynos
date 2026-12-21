//! Declarative, data-driven capability and wire-dialect profiles for OpenAI-compatible
//! chat-completion providers and aggregators.
//!
//! Centralizes default base URLs, auth header styles, extra static headers, model catalog
//! endpoints, and supported wire parameters (`supports_seed`, `supports_frequency_penalty`,
//! `supports_reasoning_effort`, `supports_stream_options`, `supports_developer_role`, etc.)
//! into a single static table consumed by both the payload wire encoder and HTTP catalog
//! dispatch.

use tt_ports::repositories::chat_completion_repository::ChatCompletionSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthHeaderStyle {
    /// Standard `Authorization: Bearer <api_key>`.
    Bearer,
    /// `Authorization: Bearer <api_key>` when configured, anonymous allowed (e.g. Pollinations).
    OptionalBearer,
    /// Custom `Authorization` header override or optional Bearer token (e.g. Custom endpoints).
    CustomOrBearer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCatalogKind {
    StandardModelsPath(&'static str),
    WorkersAi,
    Pollinations,
    Xai,
    Fireworks,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningEffortPolicy {
    None,
    Passthrough,
    PassthroughUnlessAnonymousPollinations,
    OpenAiNormalized,
    Xai,
    NanoGptObject,
    OpenRouterObject,
    MoonshotKimi,
    ZaiGlm,
    MiniMax,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSearchWireStyle {
    None,
    BooleanField(&'static str),
    OpenRouterWebPlugin,
    ModelSuffix(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonSchemaWireStyle {
    OpenAiStandard,
    PerplexityBareSchema,
    WorkersAiRawValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiCompatProviderProfile {
    pub source: ChatCompletionSource,
    pub default_base_url: Option<&'static str>,
    pub status_base_url: Option<&'static str>,
    pub auth_header_style: AuthHeaderStyle,
    pub extra_headers: &'static [(&'static str, &'static str)],
    pub catalog: ModelCatalogKind,
    pub allow_text_completions: bool,
    pub require_chat_completions_endpoint: bool,
    pub force_chat_completions_endpoint: bool,
    pub supports_seed: bool,
    pub supports_frequency_penalty: bool,
    pub supports_reasoning_effort: bool,
    pub supports_stream_options: bool,
    pub supports_developer_role: bool,
    pub supports_min_p: bool,
    pub supports_top_a: bool,
    pub supports_repetition_penalty: bool,
    pub reasoning_effort: ReasoningEffortPolicy,
    pub web_search: WebSearchWireStyle,
    pub json_schema: JsonSchemaWireStyle,
    pub forwards_verbosity_for_gpt5: bool,
    pub forwards_verbosity_always: bool,
    pub strict_alternating_turns: bool,
}

impl OpenAiCompatProviderProfile {
    const fn standard(
        source: ChatCompletionSource,
        default_base_url: Option<&'static str>,
    ) -> Self {
        Self {
            source,
            default_base_url,
            status_base_url: default_base_url,
            auth_header_style: AuthHeaderStyle::Bearer,
            extra_headers: &[],
            catalog: ModelCatalogKind::StandardModelsPath("/models"),
            allow_text_completions: true,
            require_chat_completions_endpoint: false,
            force_chat_completions_endpoint: false,
            supports_seed: true,
            supports_frequency_penalty: true,
            supports_reasoning_effort: false,
            supports_stream_options: true,
            supports_developer_role: false,
            supports_min_p: false,
            supports_top_a: false,
            supports_repetition_penalty: false,
            reasoning_effort: ReasoningEffortPolicy::None,
            web_search: WebSearchWireStyle::None,
            json_schema: JsonSchemaWireStyle::OpenAiStandard,
            forwards_verbosity_for_gpt5: false,
            forwards_verbosity_always: false,
            strict_alternating_turns: false,
        }
    }
}

const OPENROUTER_EXTRA_HEADERS: &[(&str, &str)] = &[
    ("HTTP-Referer", "https://tauritavern.github.io"),
    ("X-Title", "TauriTavern"),
    ("X-OpenRouter-Title", "TauriTavern"),
    ("X-OpenRouter-Categories", "roleplay,general-chat"),
];

const ZAI_EXTRA_HEADERS: &[(&str, &str)] = &[("Accept-Language", "en-US,en")];

pub const OPENAI_COMPAT_PROVIDER_PROFILES: &[OpenAiCompatProviderProfile] = &[
    OpenAiCompatProviderProfile {
        supports_reasoning_effort: true,
        supports_developer_role: true,
        reasoning_effort: ReasoningEffortPolicy::OpenAiNormalized,
        forwards_verbosity_for_gpt5: true,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::OpenAi,
            Some("https://api.openai.com/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        extra_headers: OPENROUTER_EXTRA_HEADERS,
        force_chat_completions_endpoint: true,
        supports_reasoning_effort: true,
        supports_developer_role: true,
        supports_min_p: true,
        supports_top_a: true,
        supports_repetition_penalty: true,
        reasoning_effort: ReasoningEffortPolicy::OpenRouterObject,
        web_search: WebSearchWireStyle::OpenRouterWebPlugin,
        forwards_verbosity_always: true,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::OpenRouter,
            Some("https://openrouter.ai/api/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        auth_header_style: AuthHeaderStyle::CustomOrBearer,
        supports_reasoning_effort: true,
        supports_developer_role: true,
        reasoning_effort: ReasoningEffortPolicy::Passthrough,
        forwards_verbosity_for_gpt5: true,
        ..OpenAiCompatProviderProfile::standard(ChatCompletionSource::Custom, None)
    },
    OpenAiCompatProviderProfile {
        status_base_url: Some("https://api.deepseek.com"),
        supports_reasoning_effort: true,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::DeepSeek,
            Some("https://api.deepseek.com/beta"),
        )
    },
    OpenAiCompatProviderProfile::standard(
        ChatCompletionSource::Groq,
        Some("https://api.groq.com/openai/v1"),
    ),
    OpenAiCompatProviderProfile {
        supports_reasoning_effort: true,
        reasoning_effort: ReasoningEffortPolicy::MoonshotKimi,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::Moonshot,
            Some("https://api.moonshot.ai/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        catalog: ModelCatalogKind::StandardModelsPath("/models?detailed=true"),
        require_chat_completions_endpoint: true,
        supports_reasoning_effort: true,
        supports_min_p: true,
        supports_top_a: true,
        supports_repetition_penalty: true,
        reasoning_effort: ReasoningEffortPolicy::NanoGptObject,
        web_search: WebSearchWireStyle::ModelSuffix(":online"),
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::NanoGpt,
            Some("https://nano-gpt.com/api/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        supports_reasoning_effort: true,
        supports_min_p: true,
        supports_repetition_penalty: true,
        reasoning_effort: ReasoningEffortPolicy::Passthrough,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::Chutes,
            Some("https://llm.chutes.ai/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        catalog: ModelCatalogKind::StandardModelsPath("/models?type=text&sub_type=chat"),
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::SiliconFlow,
            Some("https://api.siliconflow.cn/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        catalog: ModelCatalogKind::WorkersAi,
        require_chat_completions_endpoint: true,
        supports_repetition_penalty: true,
        json_schema: JsonSchemaWireStyle::WorkersAiRawValue,
        ..OpenAiCompatProviderProfile::standard(ChatCompletionSource::WorkersAi, None)
    },
    OpenAiCompatProviderProfile {
        extra_headers: ZAI_EXTRA_HEADERS,
        supports_reasoning_effort: true,
        reasoning_effort: ReasoningEffortPolicy::ZaiGlm,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::Zai,
            Some("https://api.z.ai/api/paas/v4"),
        )
    },
    OpenAiCompatProviderProfile {
        catalog: ModelCatalogKind::Unsupported,
        allow_text_completions: false,
        force_chat_completions_endpoint: true,
        supports_seed: false,
        supports_frequency_penalty: false,
        supports_reasoning_effort: true,
        supports_stream_options: false,
        reasoning_effort: ReasoningEffortPolicy::MiniMax,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::MiniMax,
            Some("https://api.minimax.io/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        catalog: ModelCatalogKind::Xai,
        supports_reasoning_effort: true,
        reasoning_effort: ReasoningEffortPolicy::Xai,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::Xai,
            Some("https://api.x.ai/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        status_base_url: Some("https://gen.pollinations.ai/text"),
        auth_header_style: AuthHeaderStyle::OptionalBearer,
        catalog: ModelCatalogKind::Pollinations,
        supports_reasoning_effort: true,
        reasoning_effort: ReasoningEffortPolicy::PassthroughUnlessAnonymousPollinations,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::Pollinations,
            Some("https://gen.pollinations.ai/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        supports_reasoning_effort: true,
        reasoning_effort: ReasoningEffortPolicy::Passthrough,
        web_search: WebSearchWireStyle::BooleanField("web_search"),
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::ElectronHub,
            Some("https://api.electronhub.ai/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        status_base_url: Some("https://api.fireworks.ai/v1"),
        catalog: ModelCatalogKind::Fireworks,
        supports_reasoning_effort: true,
        reasoning_effort: ReasoningEffortPolicy::Passthrough,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::Fireworks,
            Some("https://api.fireworks.ai/inference/v1"),
        )
    },
    OpenAiCompatProviderProfile {
        catalog: ModelCatalogKind::Unsupported,
        supports_reasoning_effort: true,
        reasoning_effort: ReasoningEffortPolicy::Passthrough,
        json_schema: JsonSchemaWireStyle::PerplexityBareSchema,
        strict_alternating_turns: true,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::Perplexity,
            Some("https://api.perplexity.ai"),
        )
    },
    OpenAiCompatProviderProfile {
        allow_text_completions: false,
        force_chat_completions_endpoint: true,
        supports_stream_options: false,
        ..OpenAiCompatProviderProfile::standard(
            ChatCompletionSource::MistralAi,
            Some("https://api.mistral.ai/v1"),
        )
    },
];

pub fn openai_compat_provider_profile(
    source: ChatCompletionSource,
) -> Option<&'static OpenAiCompatProviderProfile> {
    OPENAI_COMPAT_PROVIDER_PROFILES
        .iter()
        .find(|profile| profile.source == source)
}

pub fn openai_compat_provider_profile_by_key(
    source_key: &str,
) -> Option<&'static OpenAiCompatProviderProfile> {
    ChatCompletionSource::parse(source_key).and_then(openai_compat_provider_profile)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        AuthHeaderStyle, ModelCatalogKind, OPENAI_COMPAT_PROVIDER_PROFILES, ReasoningEffortPolicy,
        openai_compat_provider_profile,
    };
    use tt_ports::repositories::chat_completion_repository::ChatCompletionSource;

    #[test]
    fn provider_profile_table_has_unique_sources_and_covers_all_openai_compat_providers() {
        let mut seen = HashSet::new();
        for profile in OPENAI_COMPAT_PROVIDER_PROFILES {
            assert!(
                seen.insert(profile.source.key()),
                "duplicate profile for {}",
                profile.source.key()
            );
        }

        for source in [
            ChatCompletionSource::OpenAi,
            ChatCompletionSource::OpenRouter,
            ChatCompletionSource::Custom,
            ChatCompletionSource::DeepSeek,
            ChatCompletionSource::Groq,
            ChatCompletionSource::Moonshot,
            ChatCompletionSource::NanoGpt,
            ChatCompletionSource::Chutes,
            ChatCompletionSource::SiliconFlow,
            ChatCompletionSource::WorkersAi,
            ChatCompletionSource::Zai,
            ChatCompletionSource::MiniMax,
            ChatCompletionSource::Xai,
            ChatCompletionSource::Pollinations,
            ChatCompletionSource::ElectronHub,
            ChatCompletionSource::Fireworks,
            ChatCompletionSource::Perplexity,
            ChatCompletionSource::MistralAi,
        ] {
            assert!(
                openai_compat_provider_profile(source).is_some(),
                "missing profile for {source:?}"
            );
        }

        for native_non_openai in [
            ChatCompletionSource::Claude,
            ChatCompletionSource::Makersuite,
            ChatCompletionSource::VertexAi,
            ChatCompletionSource::Cohere,
            ChatCompletionSource::AwsBedrock,
        ] {
            assert!(
                openai_compat_provider_profile(native_non_openai).is_none(),
                "unexpected OpenAI-compat profile for native source {native_non_openai:?}"
            );
        }
    }

    #[test]
    fn profiles_encode_provider_catalog_auth_and_capability_flags() {
        let openrouter = openai_compat_provider_profile(ChatCompletionSource::OpenRouter).unwrap();
        assert_eq!(
            openrouter.default_base_url,
            Some("https://openrouter.ai/api/v1")
        );
        assert!(openrouter.supports_min_p);
        assert!(openrouter.supports_top_a);
        assert!(openrouter.supports_repetition_penalty);
        assert!(openrouter.supports_developer_role);
        assert_eq!(
            openrouter.reasoning_effort,
            ReasoningEffortPolicy::OpenRouterObject
        );
        assert!(!openrouter.extra_headers.is_empty());

        let siliconflow =
            openai_compat_provider_profile(ChatCompletionSource::SiliconFlow).unwrap();
        assert_eq!(
            siliconflow.catalog,
            ModelCatalogKind::StandardModelsPath("/models?type=text&sub_type=chat")
        );

        let pollinations =
            openai_compat_provider_profile(ChatCompletionSource::Pollinations).unwrap();
        assert_eq!(
            pollinations.auth_header_style,
            AuthHeaderStyle::OptionalBearer
        );
        assert_eq!(pollinations.catalog, ModelCatalogKind::Pollinations);

        let minimax = openai_compat_provider_profile(ChatCompletionSource::MiniMax).unwrap();
        assert!(!minimax.supports_seed);
        assert!(!minimax.supports_frequency_penalty);
        assert!(!minimax.supports_stream_options);
        assert_eq!(minimax.catalog, ModelCatalogKind::Unsupported);
    }
}
