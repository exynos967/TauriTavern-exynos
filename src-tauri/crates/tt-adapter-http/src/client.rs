//! Transport rules every outbound client follows:
//! - no request reuses an idle connection;
//! - an HTTP/2 connection that receives nothing for 30 seconds sends a PING;
//! - a connection whose peer has been silent for about five minutes is dead.

use std::sync::{Arc, Once, OnceLock};
use std::time::Duration;

use reqwest::{Client, ClientBuilder};
use tt_domain::errors::DomainError;

use crate::dns::Ipv4First;

const KEEPALIVE_IDLE: Duration = Duration::from_secs(15);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
// Windows fixes the probe count at 10, so the interval alone sets the limit there.
const KEEPALIVE_PROBES: u32 = 10;

pub(crate) fn install_rustls_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        // Workspace dependencies may compile both rustls providers. Choosing the provider already
        // used by reqwest keeps every TLS consumer deterministic instead of relying on features.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

#[cfg(target_os = "android")]
fn build_shared_tls_config() -> Result<rustls::ClientConfig, String> {
    install_rustls_crypto_provider();
    let root_store = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };

    let mut tls_config = rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(tls_config)
}

#[cfg(not(target_os = "android"))]
fn build_shared_tls_config() -> Result<rustls::ClientConfig, String> {
    install_rustls_crypto_provider();
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    let verifier = rustls_platform_verifier::Verifier::new(Arc::clone(&provider))
        .map_err(|error| format!("Failed to initialize platform TLS verifier: {error}"))?;
    let mut tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("Failed to configure TLS protocol versions: {error}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(tls_config)
}

/// Returns a process-wide shared TLS configuration so every HTTP client profile reuses one OS
/// certificate store verifier and TLS session cache instead of reloading platform roots per client.
fn shared_tls_config(http1_only: bool) -> Result<rustls::ClientConfig, DomainError> {
    static SHARED_TLS: OnceLock<Result<rustls::ClientConfig, String>> = OnceLock::new();
    let base = SHARED_TLS
        .get_or_init(build_shared_tls_config)
        .as_ref()
        .map_err(|error| DomainError::InternalError(error.clone()))?;
    let mut config = base.clone();
    if http1_only {
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
    }
    Ok(config)
}

macro_rules! with_transport_rules {
    ($builder:expr, $product_user_agent:expr) => {{
        let builder = $builder
            .user_agent($product_user_agent)
            .pool_max_idle_per_host(0)
            .dns_resolver(Arc::new(Ipv4First))
            .tcp_keepalive(KEEPALIVE_IDLE)
            .tcp_keepalive_interval(KEEPALIVE_INTERVAL)
            .tcp_keepalive_retries(KEEPALIVE_PROBES)
            .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
            .http2_keep_alive_timeout(KEEPALIVE_INTERVAL * KEEPALIVE_PROBES)
            // hyper counts an unpooled connection as idle once its response headers arrive.
            .http2_keep_alive_while_idle(true);
        #[cfg(any(target_os = "android", target_os = "linux"))]
        let builder = builder.tcp_user_timeout(KEEPALIVE_INTERVAL * KEEPALIVE_PROBES);
        builder
    }};
}

pub(crate) fn build_http_client(
    builder: ClientBuilder,
    product_user_agent: &str,
    http1_only: bool,
) -> Result<Client, DomainError> {
    let tls = shared_tls_config(http1_only)?;
    with_transport_rules!(builder, product_user_agent)
        .use_preconfigured_tls(tls)
        .build()
        .map_err(|error| {
            DomainError::InternalError(format!("Failed to build HTTP client: {error}"))
        })
}

pub(crate) fn configure_blocking_http_client(
    builder: reqwest::blocking::ClientBuilder,
    product_user_agent: &str,
    use_shared_tls: bool,
) -> Result<reqwest::blocking::ClientBuilder, DomainError> {
    let builder = with_transport_rules!(builder, product_user_agent);
    #[cfg(target_os = "android")]
    let attach_shared_tls = {
        let _ = use_shared_tls;
        true
    };
    #[cfg(not(target_os = "android"))]
    let attach_shared_tls = use_shared_tls;

    if attach_shared_tls {
        let tls = shared_tls_config(false)?;
        Ok(builder.use_preconfigured_tls(tls))
    } else {
        Ok(builder)
    }
}
