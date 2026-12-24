use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::dto::vector_dto::{
    VectorRouteRequestDto, VectorRouteResponseDto, VectorRouteResponseKindDto,
};
use crate::errors::ApplicationError;
use crate::services::embedding_service::{
    EmbeddingService, EmbeddingSourceContext, VectorSource, koboldcpp_embedding_retired_error,
};
use tt_ports::repositories::vector_repository::{
    VectorMatch, VectorMetadata, VectorRecord, VectorRepository,
};

const DEFAULT_TOP_K: usize = 10;
const MAX_TOP_K: usize = 1_000;

pub struct VectorService {
    vector_repository: Arc<dyn VectorRepository>,
    embedding_service: Arc<EmbeddingService>,
}

impl VectorService {
    pub fn new(
        vector_repository: Arc<dyn VectorRepository>,
        embedding_service: Arc<EmbeddingService>,
    ) -> Self {
        Self {
            vector_repository,
            embedding_service,
        }
    }

    pub fn resolve_user_endpoint(
        &self,
        path: &str,
        request: &VectorRouteRequestDto,
    ) -> Result<Option<Url>, ApplicationError> {
        let source = match normalize_path(path).as_str() {
            "koboldcpp-embed" => return Err(koboldcpp_embedding_retired_error()),
            "insert" | "query" | "query-multi" => match VectorSource::parse(&request.source)? {
                VectorSource::KoboldCpp => return Err(koboldcpp_embedding_retired_error()),
                source => source,
            },
            _ => return Ok(None),
        };
        self.embedding_service
            .resolve_user_endpoint(source, request)
    }

    pub async fn handle_request(
        &self,
        path: &str,
        request: VectorRouteRequestDto,
    ) -> Result<VectorRouteResponseDto, ApplicationError> {
        match normalize_path(path).as_str() {
            "list" => self.list(request).await,
            "insert" => self.insert(request).await,
            "delete" => self.delete(request).await,
            "query" => self.query(request).await,
            "query-multi" => self.query_multi(request).await,
            "purge" => self.purge(request).await,
            "purge-all" => self.purge_all().await,
            "koboldcpp-embed" => Err(koboldcpp_embedding_retired_error()),
            "models" => self.models(request).await,
            other => Err(ApplicationError::NotFound(format!(
                "Unsupported vector endpoint: {other}"
            ))),
        }
    }

    async fn list(
        &self,
        request: VectorRouteRequestDto,
    ) -> Result<VectorRouteResponseDto, ApplicationError> {
        let collection_id = required_value(&request.collection_id, "collectionId")?;
        let context = EmbeddingSourceContext::from_request(&request)?;
        let hashes = self
            .vector_repository
            .list_hashes(&context.scope(collection_id))
            .await?;
        json_response(hashes)
    }

    async fn insert(
        &self,
        request: VectorRouteRequestDto,
    ) -> Result<VectorRouteResponseDto, ApplicationError> {
        let collection_id = required_value(&request.collection_id, "collectionId")?;
        let context = EmbeddingSourceContext::from_request(&request)?;
        let items = request.items.as_ref().ok_or_else(|| {
            ApplicationError::ValidationError("items must be an array".to_string())
        })?;
        if items.is_empty() {
            return Ok(empty_response());
        }

        let texts = items
            .iter()
            .map(|item| item.text.clone())
            .collect::<Vec<_>>();
        let embeddings = self
            .embedding_service
            .embed_for_request(&context, &request, texts, false)
            .await?;
        let records = request
            .items
            .expect("items were validated")
            .into_iter()
            .zip(embeddings)
            .map(|(item, embedding)| VectorRecord {
                metadata: VectorMetadata {
                    hash: item.hash,
                    text: item.text,
                    index: item.index,
                },
                embedding,
            })
            .collect();

        self.vector_repository
            .upsert(&context.scope(collection_id), records)
            .await?;
        Ok(empty_response())
    }

