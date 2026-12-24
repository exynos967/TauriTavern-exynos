use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::TryStreamExt;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, HeaderMap, HeaderName, LOCATION};
use reqwest::{Response, StatusCode};
use tokio::io::{AsyncWriteExt, BufWriter};
use url::Url;

use tt_adapter_http::{HttpClientPool, HttpClientProfile, upstream};
use tt_domain::errors::DomainError;
use tt_ports::external_import::{
    DownloadByteLimit, DownloadSources, DownloadedFile, ExternalImportDownloader,
};

const MAX_REDIRECTS: usize = 5;

pub struct HttpExternalImportDownloader {
    http_clients: Arc<HttpClientPool>,
}

impl HttpExternalImportDownloader {
    pub fn new(http_clients: Arc<HttpClientPool>) -> Self {
        Self { http_clients }
    }

    async fn get(
        &self,
        mut url: Url,
        sources: &dyn DownloadSources,
    ) -> Result<Response, DomainError> {
        let client = self.http_clients.client(HttpClientProfile::Download)?;
        for _ in 0..=MAX_REDIRECTS {
            sources.allow(&url).await?;
            let response = client
                .get(url)
                .send()
                .await
                .map_err(upstream::request_failure)?;
            match redirect_target(&response)? {
                Some(next) => url = next,
                None if response.status().is_success() => return Ok(response),
                None => {
                    return Err(DomainError::InternalError(format!(
                        "{} responded with HTTP {}",
                        response.url().origin().ascii_serialization(),
                        response.status()
                    )));
                }
            }
        }
        Err(DomainError::InternalError(format!(
            "Download exceeded {MAX_REDIRECTS} redirects"
        )))
    }
}

#[async_trait]
impl ExternalImportDownloader for HttpExternalImportDownloader {
    async fn fetch_bytes(
        &self,
        url: Url,
        limit: DownloadByteLimit,
        sources: &dyn DownloadSources,
    ) -> Result<Vec<u8>, DomainError> {
        let response = self.get(url, sources).await?;
        if response
            .content_length()
            .is_some_and(|length| length > limit.max_bytes as u64)
        {
            return Err(limit_error(limit));
        }

        read_limited_response(response, limit).await
    }

    async fn fetch_to_file(
        &self,
        url: Url,
        path: &Path,
        sources: &dyn DownloadSources,
    ) -> Result<DownloadedFile, DomainError> {
        let response = self.get(url, sources).await?;
        let content_type = header_string(response.headers(), CONTENT_TYPE);
        let content_disposition = header_string(response.headers(), CONTENT_DISPOSITION);
        let file = tokio::fs::File::create(path)
            .await
            .map_err(internal_error)?;
        let endpoint = response.url().clone();
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream
            .try_next()
            .await
            .map_err(|error| upstream::body_failure(error, &endpoint))?
        {
            writer.write_all(&chunk).await.map_err(internal_error)?;
        }
        writer.flush().await.map_err(internal_error)?;
        Ok(DownloadedFile {
            content_type,
            content_disposition,
        })
    }
}

fn redirect_target(response: &Response) -> Result<Option<Url>, DomainError> {
    let status = response.status();
    if !matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) {
        return Ok(None);
    }
    response
        .headers()
        .get(LOCATION)
        .and_then(|location| location.to_str().ok())
        .and_then(|location| response.url().join(location).ok())
        .filter(|target| matches!(target.scheme(), "http" | "https"))
        .map(Some)
        .ok_or_else(|| {
            DomainError::InternalError(format!(
                "{} responded with HTTP {status} without a usable Location",
                response.url().origin().ascii_serialization()
            ))
        })
}

