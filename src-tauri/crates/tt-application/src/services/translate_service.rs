use std::sync::Arc;

use serde_json::Value;
use url::Url;

use crate::errors::ApplicationError;
use tt_domain::models::secret::SecretKeys;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::translate_repository::{
    DeeplApiEndpoint, TranslateProvider, TranslateRepository, TranslateRequest,
};

const DEEPLX_DEFAULT_URL: &str = "http://127.0.0.1:1188/translate";

pub struct TranslateService {
    translate_repository: Arc<dyn TranslateRepository>,
    secret_repository: Arc<dyn SecretRepository>,
}

impl TranslateService {
    pub fn new(
        translate_repository: Arc<dyn TranslateRepository>,
        secret_repository: Arc<dyn SecretRepository>,
    ) -> Self {
        Self {
            translate_repository,
            secret_repository,
        }
    }

    pub async fn resolve_user_endpoint(
        &self,
        provider: &str,
    ) -> Result<Option<Url>, ApplicationError> {
        let provider = parse_provider(provider)?;
        ensure_provider_active(provider)?;
        self.configured_url(provider).await
    }

    pub async fn translate(&self, provider: &str, body: Value) -> Result<String, ApplicationError> {
        let provider = parse_provider(provider)?;
        ensure_provider_active(provider)?;

        let request = match provider {
            TranslateProvider::Libre => {
                let text = require_string(&body, "text")?;
                let lang = normalize_libre_lang(require_string(&body, "lang")?);
                let url = self.configured_url(provider).await?.ok_or_else(|| {
                    ApplicationError::ValidationError(
                        "LibreTranslate URL is not configured.".to_string(),
                    )
                })?;
                let api_key = self.read_optional_secret(SecretKeys::LIBRE).await?;
                TranslateRequest::Libre {
                    url,
                    api_key,
                    text,
                    lang,
                }
            }
            TranslateProvider::Deepl => {
                let text = require_string(&body, "text")?;
                let lang = normalize_deepl_lang(require_string(&body, "lang")?);
                let endpoint = parse_deepl_endpoint(&body)?;
                let key = self
                    .read_required_secret(SecretKeys::DEEPL, "No DeepL API key")
                    .await?;
                TranslateRequest::Deepl {
                    endpoint,
                    auth_key: key,
                    text,
                    lang,
                }
            }
            TranslateProvider::Deeplx => {
                let text = require_string(&body, "text")?;
                let lang = normalize_deeplx_lang(require_string(&body, "lang")?);
                let configured = self.configured_url(provider).await?;
                TranslateRequest::Deeplx {
                    user_configured_endpoint: configured.is_some(),
                    url: configured.unwrap_or_else(|| builtin_url(DEEPLX_DEFAULT_URL)),
                    text,
                    lang,
                }
            }
            TranslateProvider::Google | TranslateProvider::Lingva | TranslateProvider::OneRing => {
                unreachable!("retired translate providers are rejected before request assembly")
            }
        };

        Ok(self.translate_repository.translate(request).await?)
    }

    async fn configured_url(
        &self,
        provider: TranslateProvider,
    ) -> Result<Option<Url>, ApplicationError> {
        let (key, label) = match provider {
            TranslateProvider::Libre => (SecretKeys::LIBRE_URL, "LibreTranslate"),
            TranslateProvider::Deeplx => (SecretKeys::DEEPLX_URL, "DeepLX"),
            TranslateProvider::Deepl
            | TranslateProvider::Google
            | TranslateProvider::Lingva
            | TranslateProvider::OneRing => return Ok(None),
        };
        let Some(raw) = self
            .read_optional_secret(key)
            .await?
            .filter(|raw| !raw.trim().is_empty())
        else {
            return Ok(None);
        };
        Ok(Some(parse_url(&raw, label)?))
    }

    async fn read_optional_secret(&self, key: &str) -> Result<Option<String>, ApplicationError> {
        Ok(self.secret_repository.read_secret(key, None).await?)
    }

