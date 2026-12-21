use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tauri::Manager;
use tauri::http::header::{
    ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderValue, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use tauri::http::{Method, Request, Response, StatusCode, Uri};
use thiserror::Error;

pub const SANDBOX_PROTOCOL_SCHEME: &str = "tt-sandbox";
pub const MAX_SANDBOX_DOCUMENTS: usize = 128;
pub const MAX_SANDBOX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SANDBOX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
pub const UNCONSUMED_SANDBOX_DOC_TTL: Duration = Duration::from_secs(30);
pub const SANDBOX_CSP: &str = "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' 'wasm-unsafe-eval' data: blob:; style-src 'unsafe-inline' data: blob: https:; img-src data: blob: https: http:; media-src data: blob: https: http:; font-src data: blob: https:; connect-src data: blob:; object-src 'none'; base-uri 'none'; form-action 'none'";

const MIN_TOKEN_LEN: usize = 16;
const MAX_TOKEN_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SandboxDocumentError {
    #[error("Sandbox document exceeds maximum size of {limit_bytes} bytes (got {byte_len} bytes)")]
    DocumentTooLarge { byte_len: usize, limit_bytes: usize },

    #[error(
        "Sandbox document store resource exhausted: active unconsumed documents occupy capacity ({document_count}/{max_documents} documents, {total_bytes}/{max_total_bytes} bytes, incoming {incoming_bytes} bytes)"
    )]
    ResourceExhausted {
        document_count: usize,
        max_documents: usize,
        total_bytes: usize,
        max_total_bytes: usize,
        incoming_bytes: usize,
    },
}

struct SandboxDocumentEntry {
    html: Arc<str>,
    byte_len: usize,
    fetched: bool,
    created_at: Instant,
}

#[derive(Default)]
struct SandboxDocumentStoreInner {
    documents: HashMap<String, SandboxDocumentEntry>,
    order: VecDeque<String>,
    total_bytes: usize,
}

/// Ephemeral in-memory store backing the `tt-sandbox` custom URI scheme protocol.
///
/// Managed as Tauri application state so sandboxed card/script iframes receive an
/// independent document CSP without weakening the main window's `script-src`.
pub struct SandboxDocumentStore {
    max_documents: usize,
    max_document_bytes: usize,
    max_total_bytes: usize,
    unconsumed_ttl: Duration,
    inner: Mutex<SandboxDocumentStoreInner>,
}

impl Default for SandboxDocumentStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SandboxDocumentStore {
    pub fn new() -> Self {
        Self::with_limits(
            MAX_SANDBOX_DOCUMENTS,
            MAX_SANDBOX_DOCUMENT_BYTES,
            MAX_SANDBOX_TOTAL_BYTES,
            UNCONSUMED_SANDBOX_DOC_TTL,
        )
    }

