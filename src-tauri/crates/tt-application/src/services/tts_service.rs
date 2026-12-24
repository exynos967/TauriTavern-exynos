use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::Value;

use crate::dto::tts_dto::TtsRouteResponseDto;
use crate::errors::ApplicationError;
use tt_domain::models::endpoint_url::{HostLabel, parse_user_http_endpoint};
use tt_domain::models::secret::SecretKeys;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::tts_repository::{
    AzureTtsRequest, ElectronHubTtsRequest, ElevenLabsTtsRequest, ElevenLabsVoiceFile,
    GoogleGeminiTtsRequest, GrokOutputFormat, MinimaxGenerateRequest, OpenAiTtsRequest,
    TtsRepository, TtsRequest, TtsRouteResponse, VolcengineTtsRequest,
};
use url::Url;

const MINIMAX_API_HOST: &str = "https://api.minimax.io";
const MINIMAX_API_HOST_CN: &str = "https://api.minimaxi.com";
const GOOGLE_AI_STUDIO_API: &str = "https://generativelanguage.googleapis.com";
const VOLCENGINE_TTS_ENDPOINT: &str = "https://openspeech.bytedance.com/api/v3/tts/unidirectional";

pub struct TtsService {
    tts_repository: Arc<dyn TtsRepository>,
    secret_repository: Arc<dyn SecretRepository>,
}

impl TtsService {
    pub fn new(
        tts_repository: Arc<dyn TtsRepository>,
        secret_repository: Arc<dyn SecretRepository>,
    ) -> Self {
        Self {
            tts_repository,
            secret_repository,
        }
    }

    /// Endpoint parse errors are reported as HTTP 400 by `handle_request`.
    pub fn resolve_user_endpoint(&self, path: &str, body: &Value) -> Option<Url> {
        match normalize_path(path).as_str() {
            "openai/custom/generate-voice" => compatible_endpoint(body).ok(),
            "google/generate-native-tts" => gemini_reverse_proxy(body).and_then(Result::ok),
            "volcengine/generate-voice" => volcengine_user_endpoint(body).and_then(Result::ok),
            _ => None,
        }
    }

    pub async fn handle_request(
        &self,
        path: String,
        body: Value,
    ) -> Result<TtsRouteResponseDto, ApplicationError> {
        let request = match self.build_request(&path, body).await {
            Ok(request) => request,
            Err(TtsRouteError::Response(response)) => return Ok(response.into()),
            Err(TtsRouteError::App(error)) => return Err(error),
        };

        Ok(self.tts_repository.handle(request).await?.into())
    }

