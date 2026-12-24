use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tt_adapter_http::{HttpClientPool, HttpClientProfile};
use tt_domain::errors::DomainError;
use tt_ports::vertex_ai_auth::VertexAiAccessTokenProvider;

use crate::provider_response;

const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const GOOGLE_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const JWT_BEARER_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const JWT_LIFETIME_SECONDS: u64 = 60 * 60;
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct CachedAccessToken {
    value: String,
    // Google judges expiry by wall time, which keeps running while the device sleeps.
    refresh_at: SystemTime,
}

#[derive(Deserialize)]
struct ServiceAccountKey {
    client_email: String,
    private_key: String,
    private_key_id: Option<String>,
}

#[derive(Serialize)]
struct ServiceAccountClaims<'a> {
    iss: &'a str,
    scope: &'static str,
    aud: &'static str,
    iat: u64,
    exp: u64,
}

#[derive(Deserialize)]
struct AccessTokenResponse {
    access_token: String,
    expires_in: u64,
}

static ACCESS_TOKEN_CACHE: OnceLock<RwLock<HashMap<String, CachedAccessToken>>> = OnceLock::new();

/// HTTP adapter implementing [`VertexAiAccessTokenProvider`] with the shared in-process
/// Google OAuth2 service-account token cache.
pub struct HttpVertexAiAccessTokenProvider {
    http_clients: Arc<HttpClientPool>,
}

impl HttpVertexAiAccessTokenProvider {
    pub fn new(http_clients: Arc<HttpClientPool>) -> Self {
        Self { http_clients }
    }
}

#[async_trait]
impl VertexAiAccessTokenProvider for HttpVertexAiAccessTokenProvider {
    async fn get_service_account_access_token(
        &self,
        service_account_json: &str,
    ) -> Result<String, DomainError> {
        get_service_account_access_token(&self.http_clients, service_account_json).await
    }
}

pub(crate) async fn get_service_account_access_token(
    http_clients: &HttpClientPool,
    service_account_json: &str,
) -> Result<String, DomainError> {
    get_service_account_access_token_at(http_clients, service_account_json, GOOGLE_OAUTH_TOKEN_URL)
        .await
}

async fn get_service_account_access_token_at(
    http_clients: &HttpClientPool,
    service_account_json: &str,
    token_url: &str,
) -> Result<String, DomainError> {
    let cache_key = sha256_hex(service_account_json);
    let cached = {
        let cache = access_token_cache().read().await;
        cache
            .get(&cache_key)
            .filter(|token| token.refresh_at > SystemTime::now())
            .cloned()
    };
    if let Some(cached) = cached {
        return Ok(cached.value);
    }

    // Concurrent misses may refresh twice; add per-credential singleflight only if
    // OAuth traffic becomes measurable.
    let service_account_key = serde_json::from_str::<ServiceAccountKey>(service_account_json)
        .map_err(|error| {
            DomainError::InvalidData(format!(
                "Vertex AI service account JSON parse failed: {error}"
            ))
        })?;
    if service_account_key.client_email.trim().is_empty() {
        return Err(DomainError::InvalidData(
            "Vertex AI service account JSON is missing client_email".to_string(),
        ));
    }

    let assertion = service_account_assertion(&service_account_key)?;
    let response = request_access_token(http_clients, token_url, &assertion).await?;
    if response.access_token.trim().is_empty() {
        return Err(DomainError::InternalError(
            "Vertex AI access token response is missing token".to_string(),
        ));
    }

    let refresh_after =
        Duration::from_secs(response.expires_in).saturating_sub(TOKEN_REFRESH_MARGIN);
    let cached = CachedAccessToken {
        value: response.access_token,
        refresh_at: SystemTime::now() + refresh_after,
    };
    access_token_cache()
        .write()
        .await
        .insert(cache_key, cached.clone());
    Ok(cached.value)
}

