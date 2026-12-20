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
    use serde_json::json;

    use super::*;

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
}