    async fn read_required_secret(
        &self,
        key: &str,
        message: &str,
    ) -> Result<String, ApplicationError> {
        let secret = self
            .secret_repository
            .read_secret(key, None)
            .await?
            .unwrap_or_default();
        if secret.trim().is_empty() {
            return Err(ApplicationError::ValidationError(message.to_string()));
        }

        Ok(secret)
    }
}

fn ensure_provider_active(provider: TranslateProvider) -> Result<(), ApplicationError> {
    let retired = match provider {
        TranslateProvider::Google => "Google Translate scraper",
        TranslateProvider::Lingva => "Lingva scraper",
        TranslateProvider::OneRing => "OneRing legacy translation",
        TranslateProvider::Libre | TranslateProvider::Deepl | TranslateProvider::Deeplx => {
            return Ok(());
        }
    };
    Err(ApplicationError::ValidationError(format!(
        "{retired} backend has been retired; use DeepL, LibreTranslate, or DeepLX."
    )))
}

fn parse_provider(raw: &str) -> Result<TranslateProvider, ApplicationError> {
    TranslateProvider::parse(raw)
        .ok_or_else(|| ApplicationError::NotFound(format!("Unsupported translate provider: {raw}")))
}

fn builtin_url(url: &str) -> Url {
    Url::parse(url).expect("built-in translation URLs are valid")
}

fn as_object(value: &Value) -> Result<&serde_json::Map<String, Value>, ApplicationError> {
    value.as_object().ok_or_else(|| {
        ApplicationError::ValidationError("Invalid request body: expected JSON object".to_string())
    })
}

