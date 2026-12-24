use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use reqwest::header::{CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Response, StatusCode, Url};

use tt_adapter_http::{HttpClientPool, HttpClientProfile, upstream};
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::cors_proxy_repository::{
    CorsProxyRepository, CorsProxyRequest, CorsProxyResponse, Headers,
};

pub struct HttpCorsProxyRepository {
    http_clients: Arc<HttpClientPool>,
}

impl HttpCorsProxyRepository {
    pub fn new(http_clients: Arc<HttpClientPool>) -> Self {
        Self { http_clients }
    }
}

#[async_trait]
impl CorsProxyRepository for HttpCorsProxyRepository {
    async fn send(&self, request: CorsProxyRequest) -> Result<CorsProxyResponse, DomainError> {
        let client = self
            .http_clients
            .user_endpoint_client(HttpClientProfile::CorsProxy, request.url.as_str())?;
        let method = Method::from_bytes(request.method.as_bytes()).map_err(|_| {
            DomainError::InvalidData(format!("Invalid CORS proxy method: {}", request.method))
        })?;

        let mut headers = header_map(request.headers)?;
        // Fetch states an empty POST or PUT body; hyper omits Content-Length for every empty body.
        if request.body.is_empty() && matches!(method, Method::POST | Method::PUT) {
            headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        }
        let response = client
            .request(method.clone(), request.url)
            .headers(headers)
            .body(request.body)
            .send()
            .await
            .map_err(upstream::request_failure)?;

        let status = response.status();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
            .collect();
        let body = has_content(&method, status)
            .then(|| Box::new(ResponseBody::new(response)) as Box<dyn ByteReader>);
        Ok(CorsProxyResponse {
            status: status.as_u16(),
            headers,
            body,
        })
    }
}

fn header_map(headers: Headers) -> Result<HeaderMap, DomainError> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            DomainError::InvalidData(format!("Invalid CORS proxy header name: {name}"))
        })?;
        let value = HeaderValue::from_bytes(&value).map_err(|_| {
            DomainError::InvalidData(format!("Invalid value for CORS proxy header {name}"))
        })?;
        map.append(name, value);
    }
    Ok(map)
}

/// HTTP gives responses to HEAD, and 204, 205 and 304 responses, no content.
fn has_content(method: &Method, status: StatusCode) -> bool {
    *method != Method::HEAD
        && !matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
}

/// Each read returns what has arrived, so a streamed body reaches the page as the target sends it.
struct ResponseBody {
    endpoint: Url,
    response: Response,
    pending: Bytes,
}

impl ResponseBody {
    fn new(response: Response) -> Self {
        Self {
            endpoint: response.url().clone(),
            response,
            pending: Bytes::new(),
        }
    }
}

#[async_trait]
impl ByteReader for ResponseBody {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError> {
        if max_bytes == 0 {
            return Ok(Vec::new());
        }
        while self.pending.is_empty() {
            match self
                .response
                .chunk()
                .await
                .map_err(|error| upstream::body_failure(error, &self.endpoint))?
            {
                Some(chunk) => self.pending = chunk,
                None => return Ok(Vec::new()),
            }
        }
        let chunk = if self.pending.len() <= max_bytes {
            std::mem::take(&mut self.pending)
        } else {
            self.pending.split_to(max_bytes)
        };
        Ok(chunk.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use tt_ports::settings::HttpClientPoolRuntime;

    use super::*;

    #[tokio::test]
    async fn forwards_the_request_and_streams_the_response_unchanged() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (release_rest, rest_released) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 201 Created\r\nContent-Type: audio/mpeg\r\nX-Trace: \xe9\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n\x00\xff\x01\x02\r\n")
                .await
                .unwrap();
            rest_released.await.unwrap();
            stream
                .write_all(b"2\r\n\xfe\x80\r\n0\r\n\r\n")
                .await
                .unwrap();
            request
        });

        let pool = HttpClientPool::new("TauriTavern/test");
        pool.allow_user_endpoints(std::slice::from_ref(&origin));
        let response = HttpCorsProxyRepository::new(Arc::new(pool))
            .send(CorsProxyRequest {
                url: format!("{origin}/v1/tts?format=mp3").parse().unwrap(),
                method: "POST".to_string(),
                headers: vec![
                    ("content-type".to_string(), b"application/msgpack".to_vec()),
                    ("x-voice".to_string(), vec![0xe9]),
                ],
                body: vec![0x00, 0xff, 0xfe, 0x80],
            })
            .await
            .unwrap();

        assert_eq!(response.status, 201);
        assert!(
            response
                .headers
                .contains(&("content-type".to_string(), b"audio/mpeg".to_vec()))
        );
        assert!(
            response
                .headers
                .contains(&("x-trace".to_string(), vec![0xe9]))
        );

