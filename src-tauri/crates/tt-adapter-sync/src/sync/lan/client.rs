use std::time::Duration;

use async_trait::async_trait;
#[cfg(test)]
use reqwest::Response;
use ttsync_contract::peer::DeviceId;
use ttsync_contract::session::{SessionOpenResponse, SessionToken};
use ttsync_contract::status::StatusResponse;
use ttsync_contract::sync::OverwritePolicy;

use super::LanStatusResponse;
use super::discovery::routed_advertise_address;
use crate::sync::http_client::{
    SyncHttpClient, bearer_auth_value, ensure_dataset_scope_v1, ensure_success,
};
use crate::sync::lan::peer_discovery::LanPeerDiscovery;
use crate::sync::lan::server::{
    LAN_PULL_REQUEST_OVERWRITE_POLICY_FEATURE_V1, LAN_PULL_REQUEST_SELECTION_FEATURE_V1,
};
use crate::sync::lan::store::LanPeerStore;
use tt_contracts::lan_discovery::LanDiscoveryAnnouncement;
use tt_contracts::sync::SyncOperationOptions;
use tt_domain::errors::DomainError;
use tt_domain::models::lan_sync::{
    LanPairCompleteRequest, LanPairCompleteResponse, LanSyncPairedDevice,
};
use tt_ports::lan_sync::{LanDeviceDiscovery, LanPairingClient};

#[derive(Clone)]
pub struct LanSyncClient {
    inner: SyncHttpClient,
}

impl LanSyncClient {
    pub(crate) fn into_sync_client(self) -> ttsync_http::client::SyncClient {
        self.inner.into_sync_client()
    }

    pub fn new(
        base_url: String,
        spki_sha256: String,
        product_user_agent: &str,
    ) -> Result<Self, DomainError> {
        Ok(Self {
            inner: SyncHttpClient::new(base_url, spki_sha256, product_user_agent)?,
        })
    }

    pub async fn pair_complete(
        &self,
        request: &LanPairCompleteRequest,
    ) -> Result<LanPairCompleteResponse, DomainError> {
        let url = self.inner.endpoint_url("/v2/lan/pair/complete")?;

        let response = self
            .inner
            .http()
            .post(url)
            .json(request)
            .send()
            .await
            .map_err(|error| DomainError::InternalError(error.to_string()))?;

        let response = ensure_success(response, "LAN Sync pairing failed").await?;
        response
            .json::<LanPairCompleteResponse>()
            .await
            .map_err(|error| DomainError::InternalError(error.to_string()))
    }

    pub(crate) async fn status(&self) -> Result<LanStatusResponse, DomainError> {
        let response = self
            .inner
            .http()
            .get(self.inner.endpoint_url("/v2/status")?)
            .send()
            .await
            .map_err(|error| DomainError::Transient(error.to_string()))?;
        ensure_success(response, "Cannot read LAN device status")
            .await?
            .json()
            .await
            .map_err(|error| DomainError::InvalidData(error.to_string()))
    }

    pub async fn open_session(
        &self,
        device_id: &DeviceId,
        ed25519_seed_b64url: &str,
    ) -> Result<SessionOpenResponse, DomainError> {
        self.inner
            .open_session(device_id, ed25519_seed_b64url)
            .await
    }

    #[cfg(test)]
    pub async fn pull_plan(
        &self,
        session_token: &SessionToken,
        mode: ttsync_contract::sync::SyncMode,
        overwrite_policy: ttsync_contract::sync::OverwritePolicy,
        selection: ttsync_contract::dataset::DatasetSelection,
        target_manifest: ttsync_contract::manifest::ManifestV2,
    ) -> Result<ttsync_contract::plan::SyncPlan, DomainError> {
        self.inner
            .pull_plan(
                session_token,
                mode,
                overwrite_policy,
                selection,
                target_manifest,
            )
            .await
    }