    async fn build_request(&self, path: &str, body: Value) -> Result<TtsRequest, TtsRouteError> {
        let normalized = normalize_path(path);
        if let Some(subroute) = normalized.strip_prefix("speech/elevenlabs/") {
            let require_key = || {
                self.require_secret(
                    SecretKeys::ELEVENLABS,
                    400,
                    "ElevenLabs API key is required",
                )
            };
            let request = match subroute {
                "voices" => Some(ElevenLabsTtsRequest::Voices {
                    api_key: require_key().await?,
                }),
                "voice-settings" => Some(ElevenLabsTtsRequest::VoiceSettings {
                    api_key: require_key().await?,
                }),
                "synthesize" => Some(ElevenLabsTtsRequest::Synthesize {
                    api_key: require_key().await?,
                    voice_id: require_text(
                        optional_string(&body, "voiceId"),
                        400,
                        "ElevenLabs voice ID is required",
                    )?,
                    request: require_text(
                        body.get("request")
                            .filter(|value| !value.is_null())
                            .cloned(),
                        400,
                        "ElevenLabs request body is required",
                    )?,
                }),
                "history" => Some(ElevenLabsTtsRequest::History {
                    api_key: require_key().await?,
                }),
                "history-audio" => Some(ElevenLabsTtsRequest::HistoryAudio {
                    api_key: require_key().await?,
                    history_item_id: require_text(
                        optional_string(&body, "historyItemId"),
                        400,
                        "ElevenLabs history item ID is required",
                    )?,
                }),
                "voices/add" => Some(ElevenLabsTtsRequest::AddVoice {
                    api_key: require_key().await?,
                    name: string_or_default(&body, "name", "Custom Voice"),
                    description: string_or_default(
                        &body,
                        "description",
                        "Uploaded via SillyTavern",
                    ),
                    labels: optional_content(&body, "labels").unwrap_or_default(),
                    files: elevenlabs_voice_files(&body)?,
                }),
                _ => None,
            };
            if let Some(request) = request {
                return Ok(TtsRequest::ElevenLabs(request));
            }
        }

        let request = match normalized.as_str() {
            "azure/list" => TtsRequest::Azure(AzureTtsRequest::List {
                api_key: self
                    .require_secret(SecretKeys::AZURE_TTS, 403, "Azure TTS API key is required")
                    .await?,
                region: azure_region(&body)?,
            }),
            "azure/generate" => TtsRequest::Azure(AzureTtsRequest::Generate {
                api_key: self
                    .require_secret(SecretKeys::AZURE_TTS, 403, "Azure TTS API key is required")
                    .await?,
                region: azure_region(&body)?,
                text: require_text(optional_content(&body, "text"), 400, "No text provided")?,
                voice: require_text(
                    optional_string(&body, "voice"),
                    400,
                    "No Azure TTS voice provided",
                )?,
            }),
            "google/list-voices" | "google/generate-voice" => {
                return Err(ApplicationError::ValidationError(
                    "Google Translate scraper TTS backend has been retired; use official TTS APIs (OpenAI, Gemini, ElevenLabs, Azure, MiniMax, Volcengine, Grok)."
                        .to_string(),
                )
                .into());
            }
            "google/list-native-voices" => {
                TtsRequest::GoogleGemini(GoogleGeminiTtsRequest::ListVoices)
            }
            "google/generate-native-tts" => {
                let text = require_json(optional_content(&body, "text"), 400, "No text provided")?;
                let voice = require_json(
                    optional_string(&body, "voice"),
                    400,
                    "No Google TTS voice provided",
                )?;
                let model = require_json(
                    optional_string(&body, "model"),
                    400,
                    "No Google TTS model provided",
                )?;
                let (base_url, api_key, user_configured_endpoint) =
                    match gemini_reverse_proxy(&body).transpose()? {
                        Some(proxy) => (
                            proxy.into(),
                            optional_content(&body, "proxy_password").unwrap_or_default(),
                            true,
                        ),
                        None => (
                            GOOGLE_AI_STUDIO_API.to_string(),
                            require_json(
                                self.read_secret(SecretKeys::MAKERSUITE).await?,
                                400,
                                "Google AI Studio API key is required",
                            )?,
                            false,
                        ),
                    };
                TtsRequest::GoogleGemini(GoogleGeminiTtsRequest::Generate {
                    text,
                    voice,
                    model,
                    base_url,
                    user_configured_endpoint,
                    api_key,
                })
            }
            "novelai/generate-voice" => {
                return Err(ApplicationError::ValidationError(
                    "NovelAI TTS backend has been retired; use official TTS APIs (OpenAI, Gemini, ElevenLabs, Azure, MiniMax, Volcengine, Grok)."
                        .to_string(),
                )
                .into());
            }
            "openai/generate-voice" => TtsRequest::OpenAi(OpenAiTtsRequest::Generate {
                api_key: self
                    .require_secret(SecretKeys::OPENAI, 400, "OpenAI API key is required")
                    .await?,
                text: optional_content(&body, "text").unwrap_or_default(),
                voice: string_or_default(&body, "voice", "alloy"),
                model: string_or_default(&body, "model", "tts-1"),
                speed: finite_f64_or_default(&body, "speed", 1.0).unwrap_or(1.0),
                instructions: optional_content(&body, "instructions"),
            }),
            "openai/custom/generate-voice" => {
                TtsRequest::OpenAi(OpenAiTtsRequest::CompatibleGenerate {
                    endpoint: compatible_endpoint(&body)?,
                    api_key: self.read_secret(SecretKeys::CUSTOM_OPENAI_TTS).await?,
                    input: optional_content(&body, "input").unwrap_or_default(),
                    voice: string_or_default(&body, "voice", "alloy"),
                    model: string_or_default(&body, "model", "tts-1"),
                    response_format: string_or_default(&body, "response_format", "mp3"),
                    speed: finite_f64_or_default(&body, "speed", 1.0).unwrap_or(1.0),
                })
            }
            "openai/electronhub/models" => TtsRequest::ElectronHub(ElectronHubTtsRequest::Models {
                api_key: self
                    .require_secret(
                        SecretKeys::ELECTRONHUB,
                        400,
                        "ElectronHub API key is required",
                    )
                    .await?,
            }),
            "openai/electronhub/generate-voice" => {
                let api_key = self
                    .require_secret(
                        SecretKeys::ELECTRONHUB,
                        400,
                        "ElectronHub API key is required",
                    )
                    .await?;
                if !body.is_object() {
                    return Err(
                        text_response(400, "ElectronHub request body must be an object").into(),
                    );
                }
                TtsRequest::ElectronHub(ElectronHubTtsRequest::Generate {
                    api_key,
                    payload: body,
                })
            }
            "openai/chutes/generate-voice" => TtsRequest::ChutesGenerate {
                api_key: self
                    .require_secret(SecretKeys::CHUTES, 400, "Chutes API key is required")
                    .await?,
                input: optional_content(&body, "input").unwrap_or_default(),
                voice: string_or_default(&body, "voice", "af_heart"),
                speed: finite_f64_or_default(&body, "speed", 1.0).unwrap_or(1.0),
            },
            "speech/pollinations/voices" | "speech/pollinations/generate" => {
                return Err(ApplicationError::ValidationError(
                    "Pollinations TTS backend has been retired; use official TTS APIs (OpenAI, Gemini, ElevenLabs, Azure, MiniMax, Volcengine, Grok)."
                        .to_string(),
                )
                .into());
            }
            "volcengine/generate-voice" => {
                let app_id = self
                    .require_secret(
                        SecretKeys::VOLCENGINE_APP_ID,
                        403,
                        "Volcengine App ID is required",
                    )
                    .await?;
                let access_key = self
                    .require_secret(
                        SecretKeys::VOLCENGINE_ACCESS_KEY,
                        403,
                        "Volcengine access key is required",
                    )
                    .await?;
                let resource_id = require_text(
                    optional_string(&body, "resource_id"),
                    400,
                    "Volcengine resource ID is required",
                )?;
                let text = require_text(optional_content(&body, "text"), 400, "No text provided")?;
                let voice_speaker = require_text(
                    optional_string(&body, "voice_speaker"),
                    400,
                    "Volcengine voice speaker is required",
                )?;
                let (provider_endpoint, user_configured_endpoint) =
                    match volcengine_user_endpoint(&body).transpose()? {
                        Some(endpoint) => (endpoint.into(), true),
                        None => (VOLCENGINE_TTS_ENDPOINT.to_string(), false),
                    };
                TtsRequest::Volcengine(VolcengineTtsRequest {
                    app_id,
                    access_key,
                    provider_endpoint,
                    user_configured_endpoint,
                    resource_id,
                    text,
                    voice_speaker,
                    speed: integer_or_default(&body, "speed", 0),
                })
            }
            "grok/voices" => TtsRequest::GrokVoices {
                api_key: self
                    .require_secret(SecretKeys::XAI, 400, "xAI API key is required")
                    .await?,
            },
            "grok/generate" => {
                let api_key = self
                    .require_secret(SecretKeys::XAI, 400, "xAI API key is required")
                    .await?;
                let text = require_text(optional_string(&body, "text"), 400, "No text provided")?;
                let output_format = body
                    .as_object()
                    .and_then(|object| object.get("outputFormat"))
                    .filter(|value| value.is_object())
                    .unwrap_or(&Value::Null);
                TtsRequest::GrokGenerate {
                    api_key,
                    text,
                    voice_id: string_or_default(&body, "voiceId", "eve").to_lowercase(),
                    language: string_or_default(&body, "language", "auto"),
                    output_format: GrokOutputFormat {
                        codec: string_or_default(output_format, "codec", "mp3"),
                        sample_rate: number_or_default(output_format, "sampleRate", 24_000),
                        bit_rate: number_or_default(output_format, "bitRate", 128_000),
                    },
                }
            }
            "mimo/generate" => TtsRequest::MimoGenerate {
                api_key: self
                    .require_secret(SecretKeys::MIMO, 400, "MiMo API key is required")
                    .await?,
                text: require_text(optional_string(&body, "text"), 400, "No text provided")?,
                voice_id: string_or_default(&body, "voiceId", "mimo_default"),
                model: string_or_default(&body, "model", "mimo-v2-tts"),
                format: string_or_default(&body, "format", "wav").to_lowercase(),
                instructions: optional_string(&body, "instructions"),
            },
            "minimax/generate-voice" => {
                let api_key = require_json(
                    self.read_secret(SecretKeys::MINIMAX).await?,
                    400,
                    "MiniMax API key is required",
                )?;
                let text = require_json(optional_string(&body, "text"), 400, "No text provided")?;
                let voice_id = require_json(
                    optional_string(&body, "voiceId"),
                    400,
                    "No MiniMax voice provided",
                )?;
                TtsRequest::MinimaxGenerate {
                    request: MinimaxGenerateRequest {
                        api_key,
                        text,
                        voice_id,
                        api_host: minimax_api_host(&body)?.to_string(),
                        model: string_or_default(&body, "model", "speech-02-hd"),
                        speed: require_json(
                            finite_f64_or_default(&body, "speed", 1.0),
                            400,
                            "MiniMax speed must be a number",
                        )?,
                        volume: require_json(
                            finite_f64_or_default(&body, "volume", 1.0),
                            400,
                            "MiniMax volume must be a number",
                        )?,
                        pitch: require_json(
                            minimax_pitch(&body),
                            400,
                            "MiniMax pitch must be an integer",
                        )?,
                        audio_sample_rate: number_or_default(&body, "audioSampleRate", 32_000),
                        bitrate: number_or_default(&body, "bitrate", 128_000),
                        format: string_or_default(&body, "format", "mp3").to_lowercase(),
                        language_boost: optional_string(&body, "language"),
                    },
                }
            }
            _ => {
                return Err(
                    ApplicationError::NotFound(format!("Unsupported TTS route: {path}")).into(),
                );
            }
        };

        Ok(request)
    }

