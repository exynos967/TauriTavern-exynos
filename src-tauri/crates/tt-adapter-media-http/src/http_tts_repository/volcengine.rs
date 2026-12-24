use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};

use super::{send_with_retry, upstream_error_response};
use tt_adapter_http::upstream;
use tt_domain::errors::DomainError;
use tt_ports::repositories::tts_repository::{TtsRouteResponse, VolcengineTtsRequest};

pub(super) async fn generate(
    client: reqwest::Client,
    request: VolcengineTtsRequest,
) -> Result<TtsRouteResponse, DomainError> {
    let VolcengineTtsRequest {
        app_id,
        access_key,
        provider_endpoint,
        resource_id,
        text,
        voice_speaker,
        speed,
        ..
    } = request;
    let payload = json!({
        "req_params": {
            "text": text,
            "speaker": voice_speaker,
            "audio_params": {
                "format": "mp3",
                "speech_rate": speed,
            },
            "additions": json!({
                "mute_cut_threshold": "400",
                "mute_cut_remain_ms": "1",
                "explicit_language": "crosslingual",
                "enable_language_detector": true,
                "disable_markdown_filter": true,
                "cache_config": {
                    "use_cache": true,
                    "text_type": 1,
                },
            }).to_string(),
        },
    });
    let response = send_with_retry(|| {
        client
            .post(&provider_endpoint)
            .header("X-Api-App-Id", &app_id)
            .header("X-Api-Access-Key", &access_key)
            .header("X-Api-Resource-Id", &resource_id)
            .header(ACCEPT, "*/*")
            .header(CONTENT_TYPE, "application/json")
            .json(&payload)
    })
    .await?;
    if !response.status().is_success() {
        return upstream_error_response(response, "Volcengine TTS request failed").await;
    }

    let endpoint = response.url().clone();
    let mut stream = response.bytes_stream();
    let mut pending = Vec::new();
    let mut audio = Vec::new();
    while let Some(chunk) = stream.next().await {
        pending
            .extend_from_slice(&chunk.map_err(|error| upstream::body_failure(error, &endpoint))?);
        while let Some(index) = pending.iter().position(|byte| *byte == b'\n') {
            let line = pending.drain(..=index).collect::<Vec<_>>();
            if let Err(message) = decode_line(&line[..line.len() - 1], &mut audio) {
                return Ok(TtsRouteResponse::text(502, message));
            }
        }
    }
    if let Err(message) = decode_line(&pending, &mut audio) {
        return Ok(TtsRouteResponse::text(502, message));
    }
    Ok(TtsRouteResponse::bytes(200, "audio/mpeg", audio))
}