    pub fn with_limits(
        max_documents: usize,
        max_document_bytes: usize,
        max_total_bytes: usize,
        unconsumed_ttl: Duration,
    ) -> Self {
        Self {
            max_documents: max_documents.max(1),
            max_document_bytes,
            max_total_bytes,
            unconsumed_ttl,
            inner: Mutex::new(SandboxDocumentStoreInner::default()),
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, SandboxDocumentStoreInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn fits_budget(&self, doc_count: usize, total_bytes: usize, incoming_bytes: usize) -> bool {
        doc_count < self.max_documents
            && incoming_bytes <= self.max_total_bytes.saturating_sub(total_bytes)
    }

    fn reclaim_capacity(
        &self,
        inner: &mut SandboxDocumentStoreInner,
        incoming_bytes: usize,
        now: Instant,
    ) -> Result<(), SandboxDocumentError> {
        if self.fits_budget(inner.documents.len(), inner.total_bytes, incoming_bytes) {
            return Ok(());
        }

        let mut projected_count = inner.documents.len();
        let mut projected_bytes = inner.total_bytes;
        let mut evict_indices = Vec::new();

        // Phase 1: Reclaim oldest already-fetched documents in FIFO order.
        for (idx, token) in inner.order.iter().enumerate() {
            if self.fits_budget(projected_count, projected_bytes, incoming_bytes) {
                break;
            }
            if let Some(entry) = inner.documents.get(token)
                && entry.fetched
            {
                evict_indices.push(idx);
                projected_count = projected_count.saturating_sub(1);
                projected_bytes = projected_bytes.saturating_sub(entry.byte_len);
            }
        }

        // Phase 2: Reclaim oldest expired unconsumed documents only if Phase 1 was insufficient.
        if !self.fits_budget(projected_count, projected_bytes, incoming_bytes) {
            for (idx, token) in inner.order.iter().enumerate() {
                if self.fits_budget(projected_count, projected_bytes, incoming_bytes) {
                    break;
                }
                if let Some(entry) = inner.documents.get(token)
                    && !entry.fetched
                    && now.saturating_duration_since(entry.created_at) >= self.unconsumed_ttl
                {
                    evict_indices.push(idx);
                    projected_count = projected_count.saturating_sub(1);
                    projected_bytes = projected_bytes.saturating_sub(entry.byte_len);
                }
            }
        }

        if !self.fits_budget(projected_count, projected_bytes, incoming_bytes) {
            return Err(SandboxDocumentError::ResourceExhausted {
                document_count: inner.documents.len(),
                max_documents: self.max_documents,
                total_bytes: inner.total_bytes,
                max_total_bytes: self.max_total_bytes,
                incoming_bytes,
            });
        }

        evict_indices.sort_unstable();
        for idx in evict_indices.into_iter().rev() {
            if let Some(token) = inner.order.remove(idx)
                && let Some(removed) = inner.documents.remove(&token)
            {
                inner.total_bytes = inner.total_bytes.saturating_sub(removed.byte_len);
            }
        }

        Ok(())
    }

    pub fn register(&self, html: String) -> Result<String, SandboxDocumentError> {
        self.register_at(html, Instant::now())
    }

    pub(crate) fn register_at(
        &self,
        html: String,
        now: Instant,
    ) -> Result<String, SandboxDocumentError> {
        let byte_len = html.len();
        let effective_doc_limit = self.max_document_bytes.min(self.max_total_bytes);
        if byte_len > effective_doc_limit {
            return Err(SandboxDocumentError::DocumentTooLarge {
                byte_len,
                limit_bytes: effective_doc_limit,
            });
        }

        let mut inner = self.lock_inner();
        self.reclaim_capacity(&mut inner, byte_len, now)?;

        let token = loop {
            let candidate = uuid::Uuid::new_v4().simple().to_string();
            if !inner.documents.contains_key(&candidate) {
                break candidate;
            }
        };

        let html: Arc<str> = Arc::from(html);
        inner.documents.insert(
            token.clone(),
            SandboxDocumentEntry {
                html,
                byte_len,
                fetched: false,
                created_at: now,
            },
        );
        inner.order.push_back(token.clone());
        inner.total_bytes = inner
            .total_bytes
            .checked_add(byte_len)
            .expect("sandbox document store total_bytes must not overflow within max_total_bytes");
        Ok(token)
    }

    pub fn get(&self, token: &str) -> Option<Arc<str>> {
        self.get_at(token, Instant::now())
    }

    pub(crate) fn get_at(&self, token: &str, _now: Instant) -> Option<Arc<str>> {
        if !is_valid_sandbox_token(token) {
            return None;
        }
        let mut inner = self.lock_inner();
        let entry = inner.documents.get_mut(token)?;
        entry.fetched = true;
        Some(Arc::clone(&entry.html))
    }

    pub fn revoke(&self, token: &str) {
        if !is_valid_sandbox_token(token) {
            return;
        }
        let mut inner = self.lock_inner();
        if let Some(removed) = inner.documents.remove(token) {
            inner.total_bytes = inner.total_bytes.saturating_sub(removed.byte_len);
            inner.order.retain(|existing| existing != token);
        }
    }

    pub fn clear(&self) {
        let mut inner = self.lock_inner();
        inner.documents.clear();
        inner.order.clear();
        inner.total_bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.lock_inner().total_bytes
    }
}

pub(crate) fn is_valid_sandbox_token(token: &str) -> bool {
    (MIN_TOKEN_LEN..=MAX_TOKEN_LEN).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
}

fn extract_token_from_uri(uri: &Uri) -> Option<&str> {
    if uri.query().is_some() {
        return None;
    }
    let token = uri.path().strip_prefix('/')?;
    is_valid_sandbox_token(token).then_some(token)
}

fn apply_common_security_headers(response: &mut Response<Cow<'static, [u8]>>) {
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
}

fn ok_html_response(html: Arc<str>) -> Response<Cow<'static, [u8]>> {
    let mut response = Response::new(Cow::Owned(html.as_bytes().to_vec()));
    *response.status_mut() = StatusCode::OK;
    apply_common_security_headers(&mut response);
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SANDBOX_CSP),
    );
    response
}