fn access_token_cache() -> &'static RwLock<HashMap<String, CachedAccessToken>> {
    ACCESS_TOKEN_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn service_account_assertion(
    service_account_key: &ServiceAccountKey,
) -> Result<String, DomainError> {
    let issued_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "System clock cannot create Vertex AI service account assertion: {error}"
            ))
        })?
        .as_secs();
    let claims = ServiceAccountClaims {
        iss: service_account_key.client_email.trim(),
        scope: CLOUD_PLATFORM_SCOPE,
        aud: GOOGLE_OAUTH_TOKEN_URL,
        iat: issued_at,
        exp: issued_at + JWT_LIFETIME_SECONDS,
    };
    let mut header = Header::new(Algorithm::RS256);
    header.kid = service_account_key.private_key_id.clone();
    let key =
        EncodingKey::from_rsa_pem(service_account_key.private_key.as_bytes()).map_err(|error| {
            DomainError::InvalidData(format!(
                "Vertex AI service account private key is invalid: {error}"
            ))
        })?;

    encode(&header, &claims, &key).map_err(|error| {
        DomainError::InvalidData(format!(
            "Vertex AI service account assertion signing failed: {error}"
        ))
    })
}

async fn request_access_token(
    http_clients: &HttpClientPool,
    token_url: &str,
    assertion: &str,
) -> Result<AccessTokenResponse, DomainError> {
    let request = http_clients
        .client(HttpClientProfile::ProviderAuthentication)?
        .post(token_url)
        .form(&[
            ("grant_type", JWT_BEARER_GRANT_TYPE),
            ("assertion", assertion),
        ]);
    let response = provider_response::send_checked(
        request,
        "Google OAuth",
        "Vertex AI service account access token request failed",
    )
    .await?;

    response
        .json::<AccessTokenResponse>()
        .await
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Vertex AI access token response is invalid: {error}"
            ))
        })
}

fn sha256_hex(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    let digest = Sha256::digest(input.as_bytes());
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Receiver};
    use std::thread::{self, JoinHandle};

    use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
    use serde::Deserialize;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tt_domain::models::settings::RequestProxySettings;
    use url::form_urlencoded;

    use super::*;

    const TEST_PUBLIC_KEY: &str = r#"-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAyRE6rHuNR0QbHO3H3Kt2
pOKGVhQqGZXInOduQNxXzuKlvQTLUTv4l4sggh5/CYYi/cvI+SXVT9kPWSKXxJXB
Xd/4LkvcPuUakBoAkfh+eiFVMh2VrUyWyj3MFl0HTVF9KwRXLAcwkREiS3npThHR
yIxuy0ZMeZfxVL5arMhw1SRELB8HoGfG/AtH89BIE9jDBHZ9dLelK9a184zAf8Lw
oPLxvJb3Il5nncqPcSfKDDodMFBIMc4lQzDKL5gvmiXLXB1AGLm8KBjfE8s3L5xq
i+yUod+j8MtvIj812dkS4QMiRVN/by2h3ZY8LYVGrqZXZTcgn2ujn8uKjXLZVD5T
dQIDAQAB
-----END PUBLIC KEY-----"#;

    const TEST_PRIVATE_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDJETqse41HRBsc