    async fn require_secret(
        &self,
        key: &str,
        status: u16,
        message: &str,
    ) -> Result<String, TtsRouteError> {
        require_text(self.read_secret(key).await?, status, message)
    }

    async fn read_secret(&self, key: &str) -> Result<Option<String>, ApplicationError> {
        Ok(self
            .secret_repository
            .read_secret(key, None)
            .await?
            .map(|secret| secret.trim().to_string())
            .filter(|secret| !secret.is_empty()))
    }
}

impl From<TtsRouteResponse> for TtsRouteResponseDto {
    fn from(response: TtsRouteResponse) -> Self {
        Self {
            status: response.status,
            content_type: response.content_type,
            body_base64: BASE64_STANDARD.encode(response.body),
            status_text: response.status_text,
        }
    }
}

enum TtsRouteError {
    App(ApplicationError),
    Response(TtsRouteResponse),
}

impl From<ApplicationError> for TtsRouteError {
    fn from(error: ApplicationError) -> Self {
        Self::App(error)
    }
}

impl From<TtsRouteResponse> for TtsRouteError {
    fn from(response: TtsRouteResponse) -> Self {
        Self::Response(response)
    }
}

fn require_text<T>(value: Option<T>, status: u16, message: &str) -> Result<T, TtsRouteError> {
    value.ok_or_else(|| text_response(status, message).into())
}