        let mut body = response.body.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), read_bytes(&mut body, 4))
            .await
            .expect("bytes reach the reader before the body ends");
        assert_eq!(first, [0x00, 0xff, 0x01, 0x02]);
        release_rest.send(()).unwrap();
        assert_eq!(read_bytes(&mut body, usize::MAX).await, [0xfe, 0x80]);

        let request = server.await.unwrap();
        for expected in [
            &b"POST /v1/tts?format=mp3 HTTP/1.1\r\n"[..],
            b"\r\ncontent-type: application/msgpack\r\n",
            b"\r\nx-voice: \xe9\r\n",
            b"\r\n\r\n\x00\xff\xfe\x80",
        ] {
            assert!(
                request
                    .windows(expected.len())
                    .any(|window| window == expected),
                "{}",
                String::from_utf8_lossy(expected)
            );
        }
    }

    #[tokio::test]
    async fn rejects_unauthorized_origin_before_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let probe = tokio::spawn(async move {
            tokio::select! {
                accepted = listener.accept() => {
                    accepted.expect("accept");
                    true
                }
                _ = stop_rx => false,
            }
        });

        let repository =
            HttpCorsProxyRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")));
        let error = repository
            .send(CorsProxyRequest {
                url: format!("{origin}/v1/data").parse().unwrap(),
                method: "GET".to_string(),
                headers: Vec::new(),
                body: Vec::new(),
            })
            .await
            .err()
            .expect("unauthorized origin must be rejected");

        let _ = stop_tx.send(());
        let accepted = probe.await.unwrap();
        assert!(!accepted, "unauthorized origin must never be contacted");
        assert!(
            matches!(&error, DomainError::InvalidData(message) if message.contains("requires approval")),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn rejects_invalid_method_header_name_and_crlf_header_value() {
        let origin = "http://127.0.0.1:9".to_string();
        let pool = HttpClientPool::new("TauriTavern/test");
        pool.allow_user_endpoints(std::slice::from_ref(&origin));
        let repository = HttpCorsProxyRepository::new(Arc::new(pool));
        let url: Url = format!("{origin}/proxy").parse().unwrap();

        for method in ["", "GET /evil", "POST\r\n"] {
            let error = repository
                .send(CorsProxyRequest {
                    url: url.clone(),
                    method: method.to_string(),
                    headers: Vec::new(),
                    body: Vec::new(),
                })
                .await
                .err()
                .expect("invalid method must fail");
            assert!(
                matches!(&error, DomainError::InvalidData(message) if message.contains("Invalid CORS proxy method")),
                "method={method:?}, error={error}"
            );
        }

        for header_name in ["", "bad header", "x-bad\r\nname"] {
            let error = repository
                .send(CorsProxyRequest {
                    url: url.clone(),
                    method: "GET".to_string(),
                    headers: vec![(header_name.to_string(), b"ok".to_vec())],
                    body: Vec::new(),
                })
                .await
                .err()
                .expect("invalid header name must fail");
            assert!(
                matches!(&error, DomainError::InvalidData(message) if message.contains("Invalid CORS proxy header name")),
                "header_name={header_name:?}, error={error}"
            );
        }

        for header_value in [
            &b"ok\r\nX-Injected: yes"[..],
            b"line1\nline2",
            b"bad\rvalue",
        ] {
            let error = repository
                .send(CorsProxyRequest {
                    url: url.clone(),
                    method: "GET".to_string(),
                    headers: vec![("x-test".to_string(), header_value.to_vec())],
                    body: Vec::new(),
                })
                .await
                .err()
                .expect("CRLF header value must fail");
            assert!(
                matches!(&error, DomainError::InvalidData(message) if message.contains("Invalid value for CORS proxy header")),
                "header_value={header_value:?}, error={error}"
            );
        }
    }

    #[tokio::test]
    async fn treats_head_204_205_and_304_as_empty_body_and_injects_content_length_for_empty_post_and_put()
     {
        for (method, raw_response, expected_status, expect_body) in [
            (
                "HEAD",
                &b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\nConnection: close\r\n\r\n"[..],
                200_u16,
                false,
            ),
            (
                "GET",
                b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                204,
                false,
            ),
            (
                "GET",
                b"HTTP/1.1 205 Reset Content\r\nConnection: close\r\n\r\n",
                205,
                false,
            ),
            (
                "GET",
                b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n",
                304,
                false,
            ),
            (
                "GET",
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                200,
                true,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                stream.write_all(raw_response).await.unwrap();
                request
            });

            let pool = HttpClientPool::new("TauriTavern/test");
            pool.allow_user_endpoints(std::slice::from_ref(&origin));
            let response = HttpCorsProxyRepository::new(Arc::new(pool))
                .send(CorsProxyRequest {
                    url: format!("{origin}/resource").parse().unwrap(),
                    method: method.to_string(),
                    headers: Vec::new(),
                    body: Vec::new(),
                })
                .await
                .unwrap();

            assert_eq!(
                response.status, expected_status,
                "{method} {expected_status}"
            );
            assert_eq!(
                response.body.is_some(),
                expect_body,
                "{method} {expected_status}"
            );
            if let Some(mut body) = response.body {
                assert!(body.read_chunk(16).await.unwrap().is_empty());
            }
            let _ = server.await.unwrap();
        }

        for (method, expect_content_length_zero) in [("POST", true), ("PUT", true), ("GET", false)]
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                request
            });

            let pool = HttpClientPool::new("TauriTavern/test");
            pool.allow_user_endpoints(std::slice::from_ref(&origin));
            let response = HttpCorsProxyRepository::new(Arc::new(pool))
                .send(CorsProxyRequest {
                    url: format!("{origin}/submit").parse().unwrap(),
                    method: method.to_string(),
                    headers: Vec::new(),
                    body: Vec::new(),
                })
                .await
                .unwrap();
            assert_eq!(response.status, 204);

            let request = String::from_utf8_lossy(&server.await.unwrap()).to_ascii_lowercase();
            assert_eq!(
                request.contains("\r\ncontent-length: 0\r\n"),
                expect_content_length_zero,
                "method={method}, request={request}"
            );
        }
    }

    #[tokio::test]
    async fn response_body_read_chunk_handles_zero_limit_and_cross_chunk_fragmentation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (release_rest, rest_released) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n6\r\n012345\r\n",
                )
                .await
                .unwrap();
            rest_released.await.unwrap();
            stream
                .write_all(b"4\r\n6789\r\n6\r\nabcdef\r\n0\r\n\r\n")
                .await
                .unwrap();
        });

        let pool = HttpClientPool::new("TauriTavern/test");
        pool.allow_user_endpoints(std::slice::from_ref(&origin));
        let mut body = HttpCorsProxyRepository::new(Arc::new(pool))
            .send(CorsProxyRequest {
                url: format!("{origin}/stream").parse().unwrap(),
                method: "GET".to_string(),
                headers: Vec::new(),
                body: Vec::new(),
            })
            .await
            .unwrap()
            .body
            .expect("200 response must expose body");

        assert!(body.read_chunk(0).await.unwrap().is_empty());

        let mut collected = Vec::new();
        let first = body.read_chunk(2).await.unwrap();
        assert_eq!(first, b"01");
        collected.extend_from_slice(&first);

        // Zero-byte read while pending bytes remain buffered must not drop or advance data.
        assert!(body.read_chunk(0).await.unwrap().is_empty());

        let second = tokio::time::timeout(Duration::from_secs(5), body.read_chunk(3))
            .await
            .expect("remaining buffered bytes must arrive without waiting for chunk 2")
            .unwrap();
        assert_eq!(second, b"234");
        collected.extend_from_slice(&second);

        // Requesting more than remains in the first chunk returns the tail without blocking for chunk 2.
        let tail = tokio::time::timeout(Duration::from_secs(5), body.read_chunk(5))
            .await
            .expect("buffered tail must arrive before later chunks are released")
            .unwrap();
        assert_eq!(tail, b"5");
        collected.extend_from_slice(&tail);

        release_rest.send(()).unwrap();

        let mut planned_limits = [0_usize, 1, 3, 0, 2, 4].into_iter();
        loop {
            let limit = planned_limits.next().unwrap_or(16);
            let chunk = body.read_chunk(limit).await.unwrap();
            assert!(chunk.len() <= limit);
            if limit == 0 {
                assert!(chunk.is_empty());
                continue;
            }
            if chunk.is_empty() {
                break;
            }
            collected.extend_from_slice(&chunk);
        }

        assert!(body.read_chunk(8).await.unwrap().is_empty());
        assert_eq!(collected, b"0123456789abcdef");
        server.await.unwrap();
    }

    async fn read_bytes(body: &mut Box<dyn ByteReader>, limit: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        while bytes.len() < limit {
            let chunk = body.read_chunk(64).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        bytes
    }

    async fn read_request(stream: &mut TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0, "client closed the connection early");
            request.extend_from_slice(&buffer[..read]);
            let Some(head_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .map_or(0, |value| value.trim().parse::<usize>().unwrap());
            if request.len() >= head_end + 4 + length {
                return request;
            }
        }
    }
}