7cfcq3ak4oZWFCoZlcic525A3FfO4qW9BMtRO/iXiyCCHn8JhiL9y8j5JdVP2Q9Z
IpfElcFd3/guS9w+5RqQGgCR+H56IVUyHZWtTJbKPcwWXQdNUX0rBFcsBzCRESJL
eelOEdHIjG7LRkx5l/FUvlqsyHDVJEQsHwegZ8b8C0fz0EgT2MMEdn10t6Ur1rXz
jMB/wvCg8vG8lvciXmedyo9xJ8oMOh0wUEgxziVDMMovmC+aJctcHUAYubwoGN8T
yzcvnGqL7JSh36Pwy28iPzXZ2RLhAyJFU39vLaHdljwthUaupldlNyCfa6Ofy4qN
ctlUPlN1AgMBAAECggEAdESTQjQ70O8QIp1ZSkCYXeZjuhj081CK7jhhp/4ChK7J
GlFQZMwiBze7d6K84TwAtfQGZhQ7km25E1kOm+3hIDCoKdVSKch/oL54f/BK6sKl
qlIzQEAenho4DuKCm3I4yAw9gEc0DV70DuMTR0LEpYyXcNJY3KNBOTjN5EYQAR9s
2MeurpgK2MdJlIuZaIbzSGd+diiz2E6vkmcufJLtmYUT/k/ddWvEtz+1DnO6bRHh
xuuDMeJA/lGB/EYloSLtdyCF6sII6C6slJJtgfb0bPy7l8VtL5iDyz46IKyzdyzW
tKAn394dm7MYR1RlUBEfqFUyNK7C+pVMVoTwCC2V4QKBgQD64syfiQ2oeUlLYDm4
CcKSP3RnES02bcTyEDFSuGyyS1jldI4A8GXHJ/lG5EYgiYa1RUivge4lJrlNfjyf
dV230xgKms7+JiXqag1FI+3mqjAgg4mYiNjaao8N8O3/PD59wMPeWYImsWXNyeHS
55rUKiHERtCcvdzKl4u35ZtTqQKBgQDNKnX2bVqOJ4WSqCgHRhOm386ugPHfy+8j
m6cicmUR46ND6ggBB03bCnEG9OtGisxTo/TuYVRu3WP4KjoJs2LD5fwdwJqpgtHl
yVsk45Y1Hfo+7M6lAuR8rzCi6kHHNb0HyBmZjysHWZsn79ZM+sQnLpgaYgQGRbKV
DZWlbw7g7QKBgQCl1u+98UGXAP1jFutwbPsx40IVszP4y5ypCe0gqgon3UiY/G+1
zTLp79GGe/SjI2VpQ7AlW7TI2A0bXXvDSDi3/5Dfya9ULnFXv9yfvH1QwWToySpW
Kvd1gYSoiX84/WCtjZOr0e0HmLIb0vw0hqZA4szJSqoxQgvF22EfIWaIaQKBgQCf
34+OmMYw8fEvSCPxDxVvOwW2i7pvV14hFEDYIeZKW2W1HWBhVMzBfFB5SE8yaCQy
pRfOzj9aKOCm2FjjiErVNpkQoi6jGtLvScnhZAt/lr2TXTrl8OwVkPrIaN0bG/AS
aUYxmBPCpXu3UjhfQiWqFq/mFyzlqlgvuCc9g95HPQKBgAscKP8mLxdKwOgX8yFW
GcZ0izY/30012ajdHY+/QK5lsMoxTnn0skdS+spLxaS5ZEO4qvPVb8RAoCkWMMal
2pOhmquJQVDPDLuZHdrIiKiDM20dy9sMfHygWcZjQ4WSxf/J7T9canLZIXFhHAZT
3wc9h4G8BBCtWN2TN/LsGZdB
-----END PRIVATE KEY-----"#;

    #[tokio::test]
    async fn token_exchange_uses_updated_request_proxy() {
        let first_proxy = capture_proxy("502 Bad Gateway", "proxy unavailable");
        let second_proxy = capture_proxy(
            "200 OK",
            r#"{"access_token":"access-token","expires_in":3600}"#,
        );
        let pool = HttpClientPool::new("TauriTavern/test");
        let service_account_json = json!({
            "client_email": "proxy-test@example.test",
            "private_key": TEST_PRIVATE_KEY,
            "private_key_id": "test-key"
        })
        .to_string();

        pool.apply_request_proxy_settings(&proxy_settings(&first_proxy.url))
            .unwrap();
        get_service_account_access_token_at(
            &pool,
            &service_account_json,
            "http://oauth.invalid/token",
        )
        .await
        .unwrap_err();
        let first_request = first_proxy.request();

        pool.apply_request_proxy_settings(&proxy_settings(&second_proxy.url))
            .unwrap();
        let token = get_service_account_access_token_at(
            &pool,
            &service_account_json,
            "http://oauth.invalid/token",
        )
        .await
        .unwrap();
        let second_request = second_proxy.request();

        assert_eq!(token, "access-token");
        for request in [&first_request, &second_request] {
            assert!(request.starts_with("POST http://oauth.invalid/token HTTP/1.1\r\n"));
            assert!(request.contains("grant_type="));
            assert!(request.contains("assertion="));
        }

        pool.block_requests_for_invalid_proxy();
        assert_eq!(
            get_service_account_access_token_at(
                &pool,
                &service_account_json,
                "http://oauth.invalid/token",
            )
            .await
            .unwrap(),
            "access-token"
        );

        first_proxy.finish();
        second_proxy.finish();
    }

    fn proxy_settings(url: &str) -> RequestProxySettings {
        RequestProxySettings {
            enabled: true,
            url: url.to_string(),
            bypass: Vec::new(),
        }
    }

    struct CaptureProxy {
        url: String,
        request_rx: Receiver<String>,
        handle: JoinHandle<()>,
    }

    impl CaptureProxy {
        fn request(&self) -> String {
            self.request_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("proxy request")
        }

        fn finish(self) {
            self.handle.join().expect("proxy thread");
        }
    }

    fn capture_proxy(status: &'static str, body: &'static str) -> CaptureProxy {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        let url = format!("http://{}", listener.local_addr().expect("proxy address"));
        let (request_tx, request_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept proxy request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone proxy stream"));
            let mut request = String::new();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("read request header");
                if line == "\r\n" {
                    request.push_str(&line);
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().expect("content length");
                }
                request.push_str(&line);
            }
            let mut request_body = vec![0; content_length];
            reader
                .read_exact(&mut request_body)
                .expect("read request body");
            request.push_str(&String::from_utf8(request_body).expect("UTF-8 request body"));
            request_tx.send(request).expect("report proxy request");

            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("write proxy response");
        });

        CaptureProxy {
            url,
            request_rx,
            handle,
        }
    }

    #[derive(Debug, Deserialize)]
    struct DecodedClaims {
        iss: String,
        scope: String,
        aud: String,
        iat: u64,
        exp: u64,
    }

    fn verify_rs256_assertion(assertion: &str, expected_kid: Option<&str>) -> DecodedClaims {
        let header = decode_header(assertion).expect("JWT header should decode");
        assert_eq!(header.alg, Algorithm::RS256);
        assert_eq!(header.kid.as_deref(), expected_kid);

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[GOOGLE_OAUTH_TOKEN_URL]);
        let decoding_key =
            DecodingKey::from_rsa_pem(TEST_PUBLIC_KEY.as_bytes()).expect("valid test public key");
        decode::<DecodedClaims>(assertion, &decoding_key, &validation)
            .expect("RS256 signature and standard claims should verify")
            .claims
    }

    #[test]
    fn service_account_assertion_signs_valid_rs256_jwt_with_expected_claims() {
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let key = ServiceAccountKey {
            client_email: "  vertex-claims@example.test  ".to_string(),
            private_key: TEST_PRIVATE_KEY.to_string(),
            private_key_id: Some("kid-123".to_string()),
        };

        let jwt = service_account_assertion(&key).unwrap();
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = verify_rs256_assertion(&jwt, Some("kid-123"));

        assert_eq!(claims.iss, "vertex-claims@example.test");
        assert_eq!(claims.scope, CLOUD_PLATFORM_SCOPE);
        assert_eq!(claims.aud, GOOGLE_OAUTH_TOKEN_URL);
        assert!(claims.iat >= before && claims.iat <= after);
        assert_eq!(claims.exp, claims.iat + 3600);

        let key_without_kid = ServiceAccountKey {
            client_email: "no-kid@example.test".to_string(),
            private_key: TEST_PRIVATE_KEY.to_string(),
            private_key_id: None,
        };
        let jwt_no_kid = service_account_assertion(&key_without_kid).unwrap();
        let claims_no_kid = verify_rs256_assertion(&jwt_no_kid, None);
        assert_eq!(claims_no_kid.iss, "no-kid@example.test");
    }

    #[tokio::test]
    async fn access_token_cache_refreshes_when_expires_in_at_or_below_margin_and_caches_above() {
        let pool = HttpClientPool::new("TauriTavern/test");

        // Case 1: expires_in <= 60 (at/below refresh margin boundary) must refresh on every call.
        let boundary_server = spawn_token_endpoint(vec![
            r#"{"access_token":"boundary-token-1","expires_in":60}"#.to_string(),
            r#"{"access_token":"boundary-token-2","expires_in":30}"#.to_string(),
            r#"{"access_token":"boundary-token-3","expires_in":60}"#.to_string(),
        ])
        .await;
        let boundary_sa = json!({
            "client_email": "refresh-boundary-60@example.test",
            "private_key": TEST_PRIVATE_KEY,
            "private_key_id": "boundary-kid"
        })
        .to_string();

        let first = get_service_account_access_token_at(&pool, &boundary_sa, boundary_server.url())
            .await
            .unwrap();
        let second =
            get_service_account_access_token_at(&pool, &boundary_sa, boundary_server.url())
                .await
                .unwrap();
        let third = get_service_account_access_token_at(&pool, &boundary_sa, boundary_server.url())
            .await
            .unwrap();
        assert_eq!(first, "boundary-token-1");
        assert_eq!(second, "boundary-token-2");
        assert_eq!(third, "boundary-token-3");

        let form_bodies = boundary_server.finish().await;
        assert_eq!(form_bodies.len(), 3);
        for body in form_bodies {
            let params: HashMap<String, String> = form_urlencoded::parse(body.as_bytes())
                .into_owned()
                .collect();
            assert_eq!(
                params.get("grant_type").map(String::as_str),
                Some(JWT_BEARER_GRANT_TYPE)
            );
            let assertion = params.get("assertion").expect("assertion form param");
            let claims = verify_rs256_assertion(assertion, Some("boundary-kid"));
            assert_eq!(claims.iss, "refresh-boundary-60@example.test");
            assert_eq!(claims.scope, CLOUD_PLATFORM_SCOPE);
            assert_eq!(claims.aud, GOOGLE_OAUTH_TOKEN_URL);
        }

        // Case 2: expires_in == 300 (well above 60s margin) is cached and avoids a second request.
        let cached_server = spawn_token_endpoint(vec![
            r#"{"access_token":"cached-token-1","expires_in":300}"#.to_string(),
        ])
        .await;
        let cached_sa = json!({
            "client_email": "cached-above-60@example.test",
            "private_key": TEST_PRIVATE_KEY,
            "private_key_id": "cached-kid"
        })
        .to_string();

        let first_cached =
            get_service_account_access_token_at(&pool, &cached_sa, cached_server.url())
                .await
                .unwrap();
        let second_cached =
            get_service_account_access_token_at(&pool, &cached_sa, cached_server.url())
                .await
                .unwrap();
        assert_eq!(first_cached, "cached-token-1");
        assert_eq!(second_cached, "cached-token-1");
        assert_eq!(cached_server.finish().await.len(), 1);
    }

    #[tokio::test]
    async fn access_token_rejects_missing_email_and_empty_token_response() {
        let pool = HttpClientPool::new("TauriTavern/test");
        let missing_email = json!({
            "client_email": "   ",
            "private_key": TEST_PRIVATE_KEY
        })
        .to_string();
        let err = get_service_account_access_token_at(&pool, &missing_email, "http://127.0.0.1:1")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("missing client_email"));

        let empty_server = spawn_token_endpoint(vec![
            r#"{"access_token":"   ","expires_in":3600}"#.to_string(),
        ])
        .await;
        let valid_sa = json!({
            "client_email": "empty-token-response@example.test",
            "private_key": TEST_PRIVATE_KEY
        })
        .to_string();
        let err = get_service_account_access_token_at(&pool, &valid_sa, empty_server.url())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("missing token"));
        assert_eq!(empty_server.finish().await.len(), 1);
    }

    struct TokenEndpointServer {
        url: String,
        handle: Option<tokio::task::JoinHandle<Vec<String>>>,
    }

    impl TokenEndpointServer {
        fn url(&self) -> &str {
            &self.url
        }

        async fn finish(mut self) -> Vec<String> {
            let handle = self.handle.take().expect("token server already finished");
            handle.await.expect("token endpoint task failed")
        }
    }

    impl Drop for TokenEndpointServer {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                handle.abort();
            }
        }
    }

    async fn spawn_token_endpoint(responses: Vec<String>) -> TokenEndpointServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind token endpoint");
        let url = format!(
            "http://{}/token",
            listener.local_addr().expect("token endpoint addr")
        );
        let handle = tokio::spawn(async move {
            let mut bodies = Vec::with_capacity(responses.len());
            for response_body in responses {
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept())
                        .await
                        .expect("timed out waiting for token request")
                        .expect("accept token request");
                let req_body = read_http_form_body(&mut stream).await;
                bodies.push(req_body);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write token response");
            }
            bodies
        });
        TokenEndpointServer {
            url,
            handle: Some(handle),
        }
    }

    async fn read_http_form_body(stream: &mut tokio::net::TcpStream) -> String {
        let mut bytes = Vec::new();
        let header_end = loop {
            let mut buffer = [0_u8; 1024];
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
                .await
                .expect("timed out reading request headers")
                .expect("read header");
            assert!(read > 0, "client closed connection before headers");
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break index;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]);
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
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
                .await
                .expect("timed out reading request body")
                .expect("read form body");
            assert!(read > 0, "client closed connection before full body");
            bytes.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8(bytes[header_end + 4..expected_len].to_vec()).expect("utf-8 form body")
    }
}