async fn read_limited_response(
    response: reqwest::Response,
    limit: DownloadByteLimit,
) -> Result<Vec<u8>, DomainError> {
    let mut bytes = Vec::new();
    let endpoint = response.url().clone();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream
        .try_next()
        .await
        .map_err(|error| upstream::body_failure(error, &endpoint))?
    {
        let next_len = bytes
            .len()
            .checked_add(chunk.len())
            .ok_or_else(|| limit_error(limit))?;
        if next_len > limit.max_bytes {
            return Err(limit_error(limit));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn header_string(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

fn limit_error(limit: DownloadByteLimit) -> DomainError {
    DomainError::InvalidData(format!(
        "{} must be <= {} bytes",
        limit.label, limit.max_bytes
    ))
}

fn internal_error(error: impl std::fmt::Display) -> DomainError {
    DomainError::InternalError(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use super::*;

    struct OneOrigin {
        origin: String,
        asked: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DownloadSources for OneOrigin {
        async fn allow(&self, url: &Url) -> Result<(), DomainError> {
            self.asked.lock().unwrap().push(url.to_string());
            if url.origin().ascii_serialization() == self.origin {
                Ok(())
            } else {
                Err(DomainError::Cancelled("refused".to_string()))
            }
        }
    }

    struct AllowAll {
        asked: Mutex<Vec<String>>,
    }

    impl AllowAll {
        fn new() -> Self {
            Self {
                asked: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl DownloadSources for AllowAll {
        async fn allow(&self, url: &Url) -> Result<(), DomainError> {
            self.asked.lock().unwrap().push(url.to_string());
            Ok(())
        }
    }

    fn test_downloader() -> HttpExternalImportDownloader {
        HttpExternalImportDownloader::new(Arc::new(HttpClientPool::new("TauriTavern/test")))
    }

    fn write_chunk(stream: &mut TcpStream, data: &[u8]) {
        write!(stream, "{:x}\r\n", data.len()).unwrap();
        stream.write_all(data).unwrap();
        stream.write_all(b"\r\n").unwrap();
        stream.flush().unwrap();
    }

    fn read_request_line(stream: &TcpStream) -> String {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut header = String::new();
        while reader.read_line(&mut header).unwrap() > 2 {
            header.clear();
        }
        request_line
    }

    #[tokio::test]
    async fn each_redirect_is_allowed_before_it_is_requested() {
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let other_url = format!("http://{}/card.png", other.local_addr().unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let redirects = ["/moved".to_string(), other_url.clone()];
        let (requests, received) = mpsc::channel();
        thread::spawn(move || {
            for location in redirects {
                let (mut stream, _peer) = listener.accept().unwrap();
                requests.send(read_request_line(&stream)).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        let downloader = test_downloader();
        let sources = OneOrigin {
            origin: origin.clone(),
            asked: Mutex::default(),
        };

        let error = downloader
            .fetch_bytes(
                Url::parse(&format!("{origin}/start")).unwrap(),
                DownloadByteLimit {
                    label: "test",
                    max_bytes: 16,
                },
                &sources,
            )
            .await
            .unwrap_err();

        assert!(matches!(error, DomainError::Cancelled(_)));
        let requested: Vec<String> = (0..2)
            .map(|_| received.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(
            requested,
            ["GET /start HTTP/1.1\r\n", "GET /moved HTTP/1.1\r\n"]
        );
        assert_eq!(
            *sources.asked.lock().unwrap(),
            [
                format!("{origin}/start"),
                format!("{origin}/moved"),
                other_url
            ]
        );
        assert!(other.accept().is_err(), "refused URL was requested");
    }

    #[tokio::test]
    async fn fetch_bytes_fails_fast_when_content_length_exceeds_limit_before_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _peer) = listener.accept().unwrap();
            let _ = read_request_line(&stream);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            stream.flush().unwrap();
            // Wait until the client finishes (dropping release_tx) before deciding whether to
            // close; never write body bytes so failing fast must rely solely on Content-Length.
            matches!(
                release_rx.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            )
        });

        let error = test_downloader()
            .fetch_bytes(
                Url::parse(&format!("{origin}/oversized.png")).unwrap(),
                DownloadByteLimit {
                    label: "card",
                    max_bytes: 16,
                },
                &AllowAll::new(),
            )
            .await
            .unwrap_err();
        drop(release_tx);

        let returned_before_body = server.join().unwrap();
        assert!(
            returned_before_body,
            "downloader should fail fast on Content-Length before body arrives"
        );
        assert!(
            matches!(error, DomainError::InvalidData(ref msg) if msg == "card must be <= 16 bytes"),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn fetch_bytes_aborts_mid_stream_when_chunks_exceed_limit() {
        for chunked in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let server = thread::spawn(move || {
                let (mut stream, _peer) = listener.accept().unwrap();
                let _ = read_request_line(&stream);
                if chunked {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    write_chunk(&mut stream, b"123456");
                    write_chunk(&mut stream, b"789012");
                } else {
                    write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
                    stream.write_all(b"123456").unwrap();
                    stream.flush().unwrap();
                    stream.write_all(b"789012").unwrap();
                    stream.flush().unwrap();
                }
                // Hold the stream open without terminating chunk / EOF until the client aborts.
                matches!(
                    done_rx.recv_timeout(Duration::from_secs(2)),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                )
            });

            let error = test_downloader()
                .fetch_bytes(
                    Url::parse(&format!("{origin}/stream")).unwrap(),
                    DownloadByteLimit {
                        label: "payload",
                        max_bytes: 10,
                    },
                    &AllowAll::new(),
                )
                .await
                .unwrap_err();
            drop(done_tx);

            let aborted_before_eof = server.join().unwrap();
            assert!(
                aborted_before_eof,
                "chunked={chunked}: should abort mid-stream before stream ends"
            );
            assert!(
                matches!(error, DomainError::InvalidData(ref msg) if msg == "payload must be <= 10 bytes"),
                "chunked={chunked}: unexpected error: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_bytes_succeeds_when_payload_equals_max_bytes() {
        for chunked in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = thread::spawn(move || {
                let (mut stream, _peer) = listener.accept().unwrap();
                let _ = read_request_line(&stream);
                if chunked {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    write_chunk(&mut stream, b"0123");
                    write_chunk(&mut stream, b"456789");
                    stream.write_all(b"0\r\n\r\n").unwrap();
                    stream.flush().unwrap();
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789"
                    )
                    .unwrap();
                    stream.flush().unwrap();
                }
            });

            let bytes = test_downloader()
                .fetch_bytes(
                    Url::parse(&format!("{origin}/exact")).unwrap(),
                    DownloadByteLimit {
                        label: "exact",
                        max_bytes: 10,
                    },
                    &AllowAll::new(),
                )
                .await
                .unwrap();
            server.join().unwrap();

            assert_eq!(bytes, b"0123456789", "chunked={chunked}");
        }
    }

    #[tokio::test]
    async fn redirect_guard_allows_five_hops_and_rejects_six() {
        // Exactly MAX_REDIRECTS (5) redirects followed by 200 OK succeeds.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for hop in 0..=MAX_REDIRECTS {
                let (mut stream, _peer) = listener.accept().unwrap();
                let req = read_request_line(&stream);
                assert_eq!(req, format!("GET /hop/{hop} HTTP/1.1\r\n"));
                if hop < MAX_REDIRECTS {
                    write!(
                        stream,
                        "HTTP/1.1 302 Found\r\nLocation: /hop/{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        hop + 1
                    )
                    .unwrap();
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    )
                    .unwrap();
                }
            }
        });
        let sources = AllowAll::new();
        let body = test_downloader()
            .fetch_bytes(
                Url::parse(&format!("{origin}/hop/0")).unwrap(),
                DownloadByteLimit {
                    label: "test",
                    max_bytes: 16,
                },
                &sources,
            )
            .await
            .unwrap();
        server.join().unwrap();
        assert_eq!(body, b"ok");
        assert_eq!(sources.asked.lock().unwrap().len(), MAX_REDIRECTS + 1);

        // Exceeding MAX_REDIRECTS (6th redirect) fails without requesting /hop/6.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for hop in 0..=MAX_REDIRECTS {
                let (mut stream, _peer) = listener.accept().unwrap();
                let req = read_request_line(&stream);
                assert_eq!(req, format!("GET /hop/{hop} HTTP/1.1\r\n"));
                write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: /hop/{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    hop + 1
                )
                .unwrap();
            }
            listener.set_nonblocking(true).unwrap();
            listener
        });
        let sources = AllowAll::new();
        let error = test_downloader()
            .fetch_bytes(
                Url::parse(&format!("{origin}/hop/0")).unwrap(),
                DownloadByteLimit {
                    label: "test",
                    max_bytes: 16,
                },
                &sources,
            )
            .await
            .unwrap_err();
        let listener = server.join().unwrap();

        assert!(
            matches!(error, DomainError::InternalError(ref msg) if msg == "Download exceeded 5 redirects"),
            "unexpected error: {error:?}"
        );
        assert_eq!(sources.asked.lock().unwrap().len(), MAX_REDIRECTS + 1);
        assert!(listener.accept().is_err(), "hop beyond limit was requested");
    }

    #[tokio::test]
    async fn redirect_rejects_missing_location_and_non_http_schemes_without_following() {
        let statuses = [
            (301, "Moved Permanently"),
            (302, "Found"),
            (303, "See Other"),
            (307, "Temporary Redirect"),
            (308, "Permanent Redirect"),
        ];
        let cases: &[Option<&str>] = &[
            None,
            Some("file:///etc/passwd"),
            Some("ftp://example.test/card.png"),
            Some("javascript:alert(1)"),
        ];

        for (status, reason) in statuses {
            for location in cases {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let origin = format!("http://{}", listener.local_addr().unwrap());
                let location_header = location.map(|loc| format!("Location: {loc}\r\n"));
                let server = thread::spawn(move || {
                    let (mut stream, _peer) = listener.accept().unwrap();
                    let _ = read_request_line(&stream);
                    write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n",
                        location_header.as_deref().unwrap_or("")
                    )
                    .unwrap();
                    listener.set_nonblocking(true).unwrap();
                    listener
                });

                let sources = AllowAll::new();
                let error = test_downloader()
                    .fetch_bytes(
                        Url::parse(&format!("{origin}/start")).unwrap(),
                        DownloadByteLimit {
                            label: "test",
                            max_bytes: 16,
                        },
                        &sources,
                    )
                    .await
                    .unwrap_err();
                let listener = server.join().unwrap();

                assert!(
                    matches!(
                        error,
                        DomainError::InternalError(ref msg)
                            if msg.contains(&origin)
                                && msg.contains(&status.to_string())
                                && msg.contains("without a usable Location")
                    ),
                    "status={status}, location={location:?}, error={error:?}"
                );
                assert_eq!(
                    *sources.asked.lock().unwrap(),
                    vec![format!("{origin}/start")],
                    "status={status}, location={location:?}: should not validate or follow unusable redirect"
                );
                assert!(
                    listener.accept().is_err(),
                    "status={status}, location={location:?}: unexpected follow-up request"
                );
            }
        }
    }

    #[tokio::test]
    async fn non_2xx_error_includes_origin_and_status_without_query_parameters() {
        for (status, reason) in [(403, "Forbidden"), (500, "Internal Server Error")] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = thread::spawn(move || {
                let (mut stream, _peer) = listener.accept().unwrap();
                let _ = read_request_line(&stream);
                write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            });

            let error = test_downloader()
                .fetch_bytes(
                    Url::parse(&format!(
                        "{origin}/private/card.png?token=super_secret_token&api_key=99999"
                    ))
                    .unwrap(),
                    DownloadByteLimit {
                        label: "test",
                        max_bytes: 16,
                    },
                    &AllowAll::new(),
                )
                .await
                .unwrap_err();
            server.join().unwrap();

            let DomainError::InternalError(msg) = error else {
                panic!("expected InternalError, got {error:?}");
            };
            assert!(msg.contains(&origin), "missing origin: {msg}");
            assert!(msg.contains(&status.to_string()), "missing status: {msg}");
            assert!(
                !msg.contains("super_secret_token"),
                "leaked query secret: {msg}"
            );
            assert!(!msg.contains("api_key"), "leaked query key: {msg}");
            assert!(!msg.contains("99999"), "leaked query value: {msg}");
            assert!(!msg.contains("/private/card.png"), "leaked path: {msg}");
        }
    }

    #[tokio::test]
    async fn fetch_to_file_streams_chunks_flushes_and_preserves_headers() {
        let dir = tempfile::tempdir().unwrap();
        let target_path = dir.path().join("downloaded.png");

        // Total exceeds the 64 KiB BufWriter capacity and leaves a non-empty buffered tail
        // so both mid-stream buffer flushes and the final flush are verified.
        let chunk1 = vec![b'A'; 40 * 1024];
        let chunk2 = vec![b'B'; 40 * 1024];
        let chunk3 = b"final-tail-bytes-123".to_vec();
        let mut expected = Vec::with_capacity(chunk1.len() + chunk2.len() + chunk3.len());
        expected.extend_from_slice(&chunk1);
        expected.extend_from_slice(&chunk2);
        expected.extend_from_slice(&chunk3);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _peer) = listener.accept().unwrap();
            let _ = read_request_line(&stream);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=\"hero.png\"\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            write_chunk(&mut stream, &chunk1);
            write_chunk(&mut stream, &chunk2);
            write_chunk(&mut stream, &chunk3);
            stream.write_all(b"0\r\n\r\n").unwrap();
            stream.flush().unwrap();
        });

        let downloaded = test_downloader()
            .fetch_to_file(
                Url::parse(&format!("{origin}/hero.png")).unwrap(),
                &target_path,
                &AllowAll::new(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(downloaded.content_type.as_deref(), Some("image/png"));
        assert_eq!(
            downloaded.content_disposition.as_deref(),
            Some("attachment; filename=\"hero.png\"")
        );
        let on_disk = std::fs::read(&target_path).unwrap();
        assert_eq!(on_disk.len(), expected.len());
        assert_eq!(on_disk, expected);
    }

    #[tokio::test]
    async fn fetch_to_file_checks_sources_on_each_hop_before_creating_target_file() {
        let dir = tempfile::tempdir().unwrap();

        // Hop 0 refused: server never contacted and file is not created.
        let untouched = TcpListener::bind("127.0.0.1:0").unwrap();
        untouched.set_nonblocking(true).unwrap();
        let untouched_url = format!("http://{}/blocked.png", untouched.local_addr().unwrap());
        let first_hop_path = dir.path().join("first-hop-refused.png");
        let sources = OneOrigin {
            origin: "http://allowed.invalid".to_string(),
            asked: Mutex::default(),
        };
        let error = test_downloader()
            .fetch_to_file(
                Url::parse(&untouched_url).unwrap(),
                &first_hop_path,
                &sources,
            )
            .await
            .err()
            .expect("first hop should be refused");
        assert!(matches!(error, DomainError::Cancelled(_)));
        assert!(!first_hop_path.exists(), "target file must not be created");
        assert!(
            untouched.accept().is_err(),
            "refused initial hop was fetched"
        );

        // Redirect hop refused: target file is still not created on disk.
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let other_url = format!("http://{}/final.png", other.local_addr().unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let redirect_target_url = other_url.clone();
        let server = thread::spawn(move || {
            let (mut stream, _peer) = listener.accept().unwrap();
            let _ = read_request_line(&stream);
            write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: {redirect_target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });

        let redirect_hop_path = dir.path().join("redirect-hop-refused.png");
        let sources = OneOrigin {
            origin: origin.clone(),
            asked: Mutex::default(),
        };
        let error = test_downloader()
            .fetch_to_file(
                Url::parse(&format!("{origin}/start")).unwrap(),
                &redirect_hop_path,
                &sources,
            )
            .await
            .err()
            .expect("redirect hop should be refused");
        server.join().unwrap();

        assert!(matches!(error, DomainError::Cancelled(_)));
        assert_eq!(
            *sources.asked.lock().unwrap(),
            [format!("{origin}/start"), other_url]
        );
        assert!(other.accept().is_err(), "refused redirect hop was fetched");
        assert!(
            !redirect_hop_path.exists(),
            "target file must not be created when redirect hop is refused"
        );
    }
}