    #[cfg(test)]
    pub async fn download_file(
        &self,
        session_token: &SessionToken,
        plan_id: &ttsync_contract::plan::PlanId,
        path: &ttsync_contract::path::SyncPath,
    ) -> Result<Response, DomainError> {
        self.inner.download_file(session_token, plan_id, path).await
    }

    #[cfg(test)]
    pub async fn download_bundle(
        &self,
        session_token: &SessionToken,
        plan_id: &ttsync_contract::plan::PlanId,
        accept_zstd: bool,
    ) -> Result<Response, DomainError> {
        self.inner
            .download_bundle(session_token, plan_id, accept_zstd)
            .await
    }

    pub async fn notify_pull_request(
        &self,
        session_token: &SessionToken,
        options: &SyncOperationOptions,
    ) -> Result<(), DomainError> {
        let url = self.inner.endpoint_url("/v2/lan/pull-request")?;

        let response = self
            .inner
            .http()
            .post(url)
            .header(
                reqwest::header::AUTHORIZATION,
                bearer_auth_value(session_token),
            )
            .json(options)
            .send()
            .await
            .map_err(|error| DomainError::InternalError(error.to_string()))?;

        let response = ensure_success(response, "LAN Sync pull request failed").await?;
        response
            .bytes()
            .await
            .map_err(|error| DomainError::InternalError(error.to_string()))?;
        Ok(())
    }
}

pub struct HttpLanPairingClient {
    product_user_agent: String,
}

impl HttpLanPairingClient {
    pub fn new(product_user_agent: impl Into<String>) -> Self {
        let product_user_agent = product_user_agent.into();
        assert!(
            !product_user_agent.trim().is_empty(),
            "sync product user agent must not be empty"
        );
        Self { product_user_agent }
    }
}

#[async_trait]
impl LanPairingClient for HttpLanPairingClient {
    async fn probe_device(
        &self,
        base_url: &str,
        spki_sha256: Option<&str>,
    ) -> Result<LanDiscoveryAnnouncement, DomainError> {
        let status = if let Some(pin) = spki_sha256 {
            probe_endpoint(base_url, pin, None, &self.product_user_agent)
                .await?
                .1
        } else {
            // Only public discovery metadata crosses this untrusted connection. All pairing
            // and authenticated operations use the separate, pinned client below.
            let http = reqwest::Client::builder()
                .tls_danger_accept_invalid_certs(true)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .https_only(true)
                .timeout(Duration::from_secs(6))
                .user_agent(&self.product_user_agent)
                .build()
                .map_err(|error| DomainError::InternalError(error.to_string()))?;
            let response = http
                .get(format!("{base_url}/v2/status"))
                .send()
                .await
                .map_err(|error| {
                    DomainError::Transient(format!("Cannot connect to {base_url}: {error}"))
                })?;
            // Never show an unpaired peer's error body to the user.
            if !response.status().is_success() {
                return Err(DomainError::InvalidData(format!(
                    "Cannot read LAN device status ({})",
                    response.status()
                )));
            }
            response
                .json::<LanStatusResponse>()
                .await
                .map_err(|error| DomainError::InvalidData(error.to_string()))?
        };
        if status.status.protocol != "lan-v2" {
            return Err(DomainError::InvalidData(
                "Device does not support LAN Sync v2".to_string(),
            ));
        }
        let announcement = LanDiscoveryAnnouncement {
            device_id: status.status.device_id.ok_or_else(|| {
                DomainError::InvalidData("Missing LAN device identity".to_string())
            })?,
            device_name: status.status.device_name.unwrap_or_default(),
            platform: status.platform,
            port: url::Url::parse(base_url)
                .ok()
                .and_then(|url| url.port_or_known_default())
                .unwrap_or(0),
            spki_sha256: status.status.spki_sha256.unwrap_or_default(),
        };
        super::peer_discovery::validate_announcement(&announcement)?;
        Ok(announcement)
    }