fn decode_line(line: &[u8], audio: &mut Vec<u8>) -> Result<(), String> {
    let line = String::from_utf8_lossy(line);
    let line = line.trim();
    if line.is_empty() {
        return Ok(());
    }
    let payload: Value = serde_json::from_str(line)
        .map_err(|error| format!("Volcengine TTS stream line is invalid: {error}"))?;
    let code = payload
        .get("code")
        .and_then(Value::as_i64)
        .ok_or_else(|| "Volcengine TTS stream line did not include a status code".to_string())?;
    if !matches!(code, 0 | 20_000_000) {
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown error");
        return Err(format!(
            "Volcengine TTS stream failed with code {code}: {message}"
        ));
    }
    if let Some(data) = payload.get("data").and_then(Value::as_str) {
        audio.extend(
            BASE64_STANDARD
                .decode(data)
                .map_err(|error| format!("Volcengine TTS audio is not valid base64: {error}"))?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::super::HttpTtsRepository;
    use super::decode_line;
    use tt_adapter_http::HttpClientPool;
    use tt_domain::models::endpoint_url::http_origin;
    use tt_ports::repositories::tts_repository::{TtsRepository, TtsRequest, VolcengineTtsRequest};
    use tt_ports::settings::HttpClientPoolRuntime;

    #[test]
    fn decodes_volcengine_audio_lines() {
        let mut audio = Vec::new();
        decode_line(br#"{"code":20000000,"data":"AQI="}"#, &mut audio).unwrap();
        decode_line(br#"{"code":0,"data":"AwQ="}"#, &mut audio).unwrap();
        assert_eq!(audio, [1, 2, 3, 4]);

        assert_eq!(
            decode_line(
                br#"{"code":30000000,"message":"invalid voice"}"#,
                &mut audio
            )
            .unwrap_err(),
            "Volcengine TTS stream failed with code 30000000: invalid voice",
        );
    }

    #[tokio::test]
    async fn reassembles_fragmented_ndjson_chunks_including_unterminated_trailing_line() {
        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let repository = HttpTtsRepository::new(Arc::clone(&pool));
        let (endpoint, server) = spawn_chunked_response(vec![
            b"{\"code\":0,\"da".to_vec(),
            b"ta\":\"AQI=\"}\r\n\n{\"code\":0,\"data\":\"Aw".to_vec(),
            b"Q=\"}\n{\"code\":20000000}\n{\"code\":20000000,\"data\":\"B".to_vec(),
            b"QY=\"}".to_vec(),
        ])
        .await;
        let provider_endpoint = format!("{endpoint}/api/v3/tts/unidirectional");
        pool.allow_user_endpoints(&[http_origin(&provider_endpoint.parse().unwrap()).unwrap()]);

        let response = repository
            .handle(TtsRequest::Volcengine(volcengine_request(
                provider_endpoint,
                true,
            )))
            .await
            .unwrap();
        let request = server.await.unwrap();

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "audio/mpeg");
        assert_eq!(response.body, [1, 2, 3, 4, 5, 6]);

        let lowered = request.to_ascii_lowercase();
        assert!(lowered.contains("x-api-app-id: app-123"));
        assert!(lowered.contains("x-api-access-key: secret-key"));
        assert!(lowered.contains("x-api-resource-id: seed-tts-2.0"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["req_params"]["text"], "Hello Volcengine");
        assert_eq!(body["req_params"]["speaker"], "zh_female_test");
        assert_eq!(body["req_params"]["audio_params"]["speech_rate"], 10);
    }

    #[tokio::test]
    async fn reports_502_for_fragmented_utf8_stream_error_and_truncated_trailing_line() {
        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let repository = HttpTtsRepository::new(Arc::clone(&pool));

        // Split the 3-byte UTF-8 character '音' (\xe9\x9f\xb3) across HTTP chunk boundaries.
        let mut first = br#"{"code":0,"data":"AQI="}"#.to_vec();
        first.push(b'\n');
        first.extend_from_slice(br#"{"code":30000000,"message":""#);
        first.push(0xe9);
        let mut second = vec![0x9f, 0xb3];
        second.extend_from_slice("色不存在\"}\n".as_bytes());

        let (endpoint, server) = spawn_chunked_response(vec![first, second]).await;
        pool.allow_user_endpoints(&[http_origin(&endpoint.parse().unwrap()).unwrap()]);
        let response = repository
            .handle(TtsRequest::Volcengine(volcengine_request(endpoint, true)))
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(response.status, 502);
        assert_eq!(
            String::from_utf8(response.body).unwrap(),
            "Volcengine TTS stream failed with code 30000000: 音色不存在"
        );

        let (endpoint, server) = spawn_chunked_response(vec![
            b"{\"code\":0,\"data\":\"AQI=\"}\n{\"code\":0,".to_vec(),
            b"\"data\":\"truncated".to_vec(),
        ])
        .await;
        // Built-in endpoint (user_configured_endpoint: false) bypasses user-endpoint grants.
        let response = repository
            .handle(TtsRequest::Volcengine(volcengine_request(endpoint, false)))
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(response.status, 502);
        assert!(
            String::from_utf8(response.body)
                .unwrap()
                .contains("Volcengine TTS stream line is invalid")
        );
    }

    fn volcengine_request(
        provider_endpoint: String,
        user_configured_endpoint: bool,
    ) -> VolcengineTtsRequest {
        VolcengineTtsRequest {
            app_id: "app-123".to_string(),
            access_key: "secret-key".to_string(),
            provider_endpoint,
            user_configured_endpoint,
            resource_id: "seed-tts-2.0".to_string(),
            text: "Hello Volcengine".to_string(),
            voice_speaker: "zh_female_test".to_string(),
            speed: 10,
        }
    }

    async fn spawn_chunked_response(
        chunks: Vec<Vec<u8>>,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for chunk in chunks {
                let header = format!("{:x}\r\n", chunk.len());
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(&chunk).await.unwrap();
                stream.write_all(b"\r\n").await.unwrap();
                stream.flush().await.unwrap();
            }
            stream.write_all(b"0\r\n\r\n").await.unwrap();
            stream.flush().await.unwrap();
            request
        });
        (url, handle)
    }

    async fn read_http_request(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let header_end = loop {
            let mut buffer = [0_u8; 1024];
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0, "client closed connection before headers");
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break index;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]).to_string();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let expected_len = header_end + 4 + content_length;
        while bytes.len() < expected_len {
            let mut buffer = [0_u8; 1024];
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0, "client closed connection before full body");
            bytes.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8_lossy(&bytes[..expected_len]).to_string()
    }
}