    async fn delete(
        &self,
        request: VectorRouteRequestDto,
    ) -> Result<VectorRouteResponseDto, ApplicationError> {
        let collection_id = required_value(&request.collection_id, "collectionId")?;
        let context = EmbeddingSourceContext::from_request(&request)?;
        let hashes = request.hashes.as_deref().ok_or_else(|| {
            ApplicationError::ValidationError("hashes must be an array".to_string())
        })?;
        self.vector_repository
            .delete_hashes(&context.scope(collection_id), hashes)
            .await?;
        Ok(empty_response())
    }

    async fn query(
        &self,
        request: VectorRouteRequestDto,
    ) -> Result<VectorRouteResponseDto, ApplicationError> {
        let collection_id = required_value(&request.collection_id, "collectionId")?;
        required_value(&request.search_text, "searchText")?;
        let top_k = top_k(request.top_k)?;
        let threshold = threshold(request.threshold)?;
        let context = EmbeddingSourceContext::from_request(&request)?;
        let embedding = self
            .embedding_service
            .embed_for_request(&context, &request, vec![request.search_text.clone()], true)
            .await?
            .into_iter()
            .next()
            .expect("one query embedding was requested");
        let matches = self
            .vector_repository
            .query(&context.scope(collection_id), embedding, top_k)
            .await?;
        json_response(query_result(matches, threshold))
    }

    async fn query_multi(
        &self,
        request: VectorRouteRequestDto,
    ) -> Result<VectorRouteResponseDto, ApplicationError> {
        required_value(&request.search_text, "searchText")?;
        let collection_ids = request
            .collection_ids
            .as_ref()
            .ok_or_else(|| {
                ApplicationError::ValidationError("collectionIds must be an array".to_string())
            })?
            .iter()
            .map(|collection_id| required_value(collection_id, "collectionIds[]"))
            .collect::<Result<Vec<_>, _>>()?;
        if collection_ids.is_empty() {
            return json_response(BTreeMap::<String, VectorQueryResultDto>::new());
        }

        let top_k = top_k(request.top_k)?;
        let threshold = threshold(request.threshold)?;
        let context = EmbeddingSourceContext::from_request(&request)?;
        let embedding = self
            .embedding_service
            .embed_for_request(&context, &request, vec![request.search_text.clone()], true)
            .await?
            .into_iter()
            .next()
            .expect("one query embedding was requested");

        let mut matches = Vec::new();
        for collection_id in collection_ids {
            matches.extend(
                self.vector_repository
                    .query(&context.scope(collection_id), embedding.clone(), top_k)
                    .await?
                    .into_iter()
                    .map(|result| (collection_id.to_string(), result)),
            );
        }
        matches.sort_by(|left, right| right.1.score.total_cmp(&left.1.score));
        matches.retain(|(_, result)| result.score >= threshold);
        matches.truncate(top_k);

        let mut grouped = BTreeMap::<String, VectorQueryResultDto>::new();
        for (collection_id, result) in matches {
            let entry = grouped.entry(collection_id).or_default();
            entry.hashes.push(result.metadata.hash);
            entry.metadata.push(result.metadata);
        }
        json_response(grouped)
    }

    async fn purge(
        &self,
        request: VectorRouteRequestDto,
    ) -> Result<VectorRouteResponseDto, ApplicationError> {
        let collection_id = required_value(&request.collection_id, "collectionId")?;
        self.vector_repository
            .purge_collection(collection_id)
            .await?;
        Ok(empty_response())
    }

    async fn purge_all(&self) -> Result<VectorRouteResponseDto, ApplicationError> {
        self.vector_repository.purge_all().await?;
        Ok(empty_response())
    }

    async fn models(
        &self,
        request: VectorRouteRequestDto,
    ) -> Result<VectorRouteResponseDto, ApplicationError> {
        json_response(self.embedding_service.list_remote_models(&request).await?)
    }
}

