use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ttsync_contract::pair::{PairCompleteRequest, PairUri};
use ttsync_contract::peer::DeviceId;
use ttsync_contract::sync::SyncMode;

use crate::services::sync_job_coordinator::SyncJobCoordinator;
use crate::services::sync_policy::validate_sync_operation_options;
use tt_contracts::sync::{
    ResolvedSyncPolicy, SyncEndpointRef, SyncIntent, SyncJobReport, SyncJobRequest,
    SyncOperationOptions, SyncOrigin,
};
use tt_domain::errors::DomainError;
use tt_domain::models::endpoint_url::http_origin;
use tt_domain::models::tt_sync::{TtSyncPairTarget, TtSyncPairedServer};
pub use tt_ports::sync::{TtPairingClient, TtSyncRepository};
use url::Url;

pub struct TtSyncService {
    repository: Arc<dyn TtSyncRepository>,
    pairing_client: Arc<dyn TtPairingClient>,
    coordinator: Arc<SyncJobCoordinator>,
}

impl TtSyncService {
    pub fn new(
        repository: Arc<dyn TtSyncRepository>,
        pairing_client: Arc<dyn TtPairingClient>,
        coordinator: Arc<SyncJobCoordinator>,
    ) -> Self {
        Self {
            repository,
            pairing_client,
            coordinator,
        }
    }

    pub fn resolve_pairing(&self, pair_uri: &str) -> Result<TtSyncPairTarget, DomainError> {
        let pair = PairUri::parse_uri_string(pair_uri)
            .map_err(|error| DomainError::InvalidData(error.to_string()))?;

        let now_ms = now_ms();
        if now_ms > pair.expires_at_ms {
            return Err(DomainError::InvalidData(format!(
                "Pair URI expired at {} (now {})",
                pair.expires_at_ms, now_ms
            )));
        }

        let server_url =
            Url::parse(&pair.url).map_err(|error| DomainError::InvalidData(error.to_string()))?;
        let server_origin = http_origin(&server_url)?;
        Ok(TtSyncPairTarget {
            pair,
            server_origin,
        })
    }

    /// Requires prior native consent for this target.
    pub async fn pair(&self, target: TtSyncPairTarget) -> Result<TtSyncPairedServer, DomainError> {
        let pair = target.pair;
        let identity = self.repository.load_or_create_identity().await?;
        let device_pubkey = ttsync_core::crypto::device_pubkey_b64url(&identity.ed25519_seed)
            .map_err(|error| DomainError::InvalidData(error.to_string()))?;

        let request = PairCompleteRequest {
            device_id: identity.device_id,
            device_name: identity.device_name,
            device_pubkey,
        };

        let response = self
            .pairing_client
            .complete_pairing(&pair, &request)
            .await?;

        let server = TtSyncPairedServer {
            server_device_id: response.server_device_id,
            server_device_name: response.server_device_name,
            base_url: pair.url,
            spki_sha256: pair.spki_sha256,
            permissions: response.granted_permissions,
            paired_at_ms: now_ms(),
            last_sync_ms: None,
        };

        self.repository.upsert_paired_server(server.clone()).await?;
        Ok(server)
    }

    pub async fn list_servers(&self) -> Result<Vec<TtSyncPairedServer>, DomainError> {
        self.repository.load_paired_servers().await
    }

    pub async fn remove_server(&self, server_device_id: &str) -> Result<(), DomainError> {
        let server_device_id = DeviceId::new(server_device_id.to_string())
            .map_err(|error| DomainError::InvalidData(error.to_string()))?;
        self.repository
            .remove_paired_server(&server_device_id)
            .await
    }

    pub async fn pull(
        &self,
        server_device_id: &str,
        mode: SyncMode,
        options: SyncOperationOptions,
    ) -> Result<SyncJobReport, DomainError> {
        let server_device_id = DeviceId::new(server_device_id.to_string())
            .map_err(|error| DomainError::InvalidData(error.to_string()))?;
        let options = validate_sync_operation_options(options)?;
        Ok(self
            .run_remote_job(
                server_device_id,
                SyncIntent::PullToLocal,
                SyncOrigin::Manual,
                mode,
                options,
            )
            .await)
    }

    pub async fn push(
        &self,
        server_device_id: &str,
        mode: SyncMode,
        options: SyncOperationOptions,
    ) -> Result<SyncJobReport, DomainError> {
        let server_device_id = DeviceId::new(server_device_id.to_string())
            .map_err(|error| DomainError::InvalidData(error.to_string()))?;
        let options = validate_sync_operation_options(options)?;
        let report = self
            .run_remote_job(
                server_device_id,
                SyncIntent::ReplicateLocalToRemote,
                SyncOrigin::Manual,
                mode,
                options,
            )
            .await;
        Ok(report)
    }