    async fn complete_pairing(
        &self,
        base_urls: &[String],
        spki_sha256: &str,
        expected_device_id: Option<&DeviceId>,
        local_device: &LanDiscoveryAnnouncement,
        device_pubkey: &str,
    ) -> Result<(LanPairCompleteResponse, String), DomainError> {
        let (api, base_url) = tokio::time::timeout(Duration::from_secs(6), async {
            let mut last_error = DomainError::NotFound("No LAN Sync address available".to_string());
            for url in base_urls {
                match probe_endpoint(
                    url,
                    spki_sha256,
                    expected_device_id,
                    &self.product_user_agent,
                )
                .await
                {
                    Ok((api, _)) => return Ok((api, url.clone())),
                    Err(error) => last_error = error,
                }
            }
            Err(last_error)
        })
        .await
        .map_err(|_| DomainError::Transient("Timed out locating LAN Sync device".to_string()))??;
        let client_base_url = routed_advertise_address(&base_url, local_device.port).await?;
        let request = LanPairCompleteRequest {
            device_id: local_device.device_id.clone(),
            device_name: local_device.device_name.clone(),
            device_platform: local_device.platform.clone(),
            device_pubkey: device_pubkey.to_string(),
            client_base_url,
            client_spki_sha256: local_device.spki_sha256.clone(),
        };
        // Once sent, the request may already have been approved. Only address probes are retried.
        let response = api.pair_complete(&request).await?;
        Ok((response, base_url))
    }
}

pub async fn request_peer_pull(
    store: LanPeerStore,
    discovery: &LanPeerDiscovery,
    device_id: &DeviceId,
    options: SyncOperationOptions,
    product_user_agent: &str,
) -> Result<(), DomainError> {
    let peer = store.get_paired_device(device_id).await?;
    let identity = store.load_or_create_identity().await?;

    let (api, status, base_url) = connect_peer(&peer, discovery, product_user_agent).await?;
    ensure_dataset_scope_v1(&status.status, "LAN Sync peer")?;
    if !status
        .status
        .features
        .iter()
        .any(|feature| feature == LAN_PULL_REQUEST_SELECTION_FEATURE_V1)
    {
        return Err(DomainError::InvalidData(
            "LAN Sync peer does not support scoped pull requests".to_string(),
        ));
    }
    ensure_pull_request_overwrite_policy(&status.status, options.overwrite_policy)?;
    let session = api
        .open_session(&identity.device_id, &identity.ed25519_seed)
        .await?;
    store
        .update_paired_device(device_id, |peer| {
            status.update_peer(peer, &base_url);
            peer.grant.permissions = session.granted_permissions;
        })
        .await?;

    api.notify_pull_request(&session.session_token, &options)
        .await
}

pub(crate) async fn connect_peer(
    peer: &LanSyncPairedDevice,
    discovery: &LanPeerDiscovery,
    product_user_agent: &str,
) -> Result<(LanSyncClient, LanStatusResponse, String), DomainError> {
    // Only locating the peer has a short deadline; file transfers keep their existing lifetime.
    tokio::time::timeout(Duration::from_secs(6), async {
        let mut tried = Vec::new();
        let mut last_error = DomainError::NotFound("No LAN Sync address available".to_string());
        for refresh in [false, true] {
            if (refresh || discovery.candidate_urls(&peer.grant.device_id).is_empty())
                && let Err(error) = discovery.discover_devices().await
            {
                tracing::warn!("LAN discovery unavailable; trying known peer addresses: {error}");
            }
            let mut urls = discovery.candidate_urls(&peer.grant.device_id);
            urls.push(peer.base_url.clone());
            for url in urls {
                if tried.contains(&url) {
                    continue;
                }
                tried.push(url.clone());
                match probe_endpoint(
                    &url,
                    &peer.spki_sha256,
                    Some(&peer.grant.device_id),
                    product_user_agent,
                )
                .await
                {
                    Ok((client, status)) => return Ok((client, status, url)),
                    Err(error) => last_error = error,
                }
            }
        }
        Err(last_error)
    })
    .await
    .map_err(|_| {
        DomainError::Transient(
            "Timed out locating LAN Sync device. Refresh and try again.".to_string(),
        )
    })?
}

