use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};

use super::{parse_upstream_error_message, send_with_retry};
use crate::endpoint_url::append_google_api_path;
use tt_adapter_http::upstream;
use tt_domain::errors::DomainError;
use tt_ports::repositories::tts_repository::{GoogleGeminiTtsRequest, TtsRouteResponse};

const GOOGLE_NATIVE_VOICES: &[(&str, &str)] = &[
    ("Zephyr", "Bright"),
    ("Puck", "Upbeat"),
    ("Charon", "Informative"),
    ("Kore", "Firm"),
    ("Fenrir", "Excitable"),
    ("Leda", "Youthful"),
    ("Orus", "Firm"),
    ("Aoede", "Breezy"),
    ("Callirhoe", "Easy-going"),
    ("Autonoe", "Bright"),
    ("Enceladus", "Breathy"),
    ("Iapetus", "Clear"),
    ("Umbriel", "Easy-going"),
    ("Algieba", "Smooth"),
    ("Despina", "Smooth"),
    ("Erinome", "Clear"),
    ("Algenib", "Gravelly"),
    ("Rasalgethi", "Informative"),
    ("Laomedeia", "Upbeat"),
    ("Achernar", "Soft"),
    ("Alnilam", "Firm"),
    ("Schedar", "Even"),
    ("Gacrux", "Mature"),
    ("Pulcherrima", "Forward"),
    ("Achird", "Friendly"),
    ("Zubenelgenubi", "Casual"),
    ("Vindemiatrix", "Gentle"),
    ("Sadachbia", "Lively"),
    ("Sadaltager", "Knowledgeable"),
    ("Sulafat", "Warm"),
];

pub(super) async fn handle_gemini(
    client: reqwest::Client,
    request: GoogleGeminiTtsRequest,
) -> Result<TtsRouteResponse, DomainError> {
    match request {
        GoogleGeminiTtsRequest::ListVoices => {
            let voices = GOOGLE_NATIVE_VOICES
                .iter()
                .map(|(name, description)| {
                    json!({
                        "name": name,
                        "voice_id": name,
                        "lang": "en-US",
                        "description": description,
                    })
                })
                .collect::<Vec<_>>();
            Ok(TtsRouteResponse::bytes(
                200,
                "application/json; charset=utf-8",
                serde_json::to_vec(&json!({ "voices": voices })).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Google TTS voice list response encode failed: {error}"
                    ))
                })?,
            ))
        }
        GoogleGeminiTtsRequest::Generate {
            text,
            voice,
            model,
            base_url,
            api_key,
            ..
        } => generate_gemini(client, text, voice, model, base_url, api_key).await,
    }
}

async fn generate_gemini(
    client: reqwest::Client,
    text: String,
    voice: String,
    model: String,
    base_url: String,
    api_key: String,
) -> Result<TtsRouteResponse, DomainError> {
    let payload = json!({
        "contents": [{
            "role": "user",
            "parts": [{ "text": text }],
        }],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {
                    "prebuiltVoiceConfig": {
                        "voiceName": voice,
                    },
                },
            },
        },
        "safetySettings": safety_settings(),
    });

    let url = append_google_api_path(
        &base_url,
        "v1beta",
        &format!("models/{model}:generateContent"),
    )?;
    let response = send_with_retry(|| {
        client
            .post(url.clone())
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .header("x-goog-api-key", &api_key)
            .json(&payload)
    })
    .await?;
    if !response.status().is_success() {
        return gemini_error_response(response).await;
    }
    let payload: Value =
        serde_json::from_slice(&upstream::read_body(response).await?).map_err(|error| {
            DomainError::InternalError(format!("Google TTS response is not valid JSON: {error}"))
        })?;
    let inline_data = payload
        .get("candidates")
        .and_then(|value| value.get(0))
        .and_then(|value| value.get("content"))
        .and_then(|value| value.get("parts"))
        .and_then(|value| value.get(0))
        .and_then(|value| value.get("inlineData"))
        .ok_or_else(|| {
            DomainError::InternalError("Google TTS response did not include audio data".to_string())
        })?;
    let encoded = inline_data
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            DomainError::InternalError("Google TTS response did not include audio data".to_string())
        })?;
    let mime_type = inline_data
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    let audio = BASE64_STANDARD.decode(encoded).map_err(|error| {
        DomainError::InternalError(format!("Google TTS audio is not valid base64: {error}"))
    })?;
    if mime_type.to_ascii_lowercase().contains("audio/l16") {
        let sample_rate = mime_type
            .split(';')
            .find_map(|part| part.trim().strip_prefix("rate="))
            .and_then(|rate| rate.parse::<u32>().ok())
            .unwrap_or(24_000);
        return Ok(TtsRouteResponse::bytes(
            200,
            "audio/wav",
            wav_from_pcm(&audio, sample_rate),
        ));
    }
    Ok(TtsRouteResponse::bytes(200, mime_type, audio))
}

async fn gemini_error_response(
    response: reqwest::Response,
) -> Result<TtsRouteResponse, DomainError> {
    let status = response.status().as_u16();
    let bytes = upstream::read_body(response).await?;
    Ok(TtsRouteResponse::json_error(
        status,
        parse_upstream_error_message(&bytes, "Google TTS request failed"),
    ))
}

fn safety_settings() -> Vec<Value> {
    [
        "HARM_CATEGORY_HARASSMENT",
        "HARM_CATEGORY_HATE_SPEECH",
        "HARM_CATEGORY_SEXUALLY_EXPLICIT",
        "HARM_CATEGORY_DANGEROUS_CONTENT",
        "HARM_CATEGORY_CIVIC_INTEGRITY",
    ]
    .into_iter()
    .map(|category| json!({ "category": category, "threshold": "OFF" }))
    .collect()
}

fn wav_from_pcm(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_size = pcm.len() as u32;
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_size).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_size.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

#[cfg(test)]
mod tests {
    use super::wav_from_pcm;

    #[test]
    fn wraps_google_l16_pcm_in_a_wav_header() {
        let wav = wav_from_pcm(&[1, 2, 3, 4], 24_000);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 24_000);
        assert_eq!(&wav[44..], [1, 2, 3, 4]);
    }
}