fn require_json<T>(value: Option<T>, status: u16, message: &str) -> Result<T, TtsRouteError> {
    value.ok_or_else(|| json_error_response(status, message).into())
}

fn text_response(status: u16, message: impl Into<String>) -> TtsRouteResponse {
    TtsRouteResponse::text(status, message)
}

fn json_error_response(status: u16, message: impl Into<String>) -> TtsRouteResponse {
    TtsRouteResponse::json_error(status, message)
}

fn normalize_path(path: &str) -> String {
    path.trim().trim_matches('/').to_lowercase()
}

fn optional_string(body: &Value, key: &str) -> Option<String> {
    body.as_object()
        .and_then(|object| object.get(key))
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn optional_content(body: &Value, key: &str) -> Option<String> {
    body.as_object()
        .and_then(|object| object.get(key))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn string_or_default(body: &Value, key: &str, default: &str) -> String {
    optional_string(body, key).unwrap_or_else(|| default.to_string())
}

fn number_or_default(body: &Value, key: &str, default: u32) -> u32 {
    let Some(value) = body.as_object().and_then(|object| object.get(key)) else {
        return default;
    };

    if let Some(number) = value.as_u64().and_then(|number| u32::try_from(number).ok()) {
        return number;
    }

    value
        .as_str()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .unwrap_or(default)
}

fn integer_or_default(body: &Value, key: &str, default: i64) -> i64 {
    let Some(value) = body.as_object().and_then(|object| object.get(key)) else {
        return default;
    };

    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number.trunc() as i64))
        .or_else(|| {
            value
                .as_str()
                .and_then(|raw| raw.trim().parse::<f64>().ok())
                .map(|number| number.trunc() as i64)
        })
        .unwrap_or(default)
}