async fn probe_endpoint(
    base_url: &str,
    spki_sha256: &str,
    expected_device_id: Option<&DeviceId>,
    product_user_agent: &str,
) -> Result<(LanSyncClient, LanStatusResponse), DomainError> {
    let api = LanSyncClient::new(
        base_url.to_string(),
        spki_sha256.to_string(),
        product_user_agent,
    )?;
    let status = tokio::time::timeout(Duration::from_secs(2), api.status())
        .await
        .map_err(|_| {
            DomainError::Transient(format!("LAN Sync device did not respond at {base_url}"))
        })??;
    if status.status.device_id.is_none()
        || expected_device_id
            .is_some_and(|expected| status.status.device_id.as_ref() != Some(expected))
    {
        return Err(DomainError::AuthenticationError(
            "LAN Sync device identity does not match".to_string(),
        ));
    }
    if status.status.protocol != "lan-v2" {
        return Err(DomainError::InvalidData(
            "Device does not support LAN Sync v2".to_string(),
        ));
    }
    Ok((api, status))
}

fn ensure_pull_request_overwrite_policy(
    status: &StatusResponse,
    overwrite_policy: OverwritePolicy,
) -> Result<(), DomainError> {
    if overwrite_policy == OverwritePolicy::PreferNewer
        && !status
            .features
            .iter()
            .any(|feature| feature == LAN_PULL_REQUEST_OVERWRITE_POLICY_FEATURE_V1)
    {
        return Err(DomainError::InvalidData(
            "LAN Sync peer does not support prefer-newer pull requests".to_string(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, Router};
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use tt_contracts::host::HostPlatform;
    use tt_ports::lan_sync::LanInboundRequestHandler;
    use tt_ports::sync::SyncHostEvents;
    use ttsync_contract::dataset::{
        DATASET_POLICY_VERSION, DATASET_SCOPE_FEATURE_V1, DatasetSelection,
    };
    use ttsync_contract::peer::{PeerGrant, Permissions};
    use ttsync_core::dataset::tauri_tavern_default_selection;
    use ttsync_http::server::default_status_response;
    use ttsync_http::tls::{SelfManagedTls, TlsProvider};

    use crate::sync::lan::server::spawn_lan_sync_server;

    const TEST_USER_AGENT: &str = "TauriTavern/test";

    fn install_test_crypto_provider() {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        });
    }

    /// Host events stub that fails mDNS activation immediately so `connect_peer` falls back
    /// deterministically to `peer.base_url` without waiting on the 500ms discovery window.
    struct DisabledDiscoveryHost;

    #[async_trait]
    impl SyncHostEvents for DisabledDiscoveryHost {
        fn publish_sync_job(&self, _event: tt_contracts::sync::SyncJobEvent) {}

        fn publish_automation_status(
            &self,
            _status: tt_contracts::sync_automation::SyncAutomationStatus,
        ) {
        }

        fn publish_automation_toast(
            &self,
            _event: tt_contracts::sync_automation::SyncAutomationToastEvent,
        ) {
        }

        fn report_lan_server_error(&self, _message: String) {}

        fn pairing_completed(&self) {}

        async fn set_lan_discovery_enabled(&self, enabled: bool) -> Result<(), DomainError> {
            if enabled {
                Err(DomainError::Transient(
                    "LAN discovery disabled in test".to_string(),
                ))
            } else {
                Ok(())
            }
        }

        fn publish_lan_devices_changed(
            &self,
            _devices: Vec<tt_contracts::lan_discovery::LanDiscoveredDevice>,
        ) {
        }
    }

    #[derive(Default)]
    struct RecordingPullInboundHandler {
        received: std::sync::Mutex<Vec<(DeviceId, SyncOperationOptions)>>,
    }

    #[async_trait]
    impl LanInboundRequestHandler for RecordingPullInboundHandler {
        async fn complete_pairing(
            &self,
            _request: LanPairCompleteRequest,
        ) -> Result<LanPairCompleteResponse, DomainError> {
            Err(DomainError::AuthenticationError(
                "pairing not expected in pull-request test".to_string(),
            ))
        }

        async fn accept_pull_request(
            &self,
            peer_device_id: DeviceId,
            options: SyncOperationOptions,
        ) -> Result<(), DomainError> {
            self.received
                .lock()
                .expect("received pull request lock")
                .push((peer_device_id, options));
            Ok(())
        }
    }

    struct StubStatusServer {
        addr: SocketAddr,
        spki_sha256: String,
        unexpected_hits: Arc<AtomicUsize>,
        handle: axum_server::Handle<SocketAddr>,
        _task: tokio::task::JoinHandle<()>,
    }

    impl StubStatusServer {
        fn shutdown(self) {
            self.handle.graceful_shutdown(Some(Duration::from_secs(2)));
        }
    }

    async fn spawn_legacy_status_server(
        tls_dir: &std::path::Path,
        peer_device_id: DeviceId,
        features: Vec<String>,
        dataset_policy_version: Option<u32>,
    ) -> StubStatusServer {
        install_test_crypto_provider();
        let tls = SelfManagedTls::load_or_create(tls_dir).expect("create stub TLS");
        let spki_sha256 = tls.spki_sha256().to_string();
        let server_config = tls.server_config().expect("stub server TLS config");
        let tls_config =
            axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(server_config));

        let mut status = default_status_response();
        status.protocol = "lan-v2".to_string();
        status.server = "tauritavern-lan".to_string();
        status.device_id = Some(peer_device_id);
        status.device_name = Some("Legacy Peer".to_string());
        status.spki_sha256 = Some(spki_sha256.clone());
        status.features = features;
        status.dataset_policy_version = dataset_policy_version;

        let status = Arc::new(status);
        let unexpected_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&unexpected_hits);

        let app = Router::new()
            .route(
                "/v2/status",
                get(move || {
                    let status = Arc::clone(&status);
                    async move {
                        Json(LanStatusResponse {
                            status: (*status).clone(),
                            platform: Some("linux".to_string()),
                        })
                    }
                }),
            )
            .fallback(move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "unexpected request beyond /v2/status",
                    )
                }
            });

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("stub local addr");
        let handle = axum_server::Handle::<SocketAddr>::new();
        let server = axum_server::from_tcp_rustls(listener, tls_config)
            .expect("from_tcp_rustls")
            .handle(handle.clone());
        let task = tokio::spawn(async move {
            let _ = server.serve(app.into_make_service()).await;
        });

        StubStatusServer {
            addr,
            spki_sha256,
            unexpected_hits,
            handle,
            _task: task,
        }
    }

    fn status_with_features(features: Vec<&str>) -> StatusResponse {
        let mut status = default_status_response();
        status.features = features.into_iter().map(str::to_string).collect();
        status
    }

    #[test]
    fn ensure_pull_request_overwrite_policy_guards_prefer_newer_capability() {
        let legacy_status = status_with_features(vec![
            DATASET_SCOPE_FEATURE_V1,
            LAN_PULL_REQUEST_SELECTION_FEATURE_V1,
        ]);
        ensure_pull_request_overwrite_policy(&legacy_status, OverwritePolicy::Exact)
            .expect("Exact overwrite policy does not require prefer-newer feature");

        let err =
            ensure_pull_request_overwrite_policy(&legacy_status, OverwritePolicy::PreferNewer)
                .expect_err("PreferNewer must be rejected when feature is absent");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("prefer-newer"));

        let modern_status = status_with_features(vec![
            DATASET_SCOPE_FEATURE_V1,
            LAN_PULL_REQUEST_SELECTION_FEATURE_V1,
            LAN_PULL_REQUEST_OVERWRITE_POLICY_FEATURE_V1,
        ]);
        ensure_pull_request_overwrite_policy(&modern_status, OverwritePolicy::PreferNewer)
            .expect("PreferNewer must be accepted when feature is advertised");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_peer_pull_fails_fast_against_legacy_peers_before_session_or_pull_request() {
        let cases = [
            (
                "missing dataset scope",
                vec![
                    LAN_PULL_REQUEST_SELECTION_FEATURE_V1.to_string(),
                    LAN_PULL_REQUEST_OVERWRITE_POLICY_FEATURE_V1.to_string(),
                ],
                Some(DATASET_POLICY_VERSION),
                OverwritePolicy::Exact,
                "DatasetPolicy",
            ),
            (
                "missing selection capability",
                vec![
                    DATASET_SCOPE_FEATURE_V1.to_string(),
                    LAN_PULL_REQUEST_OVERWRITE_POLICY_FEATURE_V1.to_string(),
                ],
                Some(DATASET_POLICY_VERSION),
                OverwritePolicy::Exact,
                "scoped pull requests",
            ),
            (
                "missing prefer-newer capability",
                vec![
                    DATASET_SCOPE_FEATURE_V1.to_string(),
                    LAN_PULL_REQUEST_SELECTION_FEATURE_V1.to_string(),
                ],
                Some(DATASET_POLICY_VERSION),
                OverwritePolicy::PreferNewer,
                "prefer-newer",
            ),
        ];

        for (label, features, version, overwrite_policy, expected_snippet) in cases {
            let temp = tempfile::tempdir().expect("create temp dir");
            let peer_device_id =
                DeviceId::new("550e8400-e29b-41d4-a716-446655440010".to_string()).unwrap();
            let server = spawn_legacy_status_server(
                &temp.path().join("tls"),
                peer_device_id.clone(),
                features,
                version,
            )
            .await;

            let client_store = LanPeerStore::new(temp.path().join("client"), HostPlatform::Linux);
            client_store
                .upsert_paired_device(LanSyncPairedDevice {
                    platform: Some("linux".to_string()),
                    grant: PeerGrant {
                        device_id: peer_device_id.clone(),
                        device_name: "Legacy Peer".to_string(),
                        public_key: vec![1u8; 32],
                        permissions: Permissions {
                            read: true,
                            write: false,
                            mirror_delete: true,
                        },
                        paired_at_ms: 1,
                        last_sync_ms: None,
                    },
                    base_url: format!("https://127.0.0.1:{}", server.addr.port()),
                    spki_sha256: server.spki_sha256.clone(),
                })
                .await
                .expect("store paired legacy peer");

            let discovery = LanPeerDiscovery::new(Arc::new(DisabledDiscoveryHost));
            let options = SyncOperationOptions {
                selection: tauri_tavern_default_selection(),
                overwrite_policy,
                require_bundle_zstd: false,
            };

            let err = request_peer_pull(
                client_store,
                &discovery,
                &peer_device_id,
                options,
                TEST_USER_AGENT,
            )
            .await
            .expect_err(label);

            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "{label}: expected InvalidData, got {err:?}"
            );
            assert!(
                err.to_string().contains(expected_snippet),
                "{label}: unexpected message: {err}"
            );
            assert_eq!(
                server.unexpected_hits.load(Ordering::SeqCst),
                0,
                "{label}: must fail fast before opening a session or issuing POST /v2/lan/pull-request"
            );

            let _ = discovery.stop().await;
            server.shutdown();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_peer_pull_completes_spki_pinned_ed25519_session_pull_request() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let server_root = temp.path().join("server");
        let client_root = temp.path().join("client");
        let server_store = LanPeerStore::new(server_root.clone(), HostPlatform::Linux);
        let client_store = LanPeerStore::new(client_root, HostPlatform::Macos);

        let server_identity = server_store
            .load_or_create_identity()
            .await
            .expect("server identity");
        let client_identity = client_store
            .load_or_create_identity()
            .await
            .expect("client identity");
        let client_pubkey = URL_SAFE_NO_PAD
            .decode(
                ttsync_core::crypto::device_pubkey_b64url(&client_identity.ed25519_seed)
                    .expect("derive client pubkey"),
            )
            .expect("decode client pubkey");
        let server_pubkey = URL_SAFE_NO_PAD
            .decode(
                ttsync_core::crypto::device_pubkey_b64url(&server_identity.ed25519_seed)
                    .expect("derive server pubkey"),
            )
            .expect("decode server pubkey");

        let granted_permissions = Permissions {
            read: true,
            write: false,
            mirror_delete: true,
        };
        server_store
            .upsert_paired_device(LanSyncPairedDevice {
                platform: Some("macos".to_string()),
                grant: PeerGrant {
                    device_id: client_identity.device_id.clone(),
                    device_name: "Client".to_string(),
                    public_key: client_pubkey,
                    permissions: granted_permissions,
                    paired_at_ms: 100,
                    last_sync_ms: None,
                },
                base_url: "https://127.0.0.1:60001".to_string(),
                spki_sha256: "b".repeat(43),
            })
            .await
            .expect("authorize client on server");

        let inbound = Arc::new(RecordingPullInboundHandler::default());
        let handle = spawn_lan_sync_server(
            "127.0.0.1:0".parse().unwrap(),
            server_root,
            server_store,
            inbound.clone(),
            Arc::new(DisabledDiscoveryHost),
            crate::sync::workspace::empty_database_access(),
        )
        .await
        .expect("spawn LAN sync server");

        let server_url = format!("https://127.0.0.1:{}", handle.addr.port());
        client_store
            .upsert_paired_device(LanSyncPairedDevice {
                platform: None,
                grant: PeerGrant {
                    device_id: server_identity.device_id.clone(),
                    device_name: "Stale Server Name".to_string(),
                    public_key: server_pubkey,
                    permissions: Permissions {
                        read: false,
                        write: false,
                        mirror_delete: false,
                    },
                    paired_at_ms: 100,
                    last_sync_ms: None,
                },
                base_url: server_url.clone(),
                spki_sha256: handle.spki_sha256.clone(),
            })
            .await
            .expect("store server on client");

        let discovery = LanPeerDiscovery::new(Arc::new(DisabledDiscoveryHost));
        let options = SyncOperationOptions {
            selection: DatasetSelection::new(
                DATASET_POLICY_VERSION,
                vec!["settings.core".to_string()],
            ),
            overwrite_policy: OverwritePolicy::PreferNewer,
            require_bundle_zstd: true,
        };

        request_peer_pull(
            client_store.clone(),
            &discovery,
            &server_identity.device_id,
            options.clone(),
            TEST_USER_AGENT,
        )
        .await
        .expect("SPKI-pinned Ed25519 session pull request must succeed");

        {
            let received = inbound.received.lock().expect("received lock");
            assert_eq!(received.len(), 1);
            assert_eq!(received[0].0, client_identity.device_id);
            assert_eq!(received[0].1.selection, options.selection);
            assert_eq!(received[0].1.overwrite_policy, OverwritePolicy::PreferNewer);
            assert!(received[0].1.require_bundle_zstd);
        }

        let updated_peer = client_store
            .get_paired_device(&server_identity.device_id)
            .await
            .expect("load updated peer");
        assert_eq!(updated_peer.base_url, server_url);
        assert_eq!(updated_peer.grant.device_name, server_identity.device_name);
        assert_eq!(updated_peer.platform.as_deref(), Some("linux"));
        assert_eq!(updated_peer.grant.permissions, granted_permissions);

        // Wrong SPKI pin must fail closed before reaching the server's pull-request handler.
        client_store
            .update_paired_device(&server_identity.device_id, |peer| {
                peer.spki_sha256 = "c".repeat(43);
            })
            .await
            .expect("corrupt pin");
        assert!(
            request_peer_pull(
                client_store,
                &discovery,
                &server_identity.device_id,
                options,
                TEST_USER_AGENT,
            )
            .await
            .is_err(),
            "mismatched SPKI pin must reject pull request"
        );
        assert_eq!(inbound.received.lock().expect("received lock").len(), 1);

        let _ = discovery.stop().await;
        handle.shutdown();
    }
}
