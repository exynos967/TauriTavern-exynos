use std::sync::Arc;

use async_trait::async_trait;
use reqwest::RequestBuilder;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::Value;
use url::Url;

use tt_adapter_http::{HttpClientPool, HttpClientProfile, upstream};
use tt_domain::errors::DomainError;
use tt_ports::repositories::translate_repository::{TranslateRepository, TranslateRequest};

pub struct HttpTranslateRepository {
    http_clients: Arc<HttpClientPool>,
}

impl HttpTranslateRepository {
    pub fn new(http_clients: Arc<HttpClientPool>) -> Self {
        Self { http_clients }
    }
}

#[async_trait]
impl TranslateRepository for HttpTranslateRepository {
    async fn translate(&self, request: TranslateRequest) -> Result<String, DomainError> {
        let client = match user_endpoint(&request) {
            Some(url) => self
                .http_clients
                .user_endpoint_client(HttpClientProfile::Translation, url.as_str())?,
            None => self.http_clients.client(HttpClientProfile::Translation)?,
        };
        match request {
            TranslateRequest::Google { .. } => Err(DomainError::InvalidData(
                "Google Translate scraper backend has been retired; use DeepL, LibreTranslate, or DeepLX."
                    .to_string(),
            )),
            TranslateRequest::Lingva { .. } => Err(DomainError::InvalidData(
                "Lingva scraper backend has been retired; use DeepL, LibreTranslate, or DeepLX."
                    .to_string(),
            )),
            TranslateRequest::OneRing { .. } => Err(DomainError::InvalidData(
                "OneRing legacy translation backend has been retired; use DeepL, LibreTranslate, or DeepLX."
                    .to_string(),
            )),
            TranslateRequest::Libre {
                url,
                api_key,
                text,
                lang,
            } => translate_libre(client, url, api_key, text, lang).await,
            TranslateRequest::Deepl {
                endpoint,
                auth_key,
                text,
                lang,
            } => translate_deepl(client, endpoint.url(), auth_key, text, lang).await,
            TranslateRequest::Deeplx {
                url, text, lang, ..
            } => translate_deeplx(client, url, text, lang).await,
        }
    }
}

fn user_endpoint(request: &TranslateRequest) -> Option<&Url> {
    match request {
        TranslateRequest::Libre { url, .. }
        | TranslateRequest::Deeplx {
            url,
            user_configured_endpoint: true,
            ..
        } => Some(url),
        _ => None,
    }
}

async fn send_json(request: RequestBuilder, provider: &str) -> Result<Value, DomainError> {
    let response = request
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(upstream::request_failure)?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(DomainError::InternalError(format!(
            "{provider} error: HTTP {status} {body}"
        )));
    }

    serde_json::from_slice(&upstream::read_body(response).await?).map_err(|error| {
        DomainError::InternalError(format!("{provider} response is not valid JSON: {error}"))
    })
}

async fn send_json_field(
    request: RequestBuilder,
    provider: &str,
    field: &str,
    extract: impl FnOnce(&Value) -> Option<&str>,
) -> Result<String, DomainError> {
    let json = send_json(request, provider).await?;
    extract(&json)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| DomainError::InternalError(format!("{provider} response missing {field}")))
}

async fn translate_libre(
    client: reqwest::Client,
    url: Url,
    api_key: Option<String>,
    text: String,
    lang: String,
) -> Result<String, DomainError> {
    let mut payload = serde_json::json!({
        "q": text,
        "source": "auto",
        "target": lang,
        "format": "text",
    });

    if let Some(key) = api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        payload["api_key"] = Value::String(key.to_string());
    }

    let request = client
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .json(&payload);

    send_json_field(request, "LibreTranslate", "translatedText", |json| {
        json.get("translatedText").and_then(Value::as_str)
    })
    .await
}

async fn translate_deepl(
    client: reqwest::Client,
    endpoint_url: &str,
    auth_key: String,
    text: String,
    lang: String,
) -> Result<String, DomainError> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("text", &text)
        .append_pair("target_lang", &lang)
        .finish();

    let request = client
        .post(endpoint_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(AUTHORIZATION, format!("DeepL-Auth-Key {auth_key}"))
        .body(body);

    send_json_field(request, "DeepL", "translations[0].text", |json| {
        json.get("translations")
            .and_then(Value::as_array)
            .and_then(|value| value.first())
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
    })
    .await
}