fn elevenlabs_voice_files(body: &Value) -> Result<Vec<ElevenLabsVoiceFile>, TtsRouteResponse> {
    let Some(values) = body.get("files") else {
        return Ok(Vec::new());
    };
    let Some(values) = values.as_array() else {
        return Err(text_response(
            400,
            "ElevenLabs voice files must be an array",
        ));
    };

    values
        .iter()
        .map(|value| {
            let Some(value) = value.as_str() else {
                return Err(text_response(
                    400,
                    "ElevenLabs voice file must be a base64 data URL",
                ));
            };
            let Some((mime_type, encoded)) = value
                .strip_prefix("data:")
                .and_then(|value| value.split_once(";base64,"))
            else {
                return Err(text_response(
                    400,
                    "ElevenLabs voice file must be a base64 data URL",
                ));
            };
            let bytes = BASE64_STANDARD.decode(encoded).map_err(|error| {
                text_response(
                    400,
                    format!("ElevenLabs voice file is not valid base64: {error}"),
                )
            })?;
            Ok(ElevenLabsVoiceFile {
                mime_type: mime_type.to_string(),
                bytes,
            })
        })
        .collect()
}

fn finite_f64_or_default(body: &Value, key: &str, default: f64) -> Option<f64> {
    let Some(value) = body.as_object().and_then(|object| object.get(key)) else {
        return Some(default);
    };

    let number = value.as_f64().or_else(|| {
        value
            .as_str()
            .and_then(|raw| raw.trim().parse::<f64>().ok())
    })?;

    number.is_finite().then_some(number)
}

fn provider_endpoint(body: &Value) -> Option<Result<Url, TtsRouteResponse>> {
    let endpoint = optional_string(body, "provider_endpoint")?;
    Some(
        Url::parse(&endpoint)
            .map_err(|error| text_response(400, format!("Invalid provider endpoint: {error}"))),
    )
}

fn compatible_endpoint(body: &Value) -> Result<Url, TtsRouteResponse> {
    provider_endpoint(body)
        .unwrap_or_else(|| Err(text_response(400, "Provider endpoint is required")))
}

/// `None` is the built-in endpoint: the page named it, or named none.
fn volcengine_user_endpoint(body: &Value) -> Option<Result<Url, TtsRouteResponse>> {
    match provider_endpoint(body)? {
        Ok(endpoint) if endpoint.as_str() == VOLCENGINE_TTS_ENDPOINT => None,
        endpoint => Some(endpoint),
    }
}

/// Shares the reverse proxy of Google AI Studio chat, and its normalization.
fn gemini_reverse_proxy(body: &Value) -> Option<Result<Url, TtsRouteResponse>> {
    let proxy = optional_string(body, "reverse_proxy")?;
    Some(
        parse_user_http_endpoint(&proxy)
            .map_err(|error| json_error_response(400, error.to_string())),
    )
}

fn azure_region(body: &Value) -> Result<HostLabel, TtsRouteResponse> {
    let Some(region) = optional_string(body, "region") else {
        return Err(text_response(400, "Azure TTS region is required"));
    };
    HostLabel::parse("Azure TTS region", &region)
        .map_err(|error| text_response(400, error.to_string()))
}

fn minimax_api_host(body: &Value) -> Result<&'static str, TtsRouteResponse> {
    let api_host = optional_string(body, "apiHost");
    match api_host.as_deref().map(|host| host.trim_end_matches('/')) {
        None | Some(MINIMAX_API_HOST) => Ok(MINIMAX_API_HOST),
        Some(MINIMAX_API_HOST_CN) => Ok(MINIMAX_API_HOST_CN),
        Some(other) => Err(json_error_response(
            400,
            format!("Unsupported MiniMax API host: {other}"),
        )),
    }
}

