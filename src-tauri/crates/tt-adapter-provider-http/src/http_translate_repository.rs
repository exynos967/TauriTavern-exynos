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
            TranslateRequest::Google { text, lang } => translate_google(client, text, lang).await,
            TranslateRequest::Libre {
                url,
                api_key,
                text,
                lang,
            } => translate_libre(client, url, api_key, text, lang).await,
            TranslateRequest::Lingva {
                base_url,
                text,
                lang,
                ..
            } => translate_lingva(client, base_url, text, lang).await,
            TranslateRequest::Deepl {
                endpoint,
                auth_key,
                text,
                lang,
            } => translate_deepl(client, endpoint.url(), auth_key, text, lang).await,
            TranslateRequest::Deeplx {
                url, text, lang, ..
            } => translate_deeplx(client, url, text, lang).await,
            TranslateRequest::OneRing {
                url,
                text,
                from_lang,
                to_lang,
                ..
            } => translate_onering(client, url, text, from_lang, to_lang).await,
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
        }
        | TranslateRequest::OneRing {
            url,
            user_configured_endpoint: true,
            ..
        } => Some(url),
        TranslateRequest::Lingva {
            base_url,
            user_configured_endpoint: true,
            ..
        } => Some(base_url),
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

async fn translate_google(
    client: reqwest::Client,
    text: String,
    lang: String,
) -> Result<String, DomainError> {
    let request = client
        .get("https://translate.googleapis.com/translate_a/single")
        .query(&[
            ("client", "gtx"),
            ("sl", "auto"),
            ("tl", lang.as_str()),
            ("dt", "t"),
            ("q", text.as_str()),
        ]);

    parse_google_translation(send_json(request, "Google Translate").await?)
}

fn parse_google_translation(json: Value) -> Result<String, DomainError> {
    let Some(root) = json.as_array() else {
        return Err(DomainError::InternalError(
            "Google Translate response is not an array".to_string(),
        ));
    };

    let Some(segments) = root.first().and_then(|value| value.as_array()) else {
        return Err(DomainError::InternalError(
            "Google Translate response missing segments".to_string(),
        ));
    };

    let mut result = String::new();
    for segment in segments {
        let Some(translated) = segment.get(0).and_then(|value| value.as_str()) else {
            continue;
        };
        result.push_str(translated);
    }

    if result.is_empty() {
        return Err(DomainError::InternalError(
            "Google Translate response missing translation text".to_string(),
        ));
    }

    Ok(result)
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

async fn translate_lingva(
    client: reqwest::Client,
    base_url: Url,
    text: String,
    lang: String,
) -> Result<String, DomainError> {
    let mut url = base_url;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| DomainError::InvalidData("Lingva URL cannot be a base".to_string()))?;
        segments.push("auto");
        segments.push(lang.as_str());
        segments.push(text.as_str());
    }

    send_json_field(client.get(url), "Lingva", "translation", |json| {
        json.get("translation").and_then(Value::as_str)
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

async fn translate_onering(
    client: reqwest::Client,
    url: Url,
    text: String,
    from_lang: String,
    to_lang: String,
) -> Result<String, DomainError> {
    let request = client.get(url).query(&[
        ("text", text.as_str()),
        ("from_lang", from_lang.as_str()),
        ("to_lang", to_lang.as_str()),
    ]);

    send_json_field(request, "OneRing", "result", |json| {
        json.get("result").and_then(Value::as_str)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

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
            TranslateRequest::Lingva {
                base_url: url(),
                user_configured_endpoint: true,
                text: "hello".into(),
                lang: "en".into(),
            },
            TranslateRequest::Deeplx {
                url: url(),
                user_configured_endpoint: true,
                text: "hello".into(),
                lang: "en".into(),
            },
            TranslateRequest::OneRing {
                url: url(),
                user_configured_endpoint: true,
                text: "hello".into(),
                from_lang: "zh".into(),
                to_lang: "en".into(),
            },
        ] {
            let error = repository.translate(request).await.unwrap_err();
            assert!(error.to_string().contains("requires approval"), "{error}");
        }
    }

    #[test]
    fn google_translation_parser_collects_segments() {
        let json = serde_json::json!([
            [
                ["Hello ", "你好", null, null, 1],
                ["world", "世界", null, null, 1]
            ],
            null,
            "zh-CN"
        ]);

        let translated = parse_google_translation(json).unwrap();
        assert_eq!(translated, "Hello world");
    }
}