fn require_string(body: &Value, key: &str) -> Result<String, ApplicationError> {
    let object = as_object(body)?;
    let Some(value) = object.get(key) else {
        return Err(ApplicationError::ValidationError(format!(
            "Missing required field: {key}"
        )));
    };
    let Some(text) = value.as_str() else {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid field type: {key} must be a string"
        )));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid field value: {key} cannot be empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn optional_string(body: &Value, key: &str) -> Option<String> {
    body.as_object()
        .and_then(|obj| obj.get(key))
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn parse_url(raw: &str, label: &str) -> Result<Url, ApplicationError> {
    Url::parse(raw.trim())
        .map_err(|error| ApplicationError::ValidationError(format!("Invalid {label} URL: {error}")))
}

fn normalize_libre_lang(lang: String) -> String {
    match lang.as_str() {
        "zh-CN" => "zh".to_string(),
        "zh-TW" => "zt".to_string(),
        "pt-BR" | "pt-PT" => "pt".to_string(),
        _ => lang,
    }
}

fn normalize_deepl_lang(lang: String) -> String {
    match lang.as_str() {
        "zh-CN" | "zh-TW" => "ZH".to_string(),
        _ => lang,
    }
}

fn normalize_deeplx_lang(lang: String) -> String {
    match lang.as_str() {
        "zh-CN" | "zh-TW" => "ZH".to_string(),
        _ => lang,
    }
}

fn parse_deepl_endpoint(body: &Value) -> Result<DeeplApiEndpoint, ApplicationError> {
    let Some(raw) = optional_string(body, "endpoint") else {
        return Ok(DeeplApiEndpoint::Free);
    };

    DeeplApiEndpoint::parse(&raw)
        .ok_or_else(|| ApplicationError::ValidationError(format!("Invalid DeepL endpoint: {raw}")))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use serde_json::json;
    use tt_domain::errors::DomainError;

    use super::*;
    use crate::test_support::TestSecretRepository;

    #[derive(Default)]
    struct RecordingTranslateRepo {
        requests: Mutex<Vec<TranslateRequest>>,
    }

    #[async_trait]
    impl TranslateRepository for RecordingTranslateRepo {
        async fn translate(&self, request: TranslateRequest) -> Result<String, DomainError> {
            self.requests.lock().unwrap().push(request);
            Ok("translated".to_string())
        }
    }

    #[test]
    fn deepl_endpoint_rejects_invalid_values() {
        let body = json!({ "text": "Hello", "lang": "en", "endpoint": "bogus" });
        let result = parse_deepl_endpoint(&body);
        assert!(matches!(
            result,
            Err(ApplicationError::ValidationError(message)) if message.contains("Invalid DeepL endpoint:")
        ));
    }

    #[test]
    fn scraper_and_legacy_translate_providers_are_rejected() {
        for provider in [
            TranslateProvider::Google,
            TranslateProvider::Lingva,
            TranslateProvider::OneRing,
        ] {
            let err = ensure_provider_active(provider).unwrap_err();
            assert!(
                err.to_string().contains("has been retired"),
                "{provider:?}: {err}"
            );
        }
        for provider in [
            TranslateProvider::Deepl,
            TranslateProvider::Libre,
            TranslateProvider::Deeplx,
        ] {
            ensure_provider_active(provider).expect("official/self-hosted provider stays active");
        }
    }

    #[tokio::test]
    async fn language_code_normalization_applies_provider_specific_mappings() {
        let repo = Arc::new(RecordingTranslateRepo::default());
        let secrets = Arc::new(TestSecretRepository::from_active_pairs(&[
            (
                SecretKeys::LIBRE_URL,
                "https://libre.example.test/translate",
            ),
            (SecretKeys::LIBRE, "libre-key"),
            (SecretKeys::DEEPL, "deepl-key"),
        ]));
        let service = TranslateService::new(repo.clone(), secrets);

        // LibreTranslate mappings: zh-CN -> zh, zh-TW -> zt, pt-BR/pt-PT -> pt, others pass through.
        for (input, expected) in [
            (" zh-CN ", "zh"),
            ("zh-TW", "zt"),
            ("pt-BR", "pt"),
            ("pt-PT", "pt"),
            ("ja", "ja"),
            ("en", "en"),
        ] {
            service
                .translate("libre", json!({ "text": " hi ", "lang": input }))
                .await
                .unwrap();
            assert!(matches!(
                repo.requests.lock().unwrap().last(),
                Some(TranslateRequest::Libre { text, lang, api_key, .. })
                    if text == "hi" && lang == expected && api_key.as_deref() == Some("libre-key")
            ));
        }

        // DeepL mappings: zh-CN / zh-TW -> ZH, others pass through (including pt-BR).
        for (input, expected) in [
            ("zh-CN", "ZH"),
            (" zh-TW ", "ZH"),
            ("pt-BR", "pt-BR"),
            ("EN-US", "EN-US"),
        ] {
            service
                .translate(
                    "deepl",
                    json!({ "text": "hi", "lang": input, "endpoint": "pro" }),
                )
                .await
                .unwrap();
            assert!(matches!(
                repo.requests.lock().unwrap().last(),
                Some(TranslateRequest::Deepl {
                    endpoint: DeeplApiEndpoint::Pro,
                    lang,
                    ..
                }) if lang == expected
            ));
        }

        // DeepLX mappings: zh-CN / zh-TW -> ZH, others pass through; defaults to built-in URL.
        for (input, expected) in [("zh-CN", "ZH"), ("zh-TW", "ZH"), ("fr", "fr")] {
            service
                .translate("deeplx", json!({ "text": "hi", "lang": input }))
                .await
                .unwrap();
            assert!(matches!(
                repo.requests.lock().unwrap().last(),
                Some(TranslateRequest::Deeplx {
                    user_configured_endpoint: false,
                    url,
                    lang,
                    ..
                }) if url.as_str() == DEEPLX_DEFAULT_URL && lang == expected
            ));
        }
    }

    #[tokio::test]
    async fn translate_validation_boundaries_enforce_body_secrets_urls_and_providers() {
        let repo = Arc::new(RecordingTranslateRepo::default());
        let empty_service = TranslateService::new(
            repo.clone(),
            Arc::new(TestSecretRepository::with_entries(&[])),
        );

        // Unknown provider -> NotFound across both entrypoints.
        assert!(matches!(
            empty_service.translate("unknown", json!({})).await,
            Err(ApplicationError::NotFound(_))
        ));
        assert!(matches!(
            empty_service.resolve_user_endpoint("unknown").await,
            Err(ApplicationError::NotFound(_))
        ));

        // Retired provider -> ValidationError on resolve_user_endpoint too.
        for retired in ["google", "lingva", "onering"] {
            assert!(matches!(
                empty_service.resolve_user_endpoint(retired).await,
                Err(ApplicationError::ValidationError(ref msg)) if msg.contains("has been retired")
            ));
            assert!(matches!(
                empty_service.translate(retired, json!({ "text": "hi", "lang": "en" })).await,
                Err(ApplicationError::ValidationError(ref msg)) if msg.contains("has been retired")
            ));
        }

        // Non-object body, missing fields, wrong types, whitespace-only values -> ValidationError.
        for bad_body in [
            json!([]),
            json!("string"),
            json!(null),
            json!({ "lang": "en" }),
            json!({ "text": "hi" }),
            json!({ "text": 123, "lang": "en" }),
            json!({ "text": "hi", "lang": true }),
            json!({ "text": "   ", "lang": "en" }),
            json!({ "text": "hi", "lang": "   " }),
        ] {
            let err = empty_service
                .translate("deeplx", bad_body.clone())
                .await
                .expect_err(&format!("invalid body {bad_body} must fail"));
            assert!(matches!(err, ApplicationError::ValidationError(_)));
        }

        // Missing LibreTranslate URL and missing DeepL API key fail fast.
        let err = empty_service
            .translate("libre", json!({ "text": "hi", "lang": "en" }))
            .await
            .expect_err("libre without URL must fail");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(ref msg) if msg.contains("LibreTranslate URL is not configured")
        ));

        let err = empty_service
            .translate("deepl", json!({ "text": "hi", "lang": "en" }))
            .await
            .expect_err("deepl without API key must fail");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(ref msg) if msg == "No DeepL API key"
        ));

        // Invalid configured URLs fail fast on resolve_user_endpoint & translate.
        let bad_url_service = TranslateService::new(
            repo.clone(),
            Arc::new(TestSecretRepository::from_active_pairs(&[
                (SecretKeys::LIBRE_URL, "not a url"),
                (SecretKeys::DEEPLX_URL, "://bad"),
                (SecretKeys::DEEPL, "   "),
            ])),
        );
        assert!(matches!(
            bad_url_service.resolve_user_endpoint("libre").await,
            Err(ApplicationError::ValidationError(ref msg)) if msg.contains("Invalid LibreTranslate URL:")
        ));
        assert!(matches!(
            bad_url_service.resolve_user_endpoint("deeplx").await,
            Err(ApplicationError::ValidationError(ref msg)) if msg.contains("Invalid DeepLX URL:")
        ));
        assert!(matches!(
            bad_url_service
                .translate("deepl", json!({ "text": "hi", "lang": "en" }))
                .await,
            Err(ApplicationError::ValidationError(ref msg)) if msg == "No DeepL API key"
        ));
        assert!(repo.requests.lock().unwrap().is_empty());

        // Configured DeepLX URL sets user_configured_endpoint = true and resolves via resolve_user_endpoint.
        let configured_deeplx = TranslateService::new(
            repo.clone(),
            Arc::new(TestSecretRepository::active(
                SecretKeys::DEEPLX_URL,
                "https://deeplx.example.test/translate",
            )),
        );
        assert_eq!(
            configured_deeplx
                .resolve_user_endpoint("deeplx")
                .await
                .unwrap()
                .map(String::from),
            Some("https://deeplx.example.test/translate".to_string())
        );
        assert_eq!(
            configured_deeplx
                .resolve_user_endpoint("deepl")
                .await
                .unwrap(),
            None
        );
        configured_deeplx
            .translate("deeplx", json!({ "text": "hi", "lang": "en" }))
            .await
            .unwrap();
        assert!(matches!(
            repo.requests.lock().unwrap().last(),
            Some(TranslateRequest::Deeplx {
                user_configured_endpoint: true,
                url,
                ..
            }) if url.as_str() == "https://deeplx.example.test/translate"
        ));
    }
}