fn not_found_response() -> Response<Cow<'static, [u8]>> {
    let mut response = Response::new(Cow::Borrowed(b"Not Found".as_slice()));
    *response.status_mut() = StatusCode::NOT_FOUND;
    apply_common_security_headers(&mut response);
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'"),
    );
    response
}

fn method_not_allowed_response() -> Response<Cow<'static, [u8]>> {
    let mut response = Response::new(Cow::Borrowed(b"Method Not Allowed".as_slice()));
    *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    apply_common_security_headers(&mut response);
    let headers = response.headers_mut();
    headers.insert(ALLOW, HeaderValue::from_static("GET"));
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'"),
    );
    response
}

pub fn handle_sandbox_protocol_request_with_store(
    store: &SandboxDocumentStore,
    request: &Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    if request.method() != Method::GET {
        return method_not_allowed_response();
    }

    let Some(token) = extract_token_from_uri(request.uri()) else {
        return not_found_response();
    };

    match store.get(token) {
        Some(html) => ok_html_response(html),
        None => not_found_response(),
    }
}

pub fn handle_sandbox_protocol_request<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    request: &Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    if request.method() != Method::GET {
        return method_not_allowed_response();
    }

    let Some(store) = app_handle.try_state::<SandboxDocumentStore>() else {
        return not_found_response();
    };

    handle_sandbox_protocol_request_with_store(store.inner(), request)
}

#[cfg(test)]
mod tests {
    use tauri::http::header::ACCESS_CONTROL_ALLOW_ORIGIN;

    use super::*;

