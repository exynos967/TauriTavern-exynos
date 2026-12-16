use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Client, StatusCode};
use serde_json::Value;

use tt_domain::errors::DomainError;
use tt_domain::models::workers_ai::WorkersAiAccount;

use crate::provider_response;

pub(crate) async fn fetch_workers_ai_models(
    client: &Client,
    api_key: &str,
    account: &WorkersAiAccount,
    task: &str,
    per_page: u16,
) -> Result<Vec<Value>, DomainError> {
    let mut url = account.ai_url("models/search")?;
    url.query_pairs_mut()
        .append_pair("task", task)
        .append_pair("per_page", &per_page.to_string());

    let request = client
        .get(url)
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {api_key}"));
    let body = provider_response::send_json_with(
        request,
        "Cloudflare Workers AI models JSON is invalid",
        map_workers_ai_models_error,
    )
    .await?;

    parse_workers_ai_models(body)
}

pub(crate) fn workers_ai_model_name(model: &Value) -> Result<&str, DomainError> {
    model
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            DomainError::InternalError(
                "Cloudflare Workers AI model response contains a model without name.".to_string(),
            )
        })
}

pub(crate) fn parse_workers_ai_models(mut body: Value) -> Result<Vec<Value>, DomainError> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(DomainError::InternalError(
            "Cloudflare Workers AI returned unsuccessful models response.".to_string(),
        ));
    }

    match body.get_mut("result").map(Value::take) {
        Some(Value::Array(models)) => Ok(models),
        _ => Err(DomainError::InternalError(
            "Cloudflare Workers AI models result is not an array.".to_string(),
        )),
    }
}

/// SillyTavern expects the Workers AI model name in `id`.
pub(crate) fn with_workers_ai_model_id(mut model: Value) -> Result<Value, DomainError> {
    let name = workers_ai_model_name(&model)?.to_string();
    // Only an object has a name, so indexing inserts instead of panicking.
    model["id"] = Value::String(name);
    Ok(model)
}

fn map_workers_ai_models_error(status: StatusCode, body: &str) -> DomainError {
    let detail = body.trim();
    let message = if detail.is_empty() {
        format!(
            "Cloudflare Workers AI models request failed with status {}",
            status.as_u16()
        )
    } else {
        format!(
            "Cloudflare Workers AI models request failed with status {}: {detail}",
            status.as_u16()
        )
    };

    provider_response::classify_http_status(
        status,
        message,
        status.is_server_error(),
        std::convert::identity,
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{parse_workers_ai_models, workers_ai_model_name};

    #[test]
    fn parses_models_result_without_mutating_shape() {
        let models = parse_workers_ai_models(json!({
            "success": true,
            "result": [{ "name": "@cf/meta/llama", "properties": [] }]
        }))
        .unwrap();

        assert_eq!(
            models[0].get("name").and_then(|value| value.as_str()),
            Some("@cf/meta/llama")
        );
        assert!(models[0].get("id").is_none());
    }

    #[test]
    fn rejects_unsuccessful_models_response() {
        let error = parse_workers_ai_models(json!({
            "success": false,
            "result": []
        }))
        .unwrap_err();

        assert!(error.to_string().contains("unsuccessful models response"));
    }

    #[test]
    fn rejects_models_response_without_success_flag() {
        let error = parse_workers_ai_models(json!({
            "result": []
        }))
        .unwrap_err();

        assert!(error.to_string().contains("unsuccessful models response"));
    }

    #[test]
    fn model_name_is_required() {
        let error = workers_ai_model_name(&json!({ "properties": [] })).unwrap_err();

        assert!(error.to_string().contains("without name"));
    }
}
