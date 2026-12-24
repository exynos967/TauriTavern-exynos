use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::multipart::{Form, Part};

use super::{bytes_response, send_with_retry};
use tt_domain::errors::DomainError;
use tt_domain::models::endpoint_url::append_endpoint_segments;
use tt_ports::repositories::tts_repository::{
    ElevenLabsTtsRequest, ElevenLabsVoiceFile, TtsRouteResponse,
};

const ELEVENLABS_API: &str = "https://api.elevenlabs.io/v1";

pub(super) async fn handle(
    client: reqwest::Client,
    request: ElevenLabsTtsRequest,
) -> Result<TtsRouteResponse, DomainError> {
    match request {
        ElevenLabsTtsRequest::Voices { api_key } => {
            get_json(client, api_key, "voices", "ElevenLabs voice list request").await
        }
        ElevenLabsTtsRequest::VoiceSettings { api_key } => {
            get_json(
                client,
                api_key,
                "voices/settings/default",
                "ElevenLabs voice settings request",
            )
            .await
        }
        ElevenLabsTtsRequest::Synthesize {
            api_key,
            voice_id,
            request,
        } => {
            let url = append_endpoint_segments(ELEVENLABS_API, &["text-to-speech", &voice_id])?;
            let response = send_with_retry(|| {
                client
                    .post(url.clone())
                    .header("xi-api-key", &api_key)
                    .header(ACCEPT, "*/*")
                    .header(CONTENT_TYPE, "application/json")
                    .json(&request)
            })
            .await?;
            bytes_response(response, "ElevenLabs synthesis request", "audio/mpeg", true).await
        }
        ElevenLabsTtsRequest::History { api_key } => {
            get_json(client, api_key, "history", "ElevenLabs history request").await
        }
        ElevenLabsTtsRequest::HistoryAudio {
            api_key,
            history_item_id,
        } => {
            let url =
                append_endpoint_segments(ELEVENLABS_API, &["history", &history_item_id, "audio"])?;
            let response = send_with_retry(|| {
                client
                    .get(url.clone())
                    .header("xi-api-key", &api_key)
                    .header(ACCEPT, "*/*")
            })
            .await?;
            bytes_response(
                response,
                "ElevenLabs history audio request",
                "audio/mpeg",
                true,
            )
            .await
        }
        ElevenLabsTtsRequest::AddVoice {
            api_key,
            name,
            description,
            labels,
            files,
        } => add_voice(client, api_key, name, description, labels, files).await,
    }
}

async fn get_json(
    client: reqwest::Client,
    api_key: String,
    path: &str,
    label: &str,
) -> Result<TtsRouteResponse, DomainError> {
    let url = format!("{ELEVENLABS_API}/{path}");
    let response = send_with_retry(|| {
        client
            .get(&url)
            .header("xi-api-key", &api_key)
            .header(ACCEPT, "application/json")
    })
    .await?;
    bytes_response(response, label, "application/json; charset=utf-8", false).await
}

async fn add_voice(
    client: reqwest::Client,
    api_key: String,
    name: String,
    description: String,
    labels: String,
    files: Vec<ElevenLabsVoiceFile>,
) -> Result<TtsRouteResponse, DomainError> {
    let files = prepare_files(files)?;
    let response = send_with_retry(|| {
        let form = files.iter().enumerate().fold(
            Form::new()
                .text("name", name.clone())
                .text("description", description.clone())
                .text("labels", labels.clone()),
            |form, (index, file)| {
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, file.content_type.clone());
                form.part(
                    "files",
                    Part::bytes(file.bytes.clone())
                        .file_name(format!("audio-{index}.{}", file.extension))
                        .headers(headers),
                )
            },
        );
        client
            .post(format!("{ELEVENLABS_API}/voices/add"))
            .header("xi-api-key", &api_key)
            .header(ACCEPT, "application/json")
            .multipart(form)
    })
    .await?;

    bytes_response(
        response,
        "ElevenLabs voice upload request",
        "application/json; charset=utf-8",
        false,
    )
    .await
}