    fn build_request(method: &str, uri: &str) -> Request<Vec<u8>> {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Vec::new())
            .expect("valid test request")
    }

    #[test]
    fn register_and_fetch_returns_200_with_security_headers_and_csp() {
        let store = SandboxDocumentStore::new();
        let html = "<!DOCTYPE html><html><body><script>1+1</script></body></html>".to_string();
        let token = store.register(html.clone()).expect("register succeeds");
        assert!(is_valid_sandbox_token(&token));
        assert_eq!(token.len(), 32);
        assert_eq!(store.total_bytes(), html.len());

        for uri in [
            format!("tt-sandbox://localhost/{token}"),
            format!("http://tt-sandbox.localhost/{token}"),
            format!("https://tt-sandbox.localhost/{token}"),
            format!("/{token}"),
        ] {
            let request = build_request("GET", &uri);
            let response = handle_sandbox_protocol_request_with_store(&store, &request);

            assert_eq!(response.status(), StatusCode::OK, "uri={uri}");
            assert_eq!(response.body().as_ref(), html.as_bytes(), "uri={uri}");
            assert_eq!(
                response.headers().get(CONTENT_TYPE),
                Some(&HeaderValue::from_static("text/html; charset=utf-8"))
            );
            assert_eq!(
                response.headers().get(CACHE_CONTROL),
                Some(&HeaderValue::from_static("no-store"))
            );
            assert_eq!(
                response.headers().get(REFERRER_POLICY),
                Some(&HeaderValue::from_static("no-referrer"))
            );
            assert_eq!(
                response.headers().get(X_CONTENT_TYPE_OPTIONS),
                Some(&HeaderValue::from_static("nosniff"))
            );
            let csp = response
                .headers()
                .get(CONTENT_SECURITY_POLICY)
                .and_then(|value| value.to_str().ok())
                .expect("CSP header must be present");
            assert_eq!(csp, SANDBOX_CSP);
            assert!(csp.contains("connect-src data: blob:"));
            assert!(!csp.contains("ipc:"));
            assert!(!csp.contains("tauri:"));
            assert!(!csp.contains("tt-ext:"));
            assert!(
                response
                    .headers()
                    .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none()
            );
        }
    }

    #[test]
    fn get_returns_zero_copy_arc_clone() {
        let store = SandboxDocumentStore::new();
        let html = "<p>shared-body</p>".to_string();
        let token = store.register(html).expect("register succeeds");

        let first = store.get(&token).expect("first get succeeds");
        let second = store.get(&token).expect("second get succeeds");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn revoke_removes_document_reclaims_total_bytes_and_is_idempotent() {
        let store = SandboxDocumentStore::new();
        let html = "<h1>sandbox</h1>".to_string();
        let token = store.register(html.clone()).expect("register succeeds");
        assert_eq!(store.total_bytes(), html.len());
        let request = build_request("GET", &format!("tt-sandbox://localhost/{token}"));

        assert_eq!(
            handle_sandbox_protocol_request_with_store(&store, &request).status(),
            StatusCode::OK
        );

        store.revoke(&token);
        assert_eq!(store.total_bytes(), 0);
        assert!(store.get(&token).is_none());
        assert_eq!(
            handle_sandbox_protocol_request_with_store(&store, &request).status(),
            StatusCode::NOT_FOUND
        );

        // Idempotent second revoke and invalid-token revoke must not panic or underflow.
        store.revoke(&token);
        store.revoke("../etc/passwd");
        store.revoke("");
        assert_eq!(store.total_bytes(), 0);
    }

    #[test]
    fn non_get_methods_return_405_without_marking_fetched() {
        let t0 = Instant::now();
        let store = SandboxDocumentStore::with_limits(1, 1024, 1024, Duration::from_secs(30));
        let token = store
            .register_at("<p>ok</p>".to_string(), t0)
            .expect("register succeeds");

        for method in ["POST", "PUT", "DELETE", "HEAD", "OPTIONS", "PATCH"] {
            for uri in [
                format!("tt-sandbox://localhost/{token}"),
                "tt-sandbox://localhost/invalid".to_string(),
            ] {
                let request = build_request(method, &uri);
                let response = handle_sandbox_protocol_request_with_store(&store, &request);

                assert_eq!(
                    response.status(),
                    StatusCode::METHOD_NOT_ALLOWED,
                    "method={method} uri={uri}"
                );
                assert_eq!(
                    response.headers().get(ALLOW),
                    Some(&HeaderValue::from_static("GET"))
                );
                assert_eq!(
                    response.headers().get(CACHE_CONTROL),
                    Some(&HeaderValue::from_static("no-store"))
                );
            }
        }

        // Rejected non-GET requests must NOT mark the token as fetched.
        let err = store
            .register_at("<p>blocked</p>".to_string(), t0 + Duration::from_secs(1))
            .expect_err("unconsumed token must remain protected after 405 responses");
        assert!(matches!(
            err,
            SandboxDocumentError::ResourceExhausted { .. }
        ));

        // A real 200 OK GET marks the token as fetched, allowing subsequent eviction.
        let ok_request = build_request("GET", &format!("tt-sandbox://localhost/{token}"));
        assert_eq!(
            handle_sandbox_protocol_request_with_store(&store, &ok_request).status(),
            StatusCode::OK
        );
        let replacement = store
            .register_at("<p>next</p>".to_string(), t0 + Duration::from_secs(2))
            .expect("fetched token can now be evicted");
        assert!(store.get(&token).is_none());
        assert_eq!(store.get(&replacement).as_deref(), Some("<p>next</p>"));
    }

    #[test]
    fn path_traversal_and_bad_tokens_return_404() {
        let store = SandboxDocumentStore::new();
        let token = store
            .register("<p>secret</p>".to_string())
            .expect("register succeeds");
        let uppercase_token = token.to_ascii_uppercase();
        let too_short = "abcdef012345678";
        let too_long = "a".repeat(65);
        let unknown_valid = "0123456789abcdef0123456789abcdef";

        for bad_token in [
            "",
            too_short,
            too_long.as_str(),
            uppercase_token.as_str(),
            "../0123456789abcdef",
            "0123456789abcdef/extra",
            "0123456789abcdef\\extra",
            "%2e%2e/0123456789abcdef",
            "0123456789abcdef-1234",
            "0123456789abcdef_1234",
        ] {
            assert!(
                !is_valid_sandbox_token(bad_token),
                "expected invalid token: {bad_token}"
            );
            assert!(store.get(bad_token).is_none());
        }

        for uri in [
            "tt-sandbox://localhost/".to_string(),
            format!("tt-sandbox://{token}"),
            format!("tt-sandbox://localhost/{too_short}"),
            format!("tt-sandbox://localhost/{too_long}"),
            format!("tt-sandbox://localhost/{uppercase_token}"),
            format!("tt-sandbox://localhost/{unknown_valid}"),
            format!("tt-sandbox://localhost/../{token}"),
            format!("tt-sandbox://localhost/%2e%2e/{token}"),
            format!("tt-sandbox://localhost/{token}/extra"),
            format!("tt-sandbox://localhost//{token}"),
            format!("tt-sandbox://localhost/{token}?query=1"),
        ] {
            let request = build_request("GET", &uri);
            let response = handle_sandbox_protocol_request_with_store(&store, &request);
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "uri={uri}");
        }
    }

    #[test]
    fn register_enforces_size_cap() {
        assert_eq!(MAX_SANDBOX_DOCUMENT_BYTES, 8 * 1024 * 1024);
        assert_eq!(MAX_SANDBOX_TOTAL_BYTES, 32 * 1024 * 1024);
        assert_eq!(UNCONSUMED_SANDBOX_DOC_TTL, Duration::from_secs(30));

        let store = SandboxDocumentStore::with_limits(4, 16, 64, Duration::from_secs(30));
        let exact = "x".repeat(16);
        let token = store
            .register(exact.clone())
            .expect("exact limit should succeed");
        assert_eq!(store.total_bytes(), 16);
        assert_eq!(store.get(&token).as_deref(), Some(exact.as_str()));

        let oversized = "x".repeat(17);
        let err = store
            .register(oversized)
            .expect_err("document above limit must be rejected");
        assert_eq!(
            err,
            SandboxDocumentError::DocumentTooLarge {
                byte_len: 17,
                limit_bytes: 16,
            }
        );
        assert!(err.to_string().contains("exceeds maximum size"));
        assert_eq!(store.total_bytes(), 16);
        assert!(store.get(&token).is_some());
    }

    #[test]
    fn capacity_evicts_oldest_fetched_documents_fifo_and_accounts_for_revokes() {
        let t0 = Instant::now();
        let store = SandboxDocumentStore::with_limits(3, 1024, 4096, Duration::from_secs(30));
        let t1 = store.register_at("doc-1".to_string(), t0).expect("doc 1");
        let t2 = store.register_at("doc-2".to_string(), t0).expect("doc 2");
        let t3 = store.register_at("doc-3".to_string(), t0).expect("doc 3");
        assert_eq!(store.total_bytes(), 15);

        // Revoking t2 frees one slot and its bytes so inserting t4 must NOT evict t1 yet.
        store.revoke(&t2);
        assert_eq!(store.total_bytes(), 10);
        let t4 = store.register_at("doc-4".to_string(), t0).expect("doc 4");
        assert_eq!(store.total_bytes(), 15);

        // Fetching marks t1, t3, t4 as consumed.
        assert_eq!(store.get_at(&t1, t0).as_deref(), Some("doc-1"));
        assert!(store.get_at(&t2, t0).is_none());
        assert_eq!(store.get_at(&t3, t0).as_deref(), Some("doc-3"));
        assert_eq!(store.get_at(&t4, t0).as_deref(), Some("doc-4"));

        // Store is now full (t1, t3, t4 all fetched); inserting t5 evicts oldest (t1).
        let t5 = store.register_at("doc-5".to_string(), t0).expect("doc 5");
        assert_eq!(store.total_bytes(), 15);
        assert!(store.get_at(&t1, t0).is_none());
        assert_eq!(store.get_at(&t3, t0).as_deref(), Some("doc-3"));
        assert_eq!(store.get_at(&t4, t0).as_deref(), Some("doc-4"));
        assert_eq!(store.get_at(&t5, t0).as_deref(), Some("doc-5"));

        // Verify default capacity (128) evicts the 1st fetched document on the 129th insert.
        let default_store = SandboxDocumentStore::new();
        let mut tokens = Vec::with_capacity(MAX_SANDBOX_DOCUMENTS + 1);
        for index in 0..MAX_SANDBOX_DOCUMENTS {
            let token = default_store
                .register_at(format!("doc-{index}"), t0)
                .expect("register within default doc cap");
            assert!(default_store.get_at(&token, t0).is_some());
            tokens.push(token);
        }
        tokens.push(
            default_store
                .register_at(format!("doc-{MAX_SANDBOX_DOCUMENTS}"), t0)
                .expect("129th insert evicts oldest fetched doc"),
        );
        assert!(default_store.get_at(&tokens[0], t0).is_none());
        assert_eq!(
            default_store.get_at(&tokens[1], t0).as_deref(),
            Some("doc-1")
        );
        assert_eq!(
            default_store
                .get_at(&tokens[MAX_SANDBOX_DOCUMENTS], t0)
                .as_deref(),
            Some("doc-128")
        );
    }

    #[test]
    fn total_byte_budget_evicts_fetched_docs_first_custom_and_default_32mib() {
        let t0 = Instant::now();

        // Custom small byte budget: 20 bytes total, 10 documents max.
        let store = SandboxDocumentStore::with_limits(10, 16, 20, Duration::from_secs(30));
        let u1 = store
            .register_at("a".repeat(8), t0)
            .expect("unconsumed u1 (8B)");
        let f1 = store
            .register_at("b".repeat(6), t0)
            .expect("fetched f1 (6B)");
        let f2 = store
            .register_at("c".repeat(6), t0)
            .expect("fetched f2 (6B)");
        assert_eq!(store.total_bytes(), 20);

        // Only f1 and f2 are fetched; u1 remains unconsumed and protected.
        assert!(store.get_at(&f1, t0).is_some());
        assert!(store.get_at(&f2, t0).is_some());

        // Inserting 10B needs 10B freed: must evict BOTH f1 (6B) and f2 (6B) while preserving u1 (8B).
        let incoming = store
            .register_at("d".repeat(10), t0 + Duration::from_secs(1))
            .expect("evicting fetched docs frees enough byte budget");
        assert_eq!(store.total_bytes(), 18);
        assert!(store.get_at(&f1, t0).is_none());
        assert!(store.get_at(&f2, t0).is_none());
        assert_eq!(
            store.get_at(&u1, t0).as_deref(),
            Some("a".repeat(8).as_str())
        );
        assert_eq!(
            store.get_at(&incoming, t0).as_deref(),
            Some("d".repeat(10).as_str())
        );

        // Default 32 MiB byte budget: 4 x 8 MiB fills the total budget with only 4 docs.
        let default_store = SandboxDocumentStore::new();
        let eight_mib = "x".repeat(MAX_SANDBOX_DOCUMENT_BYTES);
        let d1 = default_store
            .register_at(eight_mib.clone(), t0)
            .expect("8 MiB #1");
        let d2 = default_store
            .register_at(eight_mib.clone(), t0)
            .expect("8 MiB #2");
        let d3 = default_store
            .register_at(eight_mib.clone(), t0)
            .expect("8 MiB #3");
        let d4 = default_store
            .register_at(eight_mib.clone(), t0)
            .expect("8 MiB #4");
        assert_eq!(default_store.total_bytes(), MAX_SANDBOX_TOTAL_BYTES);

        // All 4 are fresh unconsumed: a 5th 1-byte doc must be rejected rather than evicting them.
        let err = default_store
            .register_at("!".to_string(), t0 + Duration::from_secs(5))
            .expect_err("fresh unconsumed docs must block 32 MiB budget exhaustion");
        assert!(matches!(
            err,
            SandboxDocumentError::ResourceExhausted { .. }
        ));
        assert_eq!(default_store.total_bytes(), MAX_SANDBOX_TOTAL_BYTES);

        // Fetching d1 makes it eligible for budget eviction.
        assert!(
            default_store
                .get_at(&d1, t0 + Duration::from_secs(6))
                .is_some()
        );
        let d5 = default_store
            .register_at(eight_mib, t0 + Duration::from_secs(7))
            .expect("fetched d1 should be evicted to fit d5 within 32 MiB");
        assert_eq!(default_store.total_bytes(), MAX_SANDBOX_TOTAL_BYTES);
        assert!(default_store.get_at(&d1, t0).is_none());
        assert!(default_store.get_at(&d2, t0).is_some());
        assert!(default_store.get_at(&d3, t0).is_some());
        assert!(default_store.get_at(&d4, t0).is_some());
        assert!(default_store.get_at(&d5, t0).is_some());

        default_store.revoke(&d2);
        assert_eq!(
            default_store.total_bytes(),
            MAX_SANDBOX_TOTAL_BYTES - MAX_SANDBOX_DOCUMENT_BYTES
        );
        default_store.clear();
        assert_eq!(default_store.total_bytes(), 0);
    }

    #[test]
    fn fresh_unconsumed_docs_are_protected_and_return_resource_exhausted() {
        let t0 = Instant::now();
        let ttl = Duration::from_secs(30);

        // Document-count exhaustion with fresh unconsumed docs.
        let store = SandboxDocumentStore::with_limits(2, 1024, 4096, ttl);
        let u1 = store.register_at("u1".to_string(), t0).expect("u1");
        let u2 = store
            .register_at("u2".to_string(), t0 + Duration::from_secs(5))
            .expect("u2");

        let err = store
            .register_at("u3".to_string(), t0 + Duration::from_secs(29))
            .expect_err("must refuse rather than evict fresh unconsumed doc");
        assert_eq!(
            err,
            SandboxDocumentError::ResourceExhausted {
                document_count: 2,
                max_documents: 2,
                total_bytes: 4,
                max_total_bytes: 4096,
                incoming_bytes: 2,
            }
        );
        assert_eq!(store.total_bytes(), 4);

        // Both original unconsumed docs remain intact and retrievable.
        assert_eq!(store.get_at(&u1, t0).as_deref(), Some("u1"));
        assert_eq!(store.get_at(&u2, t0).as_deref(), Some("u2"));

        // Byte-budget exhaustion with mixed fetched + fresh unconsumed docs preserves fetched doc on failure.
        let budget_store = SandboxDocumentStore::with_limits(4, 16, 20, ttl);
        let fetched = budget_store
            .register_at("a".repeat(8), t0)
            .expect("fetched 8B");
        assert!(budget_store.get_at(&fetched, t0).is_some());
        let fresh = budget_store
            .register_at("b".repeat(10), t0)
            .expect("fresh 10B");

        // Incoming 12B cannot fit even if `fetched` (8B) is evicted, because `fresh` (10B) is protected.
        let err = budget_store
            .register_at("c".repeat(12), t0 + Duration::from_secs(10))
            .expect_err("cannot satisfy 12B while 10B fresh unconsumed doc is protected");
        assert!(matches!(
            err,
            SandboxDocumentError::ResourceExhausted { .. }
        ));
        assert_eq!(budget_store.total_bytes(), 18);
        assert!(budget_store.get_at(&fetched, t0).is_some());
        assert!(budget_store.get_at(&fresh, t0).is_some());
    }

    #[test]
    fn expired_unconsumed_docs_can_be_reclaimed_after_fetched_docs() {
        let t0 = Instant::now();
        let ttl = Duration::from_secs(30);
        let store = SandboxDocumentStore::with_limits(3, 1024, 4096, ttl);

        // Queue order: [expired_u1 (t0), fetched_f1 (t0+5s), fresh_u2 (t0+20s)]
        let expired_u1 = store
            .register_at("expired-u1".to_string(), t0)
            .expect("expired_u1");
        let fetched_f1 = store
            .register_at("fetched-f1".to_string(), t0 + Duration::from_secs(5))
            .expect("fetched_f1");
        assert!(
            store
                .get_at(&fetched_f1, t0 + Duration::from_secs(6))
                .is_some()
        );
        let fresh_u2 = store
            .register_at("fresh-u2".to_string(), t0 + Duration::from_secs(20))
            .expect("fresh_u2");

        // At t0 + 30s, expired_u1 is past TTL, fetched_f1 is fetched, fresh_u2 is within TTL (10s old).
        // Phase 1 must still evict fetched_f1 BEFORE Phase 2 touches expired_u1!
        let d4 = store
            .register_at("doc-4".to_string(), t0 + Duration::from_secs(30))
            .expect("evicts fetched_f1 first");
        assert!(
            store
                .get_at(&fetched_f1, t0 + Duration::from_secs(30))
                .is_none()
        );

        // Now queue is [expired_u1 (expired), fresh_u2 (fresh), d4 (fresh)].
        // Next insert at t0 + 31s has no fetched docs left, so Phase 2 reclaims expired_u1!
        let d5 = store
            .register_at("doc-5".to_string(), t0 + Duration::from_secs(31))
            .expect("evicts expired_u1 in phase 2");
        assert!(
            store
                .get_at(&expired_u1, t0 + Duration::from_secs(31))
                .is_none()
        );

        // Now queue is [fresh_u2 (11s old), d4 (1s old), d5 (0s old)] — all fresh unconsumed.
        let err = store
            .register_at("doc-6".to_string(), t0 + Duration::from_secs(31))
            .expect_err("all remaining docs are fresh unconsumed");
        assert!(matches!(
            err,
            SandboxDocumentError::ResourceExhausted { .. }
        ));

        // At t0 + 50s, fresh_u2 (created at t0 + 20s) reaches exact TTL (30s) and becomes reclaimable.
        let d6 = store
            .register_at("doc-6".to_string(), t0 + Duration::from_secs(50))
            .expect("fresh_u2 is now expired at exact TTL boundary");
        assert!(
            store
                .get_at(&fresh_u2, t0 + Duration::from_secs(50))
                .is_none()
        );
        assert_eq!(
            store.get_at(&d4, t0 + Duration::from_secs(50)).as_deref(),
            Some("doc-4")
        );
        assert_eq!(
            store.get_at(&d5, t0 + Duration::from_secs(50)).as_deref(),
            Some("doc-5")
        );
        assert_eq!(
            store.get_at(&d6, t0 + Duration::from_secs(50)).as_deref(),
            Some("doc-6")
        );
        assert_eq!(
            store.total_bytes(),
            "doc-4".len() + "doc-5".len() + "doc-6".len()
        );
    }

    #[test]
    fn clear_removes_all_registered_documents_and_resets_total_bytes() {
        let store = SandboxDocumentStore::new();
        let t1 = store.register("doc-1".to_string()).expect("doc 1");
        let t2 = store.register("doc-2".to_string()).expect("doc 2");
        assert_eq!(store.total_bytes(), "doc-1".len() + "doc-2".len());

        store.clear();

        assert_eq!(store.total_bytes(), 0);
        assert!(store.get(&t1).is_none());
        assert!(store.get(&t2).is_none());
    }
}