async fn translate_deeplx(
    client: reqwest::Client,
    url: Url,
    text: String,
    lang: String,
) -> Result<String, DomainError> {
    let request = client
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .json(&serde_json::json!({
            "text": text,
            "source_lang": "auto",
            "target_lang": lang,
        }));

    send_json_field(request, "DeepLX", "data", |json| {
        json.get("data").and_then(Value::as_str)
    })
    .await
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use tt_domain::models::endpoint_url::http_origin;
    use tt_ports::settings::HttpClientPoolRuntime;

    #[tokio::test]
    async fn addresses_the_page_configured_need_approval() {
        let repository =
            HttpTranslateRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")));
        let url = || Url::parse("http://127.0.0.1:9/translate").unwrap();
        for request in [
            TranslateRequest::Libre {
                url: url(),
                api_key: Some("key".into()),
                text: "hello".into(),
                lang: "en".into(),
            },
            TranslateRequest::Deeplx {
                url: url(),
                user_configured_endpoint: true,
                text: "hello".into(),
                lang: "en".into(),
            },
        ] {
            let error = repository.translate(request).await.unwrap_err();
            assert!(error.to_string().contains("requires approval"), "{error}");
        }
    }

    #[tokio::test]
    async fn scraper_and_legacy_translate_backends_are_retired() {
        let repository =
            HttpTranslateRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")));
        let url = || Url::parse("http://127.0.0.1:9/translate").unwrap();
        for request in [
            TranslateRequest::Google {
                text: "hello".into(),
                lang: "en".into(),
            },
            TranslateRequest::Lingva {
                base_url: url(),
                user_configured_endpoint: false,
                text: "hello".into(),
                lang: "en".into(),
            },
            TranslateRequest::OneRing {
                url: url(),
                user_configured_endpoint: false,
                text: "hello".into(),
                from_lang: "zh".into(),
                to_lang: "en".into(),
            },
        ] {
            let error = repository.translate(request).await.unwrap_err();
            assert!(error.to_string().contains("has been retired"), "{error}");
        }
    }

    #[tokio::test]
    async fn translate_libre_sends_expected_payload_handles_api_key_and_parses_response() {
        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let repository = HttpTranslateRepository::new(Arc::clone(&pool));

        for (api_key, expected_api_key) in [
            (Some("  libre-secret  ".to_string()), Some("libre-secret")),
            (Some("   ".to_string()), None),
            (None, None),
        ] {
            let (url, server) = spawn_json_response(
                200,
                "application/json",
                r#"{"translatedText":"你好世界"}"#.as_bytes().to_vec(),
            )
            .await;
            let parsed_url: Url = format!("{url}/translate").parse().unwrap();
            pool.allow_user_endpoints(&[http_origin(&parsed_url).unwrap()]);

            let translated = repository
                .translate(TranslateRequest::Libre {
                    url: parsed_url,
                    api_key,
                    text: "Hello world".to_string(),
                    lang: "zh".to_string(),
                })
                .await
                .unwrap();
            let request = server.await.unwrap();
            let body: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();

            assert_eq!(translated, "你好世界");
            assert!(request.starts_with("POST /translate HTTP/1.1"));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("accept: application/json")
            );
            assert_eq!(body["q"], "Hello world");
            assert_eq!(body["source"], "auto");
            assert_eq!(body["target"], "zh");
            assert_eq!(body["format"], "text");
            assert_eq!(
                body.get("api_key").and_then(Value::as_str),
                expected_api_key
            );
        }
    }

    #[tokio::test]
    async fn translate_libre_rejects_missing_empty_invalid_json_and_http_errors() {
        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let repository = HttpTranslateRepository::new(Arc::clone(&pool));

        for (status, body, expected_snippet) in [
            (
                200,
                br#"{"translatedText":""}"#.to_vec(),
                "missing translatedText",
            ),
            (
                200,
                br#"{"other":"value"}"#.to_vec(),
                "missing translatedText",
            ),
            (200, b"not-json".to_vec(), "not valid JSON"),
            (400, b"unsupported target language".to_vec(), "HTTP 400"),
        ] {
            let (url, server) = spawn_json_response(status, "application/json", body).await;
            let parsed_url: Url = format!("{url}/translate").parse().unwrap();
            pool.allow_user_endpoints(&[http_origin(&parsed_url).unwrap()]);

            let error = repository
                .translate(TranslateRequest::Libre {
                    url: parsed_url,
                    api_key: None,
                    text: "Hello".to_string(),
                    lang: "zh".to_string(),
                })
                .await
                .unwrap_err();
            server.await.unwrap();

            assert!(
                matches!(&error, DomainError::InternalError(message) if message.contains("LibreTranslate") && message.contains(expected_snippet)),
                "unexpected error: {error}"
            );
        }
    }

    #[tokio::test]
    async fn translate_deeplx_parses_response_and_respects_user_configured_endpoint_flag() {
        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let repository = HttpTranslateRepository::new(Arc::clone(&pool));

        // Built-in DeepLX endpoint (user_configured_endpoint: false) bypasses user-endpoint grant.
        let (url, server) = spawn_json_response(
            200,
            "application/json",
            r#"{"code":200,"data":"こんにちは"}"#.as_bytes().to_vec(),
        )
        .await;
        let parsed_url: Url = format!("{url}/translate").parse().unwrap();
        let translated = repository
            .translate(TranslateRequest::Deeplx {
                url: parsed_url,
                user_configured_endpoint: false,
                text: "Hello".to_string(),
                lang: "JA".to_string(),
            })
            .await
            .unwrap();
        let request = server.await.unwrap();
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();

        assert_eq!(translated, "こんにちは");
        assert_eq!(body["text"], "Hello");
        assert_eq!(body["source_lang"], "auto");
        assert_eq!(body["target_lang"], "JA");

        // User-configured DeepLX endpoint works once approved and rejects malformed/error responses.
        for (status, response_body, expected_snippet) in [
            (200, br#"{"code":200,"data":""}"#.to_vec(), "missing data"),
            (200, br#"{"code":200}"#.to_vec(), "missing data"),
            (200, b"{broken".to_vec(), "not valid JSON"),
            (502, b"gateway failure".to_vec(), "HTTP 502"),
        ] {
            let (url, server) =
                spawn_json_response(status, "application/json", response_body).await;
            let parsed_url: Url = format!("{url}/translate").parse().unwrap();
            pool.allow_user_endpoints(&[http_origin(&parsed_url).unwrap()]);

            let error = repository
                .translate(TranslateRequest::Deeplx {
                    url: parsed_url,
                    user_configured_endpoint: true,
                    text: "Hello".to_string(),
                    lang: "ZH".to_string(),
                })
                .await
                .unwrap_err();
            server.await.unwrap();

            assert!(
                matches!(&error, DomainError::InternalError(message) if message.contains("DeepLX") && message.contains(expected_snippet)),
                "unexpected error: {error}"
            );
        }
    }

    #[tokio::test]
    async fn translate_deepl_sends_form_payload_auth_header_and_parses_first_translation() {
        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let client = pool.client(HttpClientProfile::Translation).unwrap();
        let (url, server) = spawn_json_response(
            200,
            "application/json",
            r#"{"translations":[{"detected_source_language":"EN","text":"你好 & 世界"}]}"#
                .as_bytes()
                .to_vec(),
        )
        .await;
        let endpoint = format!("{url}/v2/translate");

        let translated = translate_deepl(
            client.clone(),
            &endpoint,
            "deepl-key:fx".to_string(),
            "Hello & world".to_string(),
            "ZH".to_string(),
        )
        .await
        .unwrap();
        let request = server.await.unwrap();
        let lowered = request.to_ascii_lowercase();
        let body = request.split_once("\r\n\r\n").unwrap().1;

        assert_eq!(translated, "你好 & 世界");
        assert!(request.starts_with("POST /v2/translate HTTP/1.1"));
        assert!(lowered.contains("authorization: deepl-auth-key deepl-key:fx"));
        assert!(lowered.contains("content-type: application/x-www-form-urlencoded"));
        assert_eq!(body, "text=Hello+%26+world&target_lang=ZH");

        for (status, response_body, expected_snippet) in [
            (
                200,
                br#"{"translations":[]}"#.to_vec(),
                "missing translations[0].text",
            ),
            (
                200,
                br#"{"translations":[{"text":""}]}"#.to_vec(),
                "missing translations[0].text",
            ),
            (403, b"forbidden".to_vec(), "HTTP 403"),
        ] {
            let (url, server) =
                spawn_json_response(status, "application/json", response_body).await;
            let error = translate_deepl(
                client.clone(),
                &url,
                "key".to_string(),
                "Hello".to_string(),
                "ZH".to_string(),
            )
            .await
            .unwrap_err();
            server.await.unwrap();

            assert!(
                matches!(&error, DomainError::InternalError(message) if message.contains("DeepL") && message.contains(expected_snippet)),
                "unexpected error: {error}"
            );
        }

        // Also verify HttpTranslateRepository::translate(Deepl) routes Free/Pro through HttpClientPool
        // without requiring user-endpoint approval or making external connections.
        use tt_domain::models::settings::RequestProxySettings;
        use tt_ports::repositories::translate_repository::DeeplApiEndpoint;

        let repository = HttpTranslateRepository::new(Arc::clone(&pool));
        for (deepl_endpoint, expected_authority) in [
            (DeeplApiEndpoint::Free, "api-free.deepl.com:443"),
            (DeeplApiEndpoint::Pro, "api.deepl.com:443"),
        ] {
            let (proxy_url, proxy_server) =
                spawn_json_response(502, "text/plain", b"proxy blocked".to_vec()).await;
            pool.apply_request_proxy_settings(&RequestProxySettings {
                enabled: true,
                url: proxy_url,
                bypass: Vec::new(),
            })
            .unwrap();

            let _ = repository
                .translate(TranslateRequest::Deepl {
                    endpoint: deepl_endpoint,
                    auth_key: "key".to_string(),
                    text: "Hello".to_string(),
                    lang: "ZH".to_string(),
                })
                .await
                .unwrap_err();
            let request = proxy_server.await.unwrap();
            assert!(
                request.starts_with(&format!("CONNECT {expected_authority} HTTP/1.1")),
                "expected CONNECT to {expected_authority}, got: {request}"
            );
        }
    }

    async fn spawn_json_response(
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await;
            let response_head = format!(
                "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response_head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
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
            assert!(read > 0, "client closed connection before body");
            bytes.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8_lossy(&bytes[..expected_len]).to_string()
    }
}