fn minimax_pitch(body: &Value) -> Option<i64> {
    let pitch = finite_f64_or_default(body, "pitch", 0.0)?;
    (pitch.fract() == 0.0).then_some(pitch as i64)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use serde_json::{Value, json};
    use tt_domain::errors::DomainError;
    use tt_domain::models::secret::SecretKeys;
    use tt_ports::repositories::tts_repository::{
        AzureTtsRequest, ElevenLabsTtsRequest, GoogleGeminiTtsRequest, OpenAiTtsRequest,
        TtsRepository, TtsRequest, TtsRouteResponse,
    };

    use super::{
        GOOGLE_AI_STUDIO_API, MINIMAX_API_HOST, MINIMAX_API_HOST_CN, TtsService,
        VOLCENGINE_TTS_ENDPOINT, minimax_pitch, volcengine_user_endpoint,
    };
    use crate::errors::ApplicationError;
    use crate::test_support::TestSecretRepository;

    #[derive(Default)]
    struct RecordingTtsRepository {
        requests: Mutex<Vec<TtsRequest>>,
    }

    #[async_trait]
    impl TtsRepository for RecordingTtsRepository {
        async fn handle(&self, request: TtsRequest) -> Result<TtsRouteResponse, DomainError> {
            self.requests.lock().unwrap().push(request);
            Ok(TtsRouteResponse::text(200, "ok"))
        }
    }

    fn decode_body(body_base64: &str) -> String {
        let bytes = BASE64_STANDARD.decode(body_base64).expect("valid base64");
        String::from_utf8(bytes).expect("utf-8 body")
    }

    #[test]
    fn minimax_pitch_accepts_integers_without_policy_range() {
        assert_eq!(minimax_pitch(&json!({ "pitch": 0.0 })), Some(0));
        assert_eq!(minimax_pitch(&json!({ "pitch": "-12" })), Some(-12));
        assert_eq!(minimax_pitch(&json!({ "pitch": 13 })), Some(13));
        assert_eq!(minimax_pitch(&json!({ "pitch": 0.5 })), None);
    }

    #[test]
    fn volcengine_endpoint_is_built_in_unless_the_page_names_another_address() {
        let user_endpoint = |endpoint: &str| {
            volcengine_user_endpoint(&json!({ "provider_endpoint": endpoint })).map(|endpoint| {
                endpoint
                    .map(String::from)
                    .map_err(|response| response.status)
            })
        };
        let other_path = "https://openspeech.bytedance.com/api/v3/tts/bidirection";

        assert_eq!(user_endpoint(""), None);
        assert_eq!(user_endpoint(VOLCENGINE_TTS_ENDPOINT), None);
        assert_eq!(user_endpoint(other_path), Some(Ok(other_path.to_string())));
        assert_eq!(user_endpoint("not a url"), Some(Err(400)));
    }

    #[tokio::test]
    async fn elevenlabs_voice_files_validates_data_urls_and_decodes_valid_payloads() {
        let repo = Arc::new(RecordingTtsRepository::default());
        let service = TtsService::new(
            repo.clone(),
            Arc::new(TestSecretRepository::active(
                SecretKeys::ELEVENLABS,
                "el-key",
            )),
        );

        let ok = service
            .handle_request(
                "speech/elevenlabs/voices/add".to_string(),
                json!({
                    "name": "Alice",
                    "files": ["data:audio/mpeg;base64,SGVsbG8="]
                }),
            )
            .await
            .unwrap();
        assert_eq!(ok.status, 200);
        {
            let requests = repo.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let TtsRequest::ElevenLabs(ElevenLabsTtsRequest::AddVoice { files, .. }) = &requests[0]
            else {
                panic!("expected ElevenLabs AddVoice request");
            };
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].mime_type, "audio/mpeg");
            assert_eq!(files[0].bytes, b"Hello");
        }

        // Omitting files succeeds with empty list.
        let empty = service
            .handle_request("speech/elevenlabs/voices/add".to_string(), json!({}))
            .await
            .unwrap();
        assert_eq!(empty.status, 200);
        assert_eq!(repo.requests.lock().unwrap().len(), 2);

        // Invalid shapes / prefixes / base64 payloads return HTTP 400 and never reach repo.
        for (body, expected_substr) in [
            (
                json!({ "files": "data:audio/mpeg;base64,SGVsbG8=" }),
                "must be an array",
            ),
            (json!({ "files": [123] }), "must be a base64 data URL"),
            (
                json!({ "files": ["https://example.com/voice.mp3"] }),
                "must be a base64 data URL",
            ),
            (
                json!({ "files": ["data:audio/mpeg,raw-text"] }),
                "must be a base64 data URL",
            ),
            (
                json!({ "files": ["data:audio/mpeg;base64,!!!not-base64!!!"] }),
                "not valid base64",
            ),
        ] {
            let resp = service
                .handle_request("speech/elevenlabs/voices/add".to_string(), body)
                .await
                .unwrap();
            assert_eq!(resp.status, 400);
            assert!(
                decode_body(&resp.body_base64).contains(expected_substr),
                "unexpected 400 body: {}",
                decode_body(&resp.body_base64)
            );
        }
        assert_eq!(repo.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn azure_region_enforces_host_label_validation() {
        let repo = Arc::new(RecordingTtsRepository::default());
        let service = TtsService::new(
            repo.clone(),
            Arc::new(TestSecretRepository::active(
                SecretKeys::AZURE_TTS,
                "azure-key",
            )),
        );

        let ok = service
            .handle_request("azure/list".to_string(), json!({ "region": " eastus2 " }))
            .await
            .unwrap();
        assert_eq!(ok.status, 200);
        assert!(matches!(
            &repo.requests.lock().unwrap()[0],
            TtsRequest::Azure(AzureTtsRequest::List { region, .. })
                if region.as_str() == "eastus2"
        ));

        for body in [
            json!({}),
            json!({ "region": "   " }),
            json!({ "region": "eastus.evil.example" }),
            json!({ "region": "eastus/path" }),
            json!({ "region": "-eastus" }),
            json!({ "region": "eastus-" }),
            json!({ "region": "user@evil" }),
            json!({ "region": "a".repeat(64) }),
        ] {
            let resp = service
                .handle_request("azure/list".to_string(), body.clone())
                .await
                .unwrap();
            assert_eq!(resp.status, 400, "body {body} must return 400");
        }
        assert_eq!(repo.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn minimax_api_host_enforces_dual_host_whitelist_and_rejects_non_finite_rate_volume() {
        let repo = Arc::new(RecordingTtsRepository::default());
        let service = TtsService::new(
            repo.clone(),
            Arc::new(TestSecretRepository::from_active_pairs(&[
                (SecretKeys::MINIMAX, "mm-key"),
                (SecretKeys::OPENAI, "oa-key"),
            ])),
        );

        // Dual-host whitelist: omitted defaults to global, both hosts (with/without trailing slash) pass.
        for (api_host, expected_host) in [
            (None, MINIMAX_API_HOST),
            (Some(MINIMAX_API_HOST), MINIMAX_API_HOST),
            (Some("https://api.minimax.io/"), MINIMAX_API_HOST),
            (Some(MINIMAX_API_HOST_CN), MINIMAX_API_HOST_CN),
            (Some("https://api.minimaxi.com/"), MINIMAX_API_HOST_CN),
        ] {
            let mut body = json!({ "text": "hello", "voiceId": "v1" });
            if let Some(host) = api_host {
                body["apiHost"] = json!(host);
            }
            let resp = service
                .handle_request("minimax/generate-voice".to_string(), body)
                .await
                .unwrap();
            assert_eq!(resp.status, 200);
            assert!(matches!(
                repo.requests.lock().unwrap().last(),
                Some(TtsRequest::MinimaxGenerate { request }) if request.api_host == expected_host
            ));
        }

        let before = repo.requests.lock().unwrap().len();
        for bad_host in [
            "https://evil.example.com",
            "http://api.minimax.io",
            "https://api.minimax.io/v1",
        ] {
            let resp = service
                .handle_request(
                    "minimax/generate-voice".to_string(),
                    json!({ "text": "hello", "voiceId": "v1", "apiHost": bad_host }),
                )
                .await
                .unwrap();
            assert_eq!(resp.status, 400, "host {bad_host} must be rejected");
            let parsed: Value = serde_json::from_str(&decode_body(&resp.body_base64)).unwrap();
            assert!(
                parsed["error"]
                    .as_str()
                    .unwrap()
                    .contains("Unsupported MiniMax API host")
            );
        }

        // Non-finite speed, volume, and pitch must be rejected with HTTP 400 on MiniMax.
        for (field, value) in [
            ("speed", json!("NaN")),
            ("speed", json!("Infinity")),
            ("speed", json!("-Infinity")),
            ("speed", json!("fast")),
            ("volume", json!("NaN")),
            ("volume", json!("Infinity")),
            ("volume", json!("-Infinity")),
            ("volume", json!("loud")),
            ("pitch", json!("NaN")),
            ("pitch", json!("Infinity")),
        ] {
            let mut body = json!({ "text": "hello", "voiceId": "v1" });
            body[field] = value.clone();
            let resp = service
                .handle_request("minimax/generate-voice".to_string(), body)
                .await
                .unwrap();
            assert_eq!(resp.status, 400, "MiniMax {field}={value} must be rejected");
        }
        assert_eq!(repo.requests.lock().unwrap().len(), before);

        // OpenAI speed also guards against non-finite values by falling back to 1.0.
        let resp = service
            .handle_request(
                "openai/generate-voice".to_string(),
                json!({ "text": "hi", "speed": "Infinity" }),
            )
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        assert!(matches!(
            repo.requests.lock().unwrap().last(),
            Some(TtsRequest::OpenAi(OpenAiTtsRequest::Generate { speed, .. }))
                if (*speed - 1.0).abs() < f64::EPSILON
        ));
    }

    #[tokio::test]
    async fn gemini_reverse_proxy_validates_http_endpoint_and_uses_proxy_or_builtin_path() {
        let repo = Arc::new(RecordingTtsRepository::default());
        let service = TtsService::new(
            repo.clone(),
            Arc::new(TestSecretRepository::active(
                SecretKeys::MAKERSUITE,
                "gemini-key",
            )),
        );

        // Valid reverse proxy normalizes trailing slash and marks user_configured_endpoint = true.
        let proxy_body = json!({
            "text": "hello",
            "voice": "Kore",
            "model": "gemini-2.5-flash-preview-tts",
            "reverse_proxy": "https://proxy.example.com/v1/",
            "proxy_password": "pw"
        });
        assert_eq!(
            service
                .resolve_user_endpoint("google/generate-native-tts", &proxy_body)
                .map(String::from),
            Some("https://proxy.example.com/v1".to_string())
        );
        let ok = service
            .handle_request("google/generate-native-tts".to_string(), proxy_body)
            .await
            .unwrap();
        assert_eq!(ok.status, 200);
        assert!(matches!(
            &repo.requests.lock().unwrap()[0],
            TtsRequest::GoogleGemini(GoogleGeminiTtsRequest::Generate {
                base_url,
                user_configured_endpoint: true,
                api_key,
                ..
            }) if base_url == "https://proxy.example.com/v1" && api_key == "pw"
        ));

        // Without reverse_proxy, falls back to GOOGLE_AI_STUDIO_API with stored MAKERSUITE key.
        let builtin_body = json!({
            "text": "hello",
            "voice": "Kore",
            "model": "gemini-2.5-flash-preview-tts"
        });
        assert!(
            service
                .resolve_user_endpoint("google/generate-native-tts", &builtin_body)
                .is_none()
        );
        let ok = service
            .handle_request("google/generate-native-tts".to_string(), builtin_body)
            .await
            .unwrap();
        assert_eq!(ok.status, 200);
        assert!(matches!(
            &repo.requests.lock().unwrap()[1],
            TtsRequest::GoogleGemini(GoogleGeminiTtsRequest::Generate {
                base_url,
                user_configured_endpoint: false,
                api_key,
                ..
            }) if base_url == GOOGLE_AI_STUDIO_API && api_key == "gemini-key"
        ));

        // Invalid reverse proxies return HTTP 400 JSON error and resolve_user_endpoint returns None.
        for bad_proxy in [
            "ftp://proxy.example.com/v1",
            "file:///etc/passwd",
            "https://user:secret@proxy.example.com/v1",
            "https://proxy.example.com/v1?x=1",
            "https://proxy.example.com/v1#frag",
            "not a url",
        ] {
            let body = json!({
                "text": "hello",
                "voice": "Kore",
                "model": "gemini-2.5-flash-preview-tts",
                "reverse_proxy": bad_proxy
            });
            assert!(
                service
                    .resolve_user_endpoint("google/generate-native-tts", &body)
                    .is_none()
            );
            let resp = service
                .handle_request("google/generate-native-tts".to_string(), body)
                .await
                .unwrap();
            assert_eq!(resp.status, 400, "reverse_proxy {bad_proxy} must fail");
        }
        assert_eq!(repo.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn retired_tts_routes_fail_fast_with_validation_errors_and_unknown_returns_not_found() {
        let repo = Arc::new(RecordingTtsRepository::default());
        let service = TtsService::new(
            repo.clone(),
            Arc::new(TestSecretRepository::with_entries(&[])),
        );

        for (route, expected_vendor) in [
            ("google/list-voices", "Google Translate scraper"),
            ("/Google/Generate-Voice/", "Google Translate scraper"),
            ("novelai/generate-voice", "NovelAI"),
            ("speech/pollinations/voices", "Pollinations"),
            ("speech/pollinations/generate", "Pollinations"),
        ] {
            let err = service
                .handle_request(route.to_string(), json!({}))
                .await
                .expect_err(&format!("retired route {route} must error"));
            assert!(
                matches!(
                    err,
                    ApplicationError::ValidationError(ref msg)
                        if msg.contains("has been retired") && msg.contains(expected_vendor)
                ),
                "unexpected error for {route}: {err:?}"
            );
        }

        let err = service
            .handle_request("unknown/provider".to_string(), json!({}))
            .await
            .expect_err("unknown route must return NotFound");
        assert!(matches!(err, ApplicationError::NotFound(_)));
        assert!(repo.requests.lock().unwrap().is_empty());
    }
}
