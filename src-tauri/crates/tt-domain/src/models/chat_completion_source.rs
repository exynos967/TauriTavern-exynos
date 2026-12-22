use crate::models::secret::SecretKeys;
use crate::models::vertex_ai::VERTEX_AI_GLOBAL_HOST;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatCompletionSource {
    OpenAi,
    OpenCode,
    OpenRouter,
    Custom,
    Claude,
    Makersuite,
    VertexAi,
    DeepSeek,
    Cohere,
    Groq,
    Moonshot,
    NanoGpt,
    Chutes,
    SiliconFlow,
    WorkersAi,
    Zai,
    MiniMax,
    AwsBedrock,
    Xai,
    Pollinations,
    ElectronHub,
    Fireworks,
    Perplexity,
    MistralAi,
}

impl ChatCompletionSource {
    pub const ALL: &'static [Self] = &[
        Self::OpenAi,
        Self::OpenCode,
        Self::OpenRouter,
        Self::Custom,
        Self::Claude,
        Self::Makersuite,
        Self::VertexAi,
        Self::DeepSeek,
        Self::Cohere,
        Self::Groq,
        Self::Moonshot,
        Self::NanoGpt,
        Self::Chutes,
        Self::SiliconFlow,
        Self::WorkersAi,
        Self::Zai,
        Self::MiniMax,
        Self::AwsBedrock,
        Self::Xai,
        Self::Pollinations,
        Self::ElectronHub,
        Self::Fireworks,
        Self::Perplexity,
        Self::MistralAi,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_lowercase().as_str() {
            "" | "openai" => Some(Self::OpenAi),
            "opencode" => Some(Self::OpenCode),
            "openrouter" | "open-router" => Some(Self::OpenRouter),
            "custom" => Some(Self::Custom),
            "claude" => Some(Self::Claude),
            "makersuite" | "gemini" | "google" => Some(Self::Makersuite),
            "vertexai" | "vertex-ai" | "vertex ai" => Some(Self::VertexAi),
            "deepseek" => Some(Self::DeepSeek),
            "cohere" => Some(Self::Cohere),
            "groq" => Some(Self::Groq),
            "moonshot" | "moonshot ai" => Some(Self::Moonshot),
            "nanogpt" | "nano-gpt" | "nano gpt" => Some(Self::NanoGpt),
            "chutes" => Some(Self::Chutes),
            "siliconflow" | "silicon flow" => Some(Self::SiliconFlow),
            "workers_ai" | "workers-ai" | "workers ai" | "cloudflare workers ai" => {
                Some(Self::WorkersAi)
            }
            "zai" | "z.ai" | "glm" => Some(Self::Zai),
            "minimax" | "mini-max" | "mini max" => Some(Self::MiniMax),
            "aws_bedrock" | "aws-bedrock" | "aws bedrock" | "bedrock" => Some(Self::AwsBedrock),
            "xai" | "x.ai" | "grok" => Some(Self::Xai),
            "pollinations" => Some(Self::Pollinations),
            "electronhub" => Some(Self::ElectronHub),
            "fireworks" => Some(Self::Fireworks),
            "perplexity" => Some(Self::Perplexity),
            "mistralai" => Some(Self::MistralAi),
            _ => None,
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenCode => "opencode",
            Self::OpenRouter => "openrouter",
            Self::Custom => "custom",
            Self::Claude => "claude",
            Self::Makersuite => "makersuite",
            Self::VertexAi => "vertexai",
            Self::DeepSeek => "deepseek",
            Self::Cohere => "cohere",
            Self::Groq => "groq",
            Self::Moonshot => "moonshot",
            Self::NanoGpt => "nanogpt",
            Self::Chutes => "chutes",
            Self::SiliconFlow => "siliconflow",
            Self::WorkersAi => "workers_ai",
            Self::Zai => "zai",
            Self::MiniMax => "minimax",
            Self::AwsBedrock => "aws_bedrock",
            Self::Xai => "xai",
            Self::Pollinations => "pollinations",
            Self::ElectronHub => "electronhub",
            Self::Fireworks => "fireworks",
            Self::Perplexity => "perplexity",
            Self::MistralAi => "mistralai",
        }
    }

    pub const fn prompt_model_setting_key(self) -> &'static str {
        match self {
            Self::OpenAi => "openai_model",
            Self::OpenCode => "opencode_model",
            Self::OpenRouter => "openrouter_model",
            Self::Custom => "custom_model",
            Self::Claude => "claude_model",
            Self::Makersuite => "google_model",
            Self::VertexAi => "vertexai_model",
            Self::DeepSeek => "deepseek_model",
            Self::Cohere => "cohere_model",
            Self::Groq => "groq_model",
            Self::Moonshot => "moonshot_model",
            Self::NanoGpt => "nanogpt_model",
            Self::Chutes => "chutes_model",
            Self::SiliconFlow => "siliconflow_model",
            Self::WorkersAi => "workers_ai_model",
            Self::Zai => "zai_model",
            Self::MiniMax => "minimax_model",
            Self::AwsBedrock => "aws_bedrock_model",
            Self::Xai => "xai_model",
            Self::Pollinations => "pollinations_model",
            Self::ElectronHub => "electronhub_model",
            Self::Fireworks => "fireworks_model",
            Self::Perplexity => "perplexity_model",
            Self::MistralAi => "mistralai_model",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::OpenCode => "OpenCode",
            Self::OpenRouter => "OpenRouter",
            Self::Custom => "Custom OpenAI",
            Self::Claude => "Claude",
            Self::Makersuite => "Google Gemini",
            Self::VertexAi => "Google Vertex AI",
            Self::DeepSeek => "DeepSeek",
            Self::Cohere => "Cohere",
            Self::Groq => "Groq",
            Self::Moonshot => "Moonshot AI",
            Self::NanoGpt => "NanoGPT",
            Self::Chutes => "Chutes",
            Self::SiliconFlow => "SiliconFlow",
            Self::WorkersAi => "Cloudflare Workers AI",
            Self::Zai => "Z.AI (GLM)",
            Self::MiniMax => "MiniMax",
            Self::AwsBedrock => "AWS Bedrock",
            Self::Xai => "xAI",
            Self::Pollinations => "Pollinations",
            Self::ElectronHub => "Electron Hub",
            Self::Fireworks => "Fireworks AI",
            Self::Perplexity => "Perplexity",
            Self::MistralAi => "Mistral AI",
        }
    }

    pub const fn secret_key(self) -> &'static str {
        match self {
            Self::OpenAi => SecretKeys::OPENAI,
            Self::OpenCode => SecretKeys::OPENCODE,
            Self::OpenRouter => SecretKeys::OPENROUTER,
            Self::Custom => SecretKeys::CUSTOM,
            Self::Claude => SecretKeys::CLAUDE,
            Self::Makersuite => SecretKeys::MAKERSUITE,
            Self::VertexAi => SecretKeys::VERTEXAI,
            Self::DeepSeek => SecretKeys::DEEPSEEK,
            Self::Cohere => SecretKeys::COHERE,
            Self::Groq => SecretKeys::GROQ,
            Self::Moonshot => SecretKeys::MOONSHOT,
            Self::NanoGpt => SecretKeys::NANOGPT,
            Self::Chutes => SecretKeys::CHUTES,
            Self::SiliconFlow => SecretKeys::SILICONFLOW,
            Self::WorkersAi => SecretKeys::WORKERS_AI,
            Self::Zai => SecretKeys::ZAI,
            Self::MiniMax => SecretKeys::MINIMAX,
            Self::AwsBedrock => SecretKeys::AWS_BEDROCK,
            Self::Xai => SecretKeys::XAI,
            Self::Pollinations => SecretKeys::POLLINATIONS,
            Self::ElectronHub => SecretKeys::ELECTRONHUB,
            Self::Fireworks => SecretKeys::FIREWORKS,
            Self::Perplexity => SecretKeys::PERPLEXITY,
            Self::MistralAi => SecretKeys::MISTRALAI,
        }
    }

    /// Sources whose requests go to the user's reverse proxy when one is set.
    pub const fn supports_reverse_proxy(self) -> bool {
        matches!(
            self,
            Self::OpenAi
                | Self::Claude
                | Self::Makersuite
                | Self::VertexAi
                | Self::DeepSeek
                | Self::Moonshot
                | Self::Zai
                | Self::Xai
                | Self::MistralAi
        )
    }

    /// Canonical default base URL for generation requests on providers with a static
    /// upstream endpoint.
    ///
    /// Endpoint-parameterized sources (`OpenCode`, `Moonshot`, `SiliconFlow`, `WorkersAi`,
    /// `Zai`, `MiniMax`, `AwsBedrock`) and user-configured `Custom` endpoints return `None`.
    pub const fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::OpenAi => Some("https://api.openai.com/v1"),
            Self::OpenRouter => Some("https://openrouter.ai/api/v1"),
            Self::Claude => Some("https://api.anthropic.com/v1"),
            Self::Makersuite => Some("https://generativelanguage.googleapis.com"),
            Self::VertexAi => Some(VERTEX_AI_GLOBAL_HOST),
            Self::DeepSeek => Some("https://api.deepseek.com/beta"),
            Self::Cohere => Some("https://api.cohere.ai/v2"),
            Self::Groq => Some("https://api.groq.com/openai/v1"),
            Self::NanoGpt => Some("https://nano-gpt.com/api/v1"),
            Self::Chutes => Some("https://llm.chutes.ai/v1"),
            Self::Xai => Some("https://api.x.ai/v1"),
            Self::Pollinations => Some("https://gen.pollinations.ai/v1"),
            Self::ElectronHub => Some("https://api.electronhub.ai/v1"),
            Self::Fireworks => Some("https://api.fireworks.ai/inference/v1"),
            Self::Perplexity => Some("https://api.perplexity.ai"),
            Self::MistralAi => Some("https://api.mistral.ai/v1"),
            Self::Custom
            | Self::OpenCode
            | Self::Moonshot
            | Self::SiliconFlow
            | Self::WorkersAi
            | Self::Zai
            | Self::MiniMax
            | Self::AwsBedrock => None,
        }
    }

    /// Canonical base URL for status / model-catalog requests on providers with a static
    /// upstream endpoint.
    ///
    /// Falls back to [`Self::default_base_url`] except for providers whose catalog lives
    /// under a distinct API prefix (`DeepSeek`, `Cohere`, `Pollinations`, `Fireworks`).
    pub const fn status_base_url(self) -> Option<&'static str> {
        match self {
            Self::DeepSeek => Some("https://api.deepseek.com"),
            Self::Cohere => Some("https://api.cohere.ai/v1"),
            Self::Pollinations => Some("https://gen.pollinations.ai/text"),
            Self::Fireworks => Some("https://api.fireworks.ai/v1"),
            other => other.default_base_url(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ChatCompletionSource;

    #[test]
    fn static_and_dynamic_provider_base_urls_match_contract() {
        let expected: &[(ChatCompletionSource, Option<&str>, Option<&str>)] = &[
            (
                ChatCompletionSource::OpenAi,
                Some("https://api.openai.com/v1"),
                Some("https://api.openai.com/v1"),
            ),
            (ChatCompletionSource::OpenCode, None, None),
            (
                ChatCompletionSource::OpenRouter,
                Some("https://openrouter.ai/api/v1"),
                Some("https://openrouter.ai/api/v1"),
            ),
            (ChatCompletionSource::Custom, None, None),
            (
                ChatCompletionSource::Claude,
                Some("https://api.anthropic.com/v1"),
                Some("https://api.anthropic.com/v1"),
            ),
            (
                ChatCompletionSource::Makersuite,
                Some("https://generativelanguage.googleapis.com"),
                Some("https://generativelanguage.googleapis.com"),
            ),
            (
                ChatCompletionSource::VertexAi,
                Some("https://aiplatform.googleapis.com"),
                Some("https://aiplatform.googleapis.com"),
            ),
            (
                ChatCompletionSource::DeepSeek,
                Some("https://api.deepseek.com/beta"),
                Some("https://api.deepseek.com"),
            ),
            (
                ChatCompletionSource::Cohere,
                Some("https://api.cohere.ai/v2"),
                Some("https://api.cohere.ai/v1"),
            ),
            (
                ChatCompletionSource::Groq,
                Some("https://api.groq.com/openai/v1"),
                Some("https://api.groq.com/openai/v1"),
            ),
            (ChatCompletionSource::Moonshot, None, None),
            (
                ChatCompletionSource::NanoGpt,
                Some("https://nano-gpt.com/api/v1"),
                Some("https://nano-gpt.com/api/v1"),
            ),
            (
                ChatCompletionSource::Chutes,
                Some("https://llm.chutes.ai/v1"),
                Some("https://llm.chutes.ai/v1"),
            ),
            (ChatCompletionSource::SiliconFlow, None, None),
            (ChatCompletionSource::WorkersAi, None, None),
            (ChatCompletionSource::Zai, None, None),
            (ChatCompletionSource::MiniMax, None, None),
            (ChatCompletionSource::AwsBedrock, None, None),
            (
                ChatCompletionSource::Xai,
                Some("https://api.x.ai/v1"),
                Some("https://api.x.ai/v1"),
            ),
            (
                ChatCompletionSource::Pollinations,
                Some("https://gen.pollinations.ai/v1"),
                Some("https://gen.pollinations.ai/text"),
            ),
            (
                ChatCompletionSource::ElectronHub,
                Some("https://api.electronhub.ai/v1"),
                Some("https://api.electronhub.ai/v1"),
            ),
            (
                ChatCompletionSource::Fireworks,
                Some("https://api.fireworks.ai/inference/v1"),
                Some("https://api.fireworks.ai/v1"),
            ),
            (
                ChatCompletionSource::Perplexity,
                Some("https://api.perplexity.ai"),
                Some("https://api.perplexity.ai"),
            ),
            (
                ChatCompletionSource::MistralAi,
                Some("https://api.mistral.ai/v1"),
                Some("https://api.mistral.ai/v1"),
            ),
        ];

        assert_eq!(expected.len(), ChatCompletionSource::ALL.len());
        for &(source, expected_default, expected_status) in expected {
            assert_eq!(
                source.default_base_url(),
                expected_default,
                "default_base_url mismatch for {source:?}"
            );
            assert_eq!(
                source.status_base_url(),
                expected_status,
                "status_base_url mismatch for {source:?}"
            );
        }
    }
}