    async fn run_remote_job(
        &self,
        server_device_id: DeviceId,
        intent: SyncIntent,
        origin: SyncOrigin,
        mode: SyncMode,
        options: SyncOperationOptions,
    ) -> SyncJobReport {
        self.coordinator
            .run(self.job_request(
                SyncEndpointRef::RemoteServer { server_device_id },
                intent,
                origin,
                mode,
                options,
            ))
            .await
    }

    fn job_request(
        &self,
        endpoint: SyncEndpointRef,
        intent: SyncIntent,
        origin: SyncOrigin,
        mode: SyncMode,
        options: SyncOperationOptions,
    ) -> SyncJobRequest {
        SyncJobRequest {
            endpoint,
            intent,
            origin,
            policy: ResolvedSyncPolicy::Transfer { mode, options },
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    use async_trait::async_trait;
    use tokio::sync::{Mutex, Semaphore};
    use ttsync_contract::pair::PairCompleteResponse;
    use ttsync_contract::peer::Permissions;

    use crate::services::sync_job_coordinator::SyncJobExecutor;
    use crate::test_support::{NoopSyncJobEvents, TestReconciler};
    use tt_contracts::sync::{
        LocalAppliedChangeSummary, SyncExecutionFailure, SyncExecutionReport, SyncJob,
        SyncJobSummary,
    };
    use tt_domain::models::tt_sync::TtSyncIdentity;

    struct MemoryTtSyncRepository {
        identity: TtSyncIdentity,
        servers: Mutex<Vec<TtSyncPairedServer>>,
    }

    impl MemoryTtSyncRepository {
        fn new() -> Self {
            Self {
                identity: TtSyncIdentity {
                    device_id: DeviceId::new("11111111-1111-4111-8111-111111111111".to_string())
                        .unwrap(),
                    device_name: "Desktop".to_string(),
                    ed25519_seed: ttsync_core::crypto::random_base64url(32),
                },
                servers: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl TtSyncRepository for MemoryTtSyncRepository {
        async fn load_or_create_identity(&self) -> Result<TtSyncIdentity, DomainError> {
            Ok(self.identity.clone())
        }

        async fn load_paired_servers(&self) -> Result<Vec<TtSyncPairedServer>, DomainError> {
            Ok(self.servers.lock().await.clone())
        }

        async fn upsert_paired_server(
            &self,
            server: TtSyncPairedServer,
        ) -> Result<(), DomainError> {
            let mut servers = self.servers.lock().await;
            servers.retain(|existing| existing.server_device_id != server.server_device_id);
            servers.push(server);
            Ok(())
        }

        async fn remove_paired_server(
            &self,
            server_device_id: &DeviceId,
        ) -> Result<(), DomainError> {
            self.servers
                .lock()
                .await
                .retain(|server| &server.server_device_id != server_device_id);
            Ok(())
        }
    }

    struct StubTtPairingClient {
        outcome: Mutex<Option<Result<PairCompleteResponse, DomainError>>>,
    }

    impl StubTtPairingClient {
        fn new(outcome: Result<PairCompleteResponse, DomainError>) -> Self {
            Self {
                outcome: Mutex::new(Some(outcome)),
            }
        }
    }

    #[async_trait]
    impl TtPairingClient for StubTtPairingClient {
        async fn complete_pairing(
            &self,
            _pair: &PairUri,
            _request: &PairCompleteRequest,
        ) -> Result<PairCompleteResponse, DomainError> {
            self.outcome
                .lock()
                .await
                .take()
                .expect("configured pairing outcome")
        }
    }

    struct NoopSyncExecutor;

    #[async_trait]
    impl SyncJobExecutor for NoopSyncExecutor {
        async fn execute(
            &self,
            _job: SyncJob,
        ) -> Result<SyncExecutionReport, SyncExecutionFailure> {
            Ok(SyncExecutionReport::completed(
                SyncJobSummary::new(0, 0, 0),
                LocalAppliedChangeSummary::default(),
            ))
        }
    }

    fn build_service(
        repo: Arc<MemoryTtSyncRepository>,
        client: Arc<dyn TtPairingClient>,
    ) -> TtSyncService {
        let coordinator = Arc::new(SyncJobCoordinator::new(
            Arc::new(NoopSyncExecutor),
            TestReconciler::noop(),
            Arc::new(NoopSyncJobEvents),
            Arc::new(Semaphore::new(1)),
        ));
        TtSyncService::new(repo, client, coordinator)
    }

    #[test]
    fn resolve_pairing_rejects_expired_uri_and_non_http_origin() {
        let service = build_service(
            Arc::new(MemoryTtSyncRepository::new()),
            Arc::new(StubTtPairingClient::new(Err(DomainError::InternalError(
                "unused".to_string(),
            )))),
        );

        let expired_uri = PairUri {
            url: "https://sync.example.com:8443".to_string(),
            token: "tok-expired".to_string(),
            expires_at_ms: 1_000,
            spki_sha256: "pin-expired".to_string(),
        }
        .to_uri_string();
        let expired_err = service
            .resolve_pairing(&expired_uri)
            .expect_err("expired pair URI must be rejected");
        assert!(matches!(expired_err, DomainError::InvalidData(_)));
        assert!(expired_err.to_string().contains("expired"));

        let future_ms = now_ms() + 600_000;
        for non_http_url in [
            "ftp://sync.example.com:21",
            "file:///etc/passwd",
            "ws://sync.example.com:8443",
        ] {
            let uri = PairUri {
                url: non_http_url.to_string(),
                token: "tok-non-http".to_string(),
                expires_at_ms: future_ms,
                spki_sha256: "pin-non-http".to_string(),
            }
            .to_uri_string();
            let err = service
                .resolve_pairing(&uri)
                .expect_err("non-HTTP(S) origin must be rejected");
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "expected InvalidData for `{non_http_url}`, got {err:?}"
            );
        }

        let valid_uri = PairUri {
            url: "https://sync.example.com:8443/prefix".to_string(),
            token: "tok-ok".to_string(),
            expires_at_ms: future_ms,
            spki_sha256: "pin-valid".to_string(),
        }
        .to_uri_string();
        let target = service
            .resolve_pairing(&valid_uri)
            .expect("valid HTTPS pair URI resolves");
        assert_eq!(target.server_origin, "https://sync.example.com:8443");
        assert_eq!(target.pair.spki_sha256, "pin-valid");
    }

    #[tokio::test]
    async fn pair_does_not_persist_on_client_failure_and_persists_spki_and_permissions_on_success()
    {
        let repo = Arc::new(MemoryTtSyncRepository::new());
        let future_ms = now_ms() + 600_000;
        let uri = PairUri {
            url: "https://sync.example.com:8443".to_string(),
            token: "tok-1".to_string(),
            expires_at_ms: future_ms,
            spki_sha256: "pinned-spki-sha256".to_string(),
        }
        .to_uri_string();

        // 1. Client failure must not persist anything.
        let failing_service = build_service(
            repo.clone(),
            Arc::new(StubTtPairingClient::new(Err(
                DomainError::AuthenticationError("bad token".to_string()),
            ))),
        );
        let target = failing_service.resolve_pairing(&uri).unwrap();
        let err = failing_service
            .pair(target.clone())
            .await
            .expect_err("failed pairing should return error");
        assert!(matches!(err, DomainError::AuthenticationError(_)));
        assert!(failing_service.list_servers().await.unwrap().is_empty());

        // 2. Successful pair persists exact pinned spki_sha256 and granted permissions.
        let server_id = DeviceId::new("22222222-2222-4222-8222-222222222222".to_string()).unwrap();
        let granted = Permissions {
            read: true,
            write: true,
            mirror_delete: false,
        };
        let ok_service = build_service(
            repo.clone(),
            Arc::new(StubTtPairingClient::new(Ok(PairCompleteResponse {
                server_device_id: server_id.clone(),
                server_device_name: "Home NAS".to_string(),
                granted_permissions: granted,
            }))),
        );
        let paired = ok_service
            .pair(target)
            .await
            .expect("successful pairing persists server");
        assert_eq!(paired.server_device_id, server_id);
        assert_eq!(paired.server_device_name, "Home NAS");
        assert_eq!(paired.base_url, "https://sync.example.com:8443");
        assert_eq!(paired.spki_sha256, "pinned-spki-sha256");
        assert_eq!(paired.permissions, granted);

        let persisted = ok_service.list_servers().await.unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].server_device_id, server_id);
        assert_eq!(persisted[0].spki_sha256, "pinned-spki-sha256");
        assert_eq!(persisted[0].permissions, granted);
    }
}