#[derive(Default, Serialize)]
struct VectorQueryResultDto {
    hashes: Vec<i64>,
    metadata: Vec<VectorMetadata>,
}

fn query_result(matches: Vec<VectorMatch>, threshold: f32) -> VectorQueryResultDto {
    let mut result = VectorQueryResultDto::default();
    for item in matches.into_iter().filter(|item| item.score >= threshold) {
        result.hashes.push(item.metadata.hash);
        result.metadata.push(item.metadata);
    }
    result
}

fn normalize_path(path: &str) -> String {
    path.trim().trim_matches('/').to_ascii_lowercase()
}

fn required_value<'a>(value: &'a str, field: &str) -> Result<&'a str, ApplicationError> {
    if value.trim().is_empty() {
        Err(ApplicationError::ValidationError(format!(
            "{field} is required"
        )))
    } else {
        Ok(value)
    }
}

fn top_k(value: Option<i64>) -> Result<usize, ApplicationError> {
    let value = match value {
        None | Some(0) => DEFAULT_TOP_K,
        Some(value) if value > 0 && value <= MAX_TOP_K as i64 => value as usize,
        Some(value) if value > MAX_TOP_K as i64 => {
            return Err(ApplicationError::ValidationError(format!(
                "topK must not exceed {MAX_TOP_K}"
            )));
        }
        Some(_) => {
            return Err(ApplicationError::ValidationError(
                "topK must be positive".to_string(),
            ));
        }
    };
    Ok(value)
}

fn threshold(value: Option<f32>) -> Result<f32, ApplicationError> {
    let value = value.unwrap_or(0.0);
    if !value.is_finite() || !(-1.0..=1.0).contains(&value) {
        return Err(ApplicationError::ValidationError(
            "threshold must be between -1 and 1".to_string(),
        ));
    }
    Ok(value)
}

fn json_response(body: impl Serialize) -> Result<VectorRouteResponseDto, ApplicationError> {
    Ok(VectorRouteResponseDto {
        status: 200,
        kind: VectorRouteResponseKindDto::Json,
        body: serde_json::to_value(body).map_err(|error| {
            ApplicationError::InternalError(format!("Failed to serialize vector response: {error}"))
        })?,
    })
}