struct PreparedFile {
    content_type: HeaderValue,
    extension: String,
    bytes: Vec<u8>,
}

fn prepare_files(files: Vec<ElevenLabsVoiceFile>) -> Result<Vec<PreparedFile>, DomainError> {
    files
        .into_iter()
        .map(|file| {
            let content_type = HeaderValue::from_str(&file.mime_type).map_err(|error| {
                DomainError::InvalidData(format!(
                    "ElevenLabs voice file MIME type is invalid: {error}"
                ))
            })?;
            let extension = match file.mime_type.as_str() {
                "audio/mpeg" => "mp3".to_string(),
                "audio/x-m4a" | "audio/mp4" => "m4a".to_string(),
                mime_type => mime_type
                    .split_once('/')
                    .map(|(_, subtype)| subtype.split('+').next().unwrap_or("wav"))
                    .unwrap_or("wav")
                    .to_string(),
            };
            Ok(PreparedFile {
                content_type,
                extension,
                bytes: file.bytes,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{handle, prepare_files};
    use tt_domain::errors::DomainError;
    use tt_ports::repositories::tts_repository::{ElevenLabsTtsRequest, ElevenLabsVoiceFile};

    #[test]
    fn maps_mime_types_to_extensions_and_preserves_content_type_and_bytes() {
        let cases = [
            ("audio/mpeg", "mp3", vec![1_u8, 2]),
            ("audio/x-m4a", "m4a", vec![3, 4]),
            ("audio/mp4", "m4a", vec![5, 6]),
            ("audio/wav", "wav", vec![7, 8]),
            ("audio/ogg", "ogg", vec![9, 10]),
            ("audio/flac", "flac", vec![11, 12]),
            ("audio/webm+opus", "webm", vec![13, 14]),
            ("custom-audio", "wav", vec![15, 16]),
        ];

        let prepared = prepare_files(
            cases
                .iter()
                .map(|(mime, _, bytes)| ElevenLabsVoiceFile {
                    mime_type: (*mime).to_string(),
                    bytes: bytes.clone(),
                })
                .collect(),
        )
        .unwrap();

        assert_eq!(prepared.len(), cases.len());
        for (file, (expected_mime, expected_ext, expected_bytes)) in prepared.iter().zip(cases) {
            assert_eq!(file.content_type.to_str().unwrap(), expected_mime);
            assert_eq!(file.extension, expected_ext, "mime={expected_mime}");
            assert_eq!(file.bytes, expected_bytes);
        }
    }

    #[tokio::test]
    async fn rejects_crlf_and_control_characters_in_voice_file_mime_type() {
        for invalid_mime in [
            "audio/mpeg\r\nX-Injected: yes",
            "audio/wav\nX-Injected: yes",
            "audio/wav\rX-Injected: yes",
            "audio/wav\0evil",
        ] {
            let error = prepare_files(vec![ElevenLabsVoiceFile {
                mime_type: invalid_mime.to_string(),
                bytes: vec![1, 2, 3],
            }])
            .err()
            .expect("CRLF/control MIME type must be rejected");
            assert!(
                matches!(&error, DomainError::InvalidData(message) if message.contains("MIME type is invalid")),
                "mime={invalid_mime:?}, error={error}"
            );
        }

        // Also ensure handle(AddVoice) rejects before attempting any outbound HTTP call.
        let error = handle(
            reqwest::Client::new(),
            ElevenLabsTtsRequest::AddVoice {
                api_key: "key".to_string(),
                name: "voice".to_string(),
                description: "desc".to_string(),
                labels: "{}".to_string(),
                files: vec![ElevenLabsVoiceFile {
                    mime_type: "audio/mpeg\r\nX-Evil: 1".to_string(),
                    bytes: vec![0xaa, 0xbb],
                }],
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, DomainError::InvalidData(message) if message.contains("MIME type is invalid")),
            "unexpected error: {error}"
        );
    }
}