fn empty_response() -> VectorRouteResponseDto {
    VectorRouteResponseDto {
        status: 200,
        kind: VectorRouteResponseKindDto::Empty,
        body: Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;
    use tt_domain::errors::DomainError;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::models::secret::SecretKeys;
    use tt_domain::models::vertex_ai::VertexAiCredential;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingProtocol, RemoteEmbeddingRepository,
        RemoteEmbeddingRequest, VectorScope,
    };

    use super::*;
    use crate::services::embedding_service::normalize_embeddings;

    #[test]
    fn normalization_rejects_zero_vectors_and_preserves_cosine_direction() {
        assert!(normalize_embeddings(vec![vec![0.0, 0.0]], 1).is_err());
        let normalized = normalize_embeddings(vec![vec![3.0, 4.0]], 1).unwrap();
        assert!((normalized[0][0] - 0.6).abs() < 1e-6);
        assert!((normalized[0][1] - 0.8).abs() < 1e-6);
    }

    #[test]
    fn query_threshold_filters_hashes_and_metadata_together() {
        let result = query_result(
            vec![
                VectorMatch {
                    metadata: VectorMetadata {
                        hash: 1,
                        text: "keep".to_string(),
                        index: 0,
                    },
                    score: 0.8,
                },
                VectorMatch {
                    metadata: VectorMetadata {
                        hash: 2,
                        text: "drop".to_string(),
                        index: 1,
                    },
                    score: 0.2,
                },
            ],
            0.5,
        );
        assert_eq!(result.hashes, vec![1]);
        assert_eq!(result.metadata.len(), 1);
    }

    #[test]
    fn endpoint_identity_separates_local_servers_for_the_same_model() {
        let first = EmbeddingSourceContext::from_request(&VectorRouteRequestDto {
            source: "ollama".to_string(),
            model: "embed".to_string(),
            api_url: "http://one.test/".to_string(),
            ..Default::default()
        })
        .unwrap();
        let second = EmbeddingSourceContext::from_request(&VectorRouteRequestDto {
            source: "ollama".to_string(),
            model: "embed".to_string(),
            api_url: "http://two.test".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_ne!(first.profile, second.profile);
    }

    #[test]
    fn local_model_selection_defaults_to_qwen_and_rejects_unknown_models() {
        let defaulted = EmbeddingSourceContext::from_request(&VectorRouteRequestDto {
            source: "transformers".to_string(),
            ..Default::default()
        })
        .unwrap();
        let qwen = EmbeddingSourceContext::from_request(&VectorRouteRequestDto {
            source: "transformers".to_string(),
            model: LocalEmbeddingModel::Qwen3Embedding06B.id().to_string(),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            defaulted.local_model,
            Some(LocalEmbeddingModel::Qwen3Embedding06B)
        );
        assert_eq!(
            qwen.local_model,
            Some(LocalEmbeddingModel::Qwen3Embedding06B)
        );
        assert_eq!(defaulted.profile, qwen.profile);

        let error = EmbeddingSourceContext::from_request(&VectorRouteRequestDto {
            source: "transformers".to_string(),
            model: "unknown/model".to_string(),
            ..Default::default()
        })
        .expect_err("unknown local model must fail");
        assert!(
            error
                .to_string()
                .contains("Unsupported local embedding model")
        );
    }

    #[tokio::test]
    async fn koboldcpp_vector_routes_and_sources_fail_fast_as_retired() {
        use crate::services::embedding_service::KOBOLDCPP_EMBEDDING_RETIRED_ERROR;

        let embedding_service = Arc::new(EmbeddingService::new(
            Arc::new(RecordingEmbeddings::default()),
            Arc::new(NoLocalModel),
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        ));
        let service = VectorService::new(Arc::new(EmptyIndex), embedding_service);

        let kobold_request = VectorRouteRequestDto {
            source: "koboldcpp".to_string(),
            collection_id: "chat".to_string(),
            search_text: "hello".to_string(),
            api_url: "http://localhost:5001".to_string(),
            texts: Some(vec!["hello".to_string()]),
            ..Default::default()
        };

        let ctx_err = EmbeddingSourceContext::from_request(&kobold_request)
            .expect_err("KoboldCpp source context must be rejected");
        assert!(
            matches!(ctx_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );

        let endpoint_err = service
            .resolve_user_endpoint("koboldcpp-embed", &kobold_request)
            .expect_err("koboldcpp-embed endpoint resolution must be rejected");
        assert!(
            matches!(endpoint_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );

        let query_endpoint_err = service
            .resolve_user_endpoint("query", &kobold_request)
            .expect_err("koboldcpp query endpoint resolution must be rejected");
        assert!(
            matches!(query_endpoint_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );

        let embed_err = service
            .handle_request("koboldcpp-embed", kobold_request.clone())
            .await
            .expect_err("koboldcpp-embed action must be rejected");
        assert!(
            matches!(embed_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );

        let query_err = service
            .handle_request("query", kobold_request)
            .await
            .expect_err("koboldcpp query must be rejected");
        assert!(
            matches!(query_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );
    }

    #[derive(Default)]
    struct RecordingEmbeddings {
        protocols: Mutex<Vec<RemoteEmbeddingProtocol>>,
    }

    #[async_trait]
    impl RemoteEmbeddingRepository for RecordingEmbeddings {
        async fn embed(
            &self,
            request: RemoteEmbeddingRequest,
        ) -> Result<RemoteEmbeddingBatch, DomainError> {
            let embeddings = vec![vec![1.0, 0.0]; request.texts.len()];
            self.protocols.lock().unwrap().push(request.protocol);
            Ok(RemoteEmbeddingBatch {
                embeddings,
                reported_model: None,
            })
        }

        async fn list_models(
            &self,
            _catalog: RemoteEmbeddingCatalog,
        ) -> Result<Vec<Value>, DomainError> {
            unimplemented!()
        }
    }

    struct EmptyIndex;

    #[async_trait]
    impl VectorRepository for EmptyIndex {
        async fn list_hashes(&self, _scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
            unimplemented!()
        }

        async fn upsert(
            &self,
            _scope: &VectorScope,
            _records: Vec<VectorRecord>,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }

        async fn delete_hashes(
            &self,
            _scope: &VectorScope,
            _hashes: &[i64],
        ) -> Result<(), DomainError> {
            unimplemented!()
        }

        async fn query(
            &self,
            _scope: &VectorScope,
            _embedding: Vec<f32>,
            _limit: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            Ok(Vec::new())
        }

        async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
            unimplemented!()
        }

        async fn purge_all(&self) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    struct NoLocalModel;

    #[async_trait]
    impl LocalEmbeddingRepository for NoLocalModel {
        async fn embed(
            &self,
            _request: LocalEmbeddingRequest,
        ) -> Result<Vec<Vec<f32>>, DomainError> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn connection_settings_from_the_upstream_body_reach_the_provider() {
        let embeddings = Arc::new(RecordingEmbeddings::default());
        let embedding_service = Arc::new(EmbeddingService::new(
            embeddings.clone(),
            Arc::new(NoLocalModel),
            Arc::new(
                crate::test_support::TestSecretRepository::from_active_pairs(&[
                    (SecretKeys::SILICONFLOW, "siliconflow-key"),
                    (SecretKeys::WORKERS_AI, "workers-key"),
                    (
                        SecretKeys::VERTEXAI_SERVICE_ACCOUNT,
                        r#"{"project_id":"vertex-project"}"#,
                    ),
                ]),
            ),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        ));
        let service = VectorService::new(Arc::new(EmptyIndex), embedding_service);

        for connection in [
            json!({ "source": "siliconflow", "siliconflow_endpoint": "cn" }),
            json!({ "source": "workers_ai", "workers_ai_account_id": "account" }),
            json!({
                "source": "vertexai",
                "vertexai_auth_mode": "full",
                "vertexai_region": "europe-west4",
                "vertexai_express_project_id": "",
            }),
        ] {
            let mut body = json!({ "collectionId": "chat", "searchText": "hello" });
            body.as_object_mut()
                .unwrap()
                .extend(connection.as_object().unwrap().clone());
            service
                .handle_request("query", serde_json::from_value(body).unwrap())
                .await
                .unwrap();
        }

        let protocols = embeddings.protocols.lock().unwrap();
        assert!(matches!(
            &protocols[0],
            RemoteEmbeddingProtocol::OpenAi { base_url, .. }
                if base_url == "https://api.siliconflow.cn/v1"
        ));
        assert!(matches!(
            &protocols[1],
            RemoteEmbeddingProtocol::OpenAi { base_url, .. }
                if base_url == "https://api.cloudflare.com/client/v4/accounts/account/ai/v1"
        ));
        assert!(matches!(
            &protocols[2],
            RemoteEmbeddingProtocol::VertexAi { connection, .. }
                if connection.base_url
                    == "https://europe-west4-aiplatform.googleapis.com/v1/projects/vertex-project/locations/europe-west4"
                    && matches!(connection.credential, VertexAiCredential::ServiceAccount(_))
        ));
    }

    struct MultiCollectionIndex {
        by_collection: std::collections::HashMap<String, Vec<VectorMatch>>,
        recorded_limits: Mutex<Vec<usize>>,
    }

    #[async_trait]
    impl VectorRepository for MultiCollectionIndex {
        async fn list_hashes(&self, _scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
            unimplemented!()
        }
        async fn upsert(
            &self,
            _scope: &VectorScope,
            _records: Vec<VectorRecord>,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_hashes(
            &self,
            _scope: &VectorScope,
            _hashes: &[i64],
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn query(
            &self,
            scope: &VectorScope,
            _embedding: Vec<f32>,
            limit: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            self.recorded_limits.lock().unwrap().push(limit);
            Ok(self
                .by_collection
                .get(&scope.collection_id)
                .cloned()
                .unwrap_or_default())
        }
        async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    fn vector_match(hash: i64, text: &str, index: i64, score: f32) -> VectorMatch {
        VectorMatch {
            metadata: VectorMetadata {
                hash,
                text: text.to_string(),
                index,
            },
            score,
        }
    }

    #[tokio::test]
    async fn query_multi_sorts_globally_filters_threshold_truncates_top_k_and_groups_by_collection()
    {
        // Put lower scores in col_a (queried first) and higher scores in col_b so global sort
        // before truncation is strictly verified.
        let index = Arc::new(MultiCollectionIndex {
            by_collection: std::collections::HashMap::from([
                (
                    "col_a".to_string(),
                    vec![
                        vector_match(1, "a-mid", 0, 0.60),
                        vector_match(2, "a-top", 1, 0.95),
                        vector_match(3, "a-low", 2, 0.30),
                    ],
                ),
                (
                    "col_b".to_string(),
                    vec![
                        vector_match(10, "b-high", 0, 0.85),
                        vector_match(11, "b-edge", 1, 0.50),
                        vector_match(12, "b-below", 2, 0.40),
                    ],
                ),
                (
                    "col_c".to_string(),
                    vec![vector_match(20, "c-low", 0, 0.20)],
                ),
            ]),
            recorded_limits: Mutex::default(),
        });
        let embedding_service = Arc::new(EmbeddingService::new(
            Arc::new(RecordingEmbeddings::default()),
            Arc::new(NoLocalModel),
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        ));
        let service = VectorService::new(index.clone(), embedding_service);

        let embeddings = std::collections::HashMap::from([("find".to_string(), vec![1.0, 0.0])]);

        // Global order >= 0.50: (col_a,2 @0.95), (col_b,10 @0.85), (col_a,1 @0.60), (col_b,11 @0.50).
        // Truncating globally at top_k=3 drops (col_b,11 @0.50) and keeps col_a:[2,1], col_b:[10]; col_c omitted.
        let resp = service
            .handle_request(
                "query-multi",
                VectorRouteRequestDto {
                    source: "webllm".to_string(),
                    collection_ids: Some(vec![
                        "col_a".to_string(),
                        "col_b".to_string(),
                        "col_c".to_string(),
                    ]),
                    search_text: "find".to_string(),
                    top_k: Some(3),
                    threshold: Some(0.50),
                    embeddings: embeddings.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.body["col_a"]["hashes"], json!([2, 1]));
        assert_eq!(resp.body["col_a"]["metadata"][0]["hash"], 2);
        assert_eq!(resp.body["col_a"]["metadata"][1]["hash"], 1);
        assert_eq!(resp.body["col_b"]["hashes"], json!([10]));
        assert!(resp.body.get("col_c").is_none());

        // With default top_k (Some(0) -> DEFAULT_TOP_K=10), exact threshold boundary 0.50 is kept
        // while 0.40/0.30/0.20 are filtered out.
        let resp_all = service
            .handle_request(
                "query-multi",
                VectorRouteRequestDto {
                    source: "webllm".to_string(),
                    collection_ids: Some(vec![
                        "col_a".to_string(),
                        "col_b".to_string(),
                        "col_c".to_string(),
                    ]),
                    search_text: "find".to_string(),
                    top_k: Some(0),
                    threshold: Some(0.50),
                    embeddings,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp_all.body["col_a"]["hashes"], json!([2, 1]));
        assert_eq!(resp_all.body["col_b"]["hashes"], json!([10, 11]));
        assert!(resp_all.body.get("col_c").is_none());
        assert_eq!(
            *index.recorded_limits.lock().unwrap(),
            vec![3, 3, 3, DEFAULT_TOP_K, DEFAULT_TOP_K, DEFAULT_TOP_K]
        );
    }

    #[tokio::test]
    async fn query_and_query_multi_reject_out_of_range_top_k_threshold_and_non_finite_values() {
        let embedding_service = Arc::new(EmbeddingService::new(
            Arc::new(RecordingEmbeddings::default()),
            Arc::new(NoLocalModel),
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        ));
        let service = VectorService::new(Arc::new(EmptyIndex), embedding_service);
        let embeddings = std::collections::HashMap::from([("q".to_string(), vec![1.0, 0.0])]);

        for bad_top_k in [-1, -100, (MAX_TOP_K as i64) + 1] {
            let err = service
                .handle_request(
                    "query",
                    VectorRouteRequestDto {
                        source: "webllm".to_string(),
                        collection_id: "col".to_string(),
                        search_text: "q".to_string(),
                        top_k: Some(bad_top_k),
                        embeddings: embeddings.clone(),
                        ..Default::default()
                    },
                )
                .await
                .expect_err(&format!("top_k={bad_top_k} must be rejected"));
            assert!(matches!(err, ApplicationError::ValidationError(_)));

            let err_multi = service
                .handle_request(
                    "query-multi",
                    VectorRouteRequestDto {
                        source: "webllm".to_string(),
                        collection_ids: Some(vec!["col".to_string()]),
                        search_text: "q".to_string(),
                        top_k: Some(bad_top_k),
                        embeddings: embeddings.clone(),
                        ..Default::default()
                    },
                )
                .await
                .expect_err(&format!("query-multi top_k={bad_top_k} must be rejected"));
            assert!(matches!(err_multi, ApplicationError::ValidationError(_)));
        }

        for bad_threshold in [
            -1.01_f32,
            1.01_f32,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            let err = service
                .handle_request(
                    "query",
                    VectorRouteRequestDto {
                        source: "webllm".to_string(),
                        collection_id: "col".to_string(),
                        search_text: "q".to_string(),
                        threshold: Some(bad_threshold),
                        embeddings: embeddings.clone(),
                        ..Default::default()
                    },
                )
                .await
                .expect_err(&format!("threshold={bad_threshold:?} must be rejected"));
            assert!(matches!(
                err,
                ApplicationError::ValidationError(ref msg)
                    if msg.contains("threshold must be between -1 and 1")
            ));

            let err_multi = service
                .handle_request(
                    "query-multi",
                    VectorRouteRequestDto {
                        source: "webllm".to_string(),
                        collection_ids: Some(vec!["col".to_string()]),
                        search_text: "q".to_string(),
                        threshold: Some(bad_threshold),
                        embeddings: embeddings.clone(),
                        ..Default::default()
                    },
                )
                .await
                .expect_err(&format!(
                    "query-multi threshold={bad_threshold:?} must be rejected"
                ));
            assert!(matches!(
                err_multi,
                ApplicationError::ValidationError(ref msg)
                    if msg.contains("threshold must be between -1 and 1")
            ));
        }

        // Exact boundaries (top_k=1, top_k=MAX_TOP_K, threshold=-1.0, threshold=1.0) are accepted.
        for (ok_top_k, ok_threshold) in [(1, -1.0_f32), (MAX_TOP_K as i64, 1.0_f32)] {
            service
                .handle_request(
                    "query",
                    VectorRouteRequestDto {
                        source: "webllm".to_string(),
                        collection_id: "col".to_string(),
                        search_text: "q".to_string(),
                        top_k: Some(ok_top_k),
                        threshold: Some(ok_threshold),
                        embeddings: embeddings.clone(),
                        ..Default::default()
                    },
                )
                .await
                .expect("boundary top_k/threshold must succeed");
        }
    }
}
