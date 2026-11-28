use std::fmt;
use std::pin::Pin;
use std::sync::Arc;

use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder, ZstdDecoder};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LENGTH,
    CONTENT_LOCATION, CONTENT_TYPE, COOKIE, HOST, HeaderMap, HeaderName, HeaderValue, LOCATION,
    PROXY_AUTHORIZATION, RANGE,
};
use reqwest::{Method, Response, StatusCode, Url};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncReadExt, BufReader};
use tokio_util::io::StreamReader;

use tt_adapter_http::{HttpClientPool, HttpClientProfile, upstream};
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::cors_proxy_repository::{
    CorsProxyRepository, CorsProxyRequest, CorsProxyResponse, CorsProxyTargets, Headers,
};

const MAX_REDIRECTS: usize = 5;
const ACCEPTED_ENCODINGS: &str = "gzip, deflate, br, zstd";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentEncoding {
    Gzip,
    Deflate,
    Brotli,
    Zstd,
}

#[derive(Debug)]
struct UpstreamBodyError(DomainError);

impl fmt::Display for UpstreamBodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for UpstreamBodyError {}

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
    async fn send(
        &self,
        request: CorsProxyRequest,
        targets: &dyn CorsProxyTargets,
    ) -> Result<CorsProxyResponse, DomainError> {
        let mut method = Method::from_bytes(request.method.as_bytes()).map_err(|_| {
            DomainError::InvalidData(format!("Invalid CORS proxy method: {}", request.method))
        })?;
        let mut url = request.url;
        let mut headers = header_map(request.headers)?;
        let mut body = Bytes::from(request.body);

        for hop in 0..=MAX_REDIRECTS {
            targets.allow(&url).await?;
            let client = self
                .http_clients
                .user_endpoint_client(HttpClientProfile::CorsProxy, url.as_str())?;

            let mut request_headers = headers.clone();
            // Fetch states an empty POST or PUT body; hyper omits Content-Length for every empty body.
            if body.is_empty() && matches!(method, Method::POST | Method::PUT) {
                request_headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
            }
            if method != Method::HEAD
                && !request_headers.contains_key(ACCEPT_ENCODING)
                && !request_headers.contains_key(RANGE)
            {
                request_headers.insert(
                    ACCEPT_ENCODING,
                    HeaderValue::from_static(ACCEPTED_ENCODINGS),
                );
            }

            let response = client
                .request(method.clone(), url.clone())
                .headers(request_headers)
                .body(body.clone())
                .send()
                .await
                .map_err(upstream::request_failure)?;

            let status = response.status();
            if let Some(next_url) = redirect_target(&response)? {
                if hop == MAX_REDIRECTS {
                    return Err(DomainError::InternalError(format!(
                        "CORS proxy exceeded {MAX_REDIRECTS} redirects"
                    )));
                }

                if url.origin() != next_url.origin() {
                    strip_cross_origin_headers(&mut headers);
                }
                headers.remove(HOST);

                if should_rewrite_redirect_to_get(status, &method) {
                    method = Method::GET;
                    body = Bytes::new();
                    strip_request_body_headers(&mut headers);
                }

                url = next_url;
                continue;
            }

            let has_body = has_content(&method, status);
            let encodings = if has_body && response.content_length() != Some(0) {
                parse_supported_encodings(response.headers())
            } else {
                None
            };
            let decoded = encodings.as_deref().is_some_and(|items| !items.is_empty());

            let response_headers = response
                .headers()
                .iter()
                .filter(|&(name, _)| {
                    !decoded || (name != CONTENT_ENCODING && name != CONTENT_LENGTH)
                })
                .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
                .collect();

            let response_body = if !has_body {
                None
            } else if let Some(encodings) = encodings.filter(|items| !items.is_empty()) {
                Some(Box::new(DecodedResponseBody::new(response, &encodings)) as Box<dyn ByteReader>)
            } else {
                Some(Box::new(ResponseBody::new(response)) as Box<dyn ByteReader>)
            };

            return Ok(CorsProxyResponse {
                status: status.as_u16(),
                headers: response_headers,
                body: response_body,
            });
        }

        Err(DomainError::InternalError(format!(
            "CORS proxy exceeded {MAX_REDIRECTS} redirects"
        )))
    }
}

fn redirect_target(response: &Response) -> Result<Option<Url>, DomainError> {
    if !matches!(
        response.status(),
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) {
        return Ok(None);
    }

    let Some(location) = response.headers().get(LOCATION) else {
        return Ok(None);
    };

    let location = location.to_str().map_err(|_| {
        DomainError::InvalidData(
            "CORS proxy redirect Location header is not valid UTF-8".to_string(),
        )
    })?;
    let mut next = response.url().join(location).map_err(|error| {
        DomainError::InvalidData(format!("Invalid CORS proxy redirect target: {error}"))
    })?;
    if !matches!(next.scheme(), "http" | "https") {
        return Err(DomainError::InvalidData(
            "CORS proxy redirect target must use http or https".to_string(),
        ));
    }
    if !next.username().is_empty() || next.password().is_some() {
        return Err(DomainError::InvalidData(
            "CORS proxy redirect target must not include credentials".to_string(),
        ));
    }
    next.set_fragment(None);
    Ok(Some(next))
}

fn should_rewrite_redirect_to_get(status: StatusCode, method: &Method) -> bool {
    (status == StatusCode::SEE_OTHER && !matches!(*method, Method::GET | Method::HEAD))
        || (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
            && *method == Method::POST)
}

fn strip_cross_origin_headers(headers: &mut HeaderMap) {
    headers.remove(AUTHORIZATION);
    headers.remove(PROXY_AUTHORIZATION);
    headers.remove(COOKIE);
}

fn strip_request_body_headers(headers: &mut HeaderMap) {
    headers.remove(CONTENT_LENGTH);
    headers.remove(CONTENT_TYPE);
    headers.remove(CONTENT_ENCODING);
    headers.remove(CONTENT_LANGUAGE);
    headers.remove(CONTENT_LOCATION);
}

fn parse_supported_encodings(headers: &HeaderMap) -> Option<Vec<ContentEncoding>> {
    let mut encodings = Vec::new();
    for value in headers.get_all(CONTENT_ENCODING) {
        let text = value.to_str().ok()?;
        for token in text
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            match token.to_ascii_lowercase().as_str() {
                "identity" => {}
                "gzip" | "x-gzip" => encodings.push(ContentEncoding::Gzip),
                "deflate" => encodings.push(ContentEncoding::Deflate),
                "br" => encodings.push(ContentEncoding::Brotli),
                "zstd" => encodings.push(ContentEncoding::Zstd),
                _ => return None,
            }
        }
    }
    Some(encodings)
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
    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, DomainError> {
        while self.pending.is_empty() {
            match self
                .response
                .chunk()
                .await
                .map_err(|error| upstream::body_failure(error, &self.endpoint))?
            {
                Some(chunk) => self.pending = chunk,
                None => return Ok(0),
            }
        }
        let count = self.pending.len().min(buffer.len());
        buffer[..count].copy_from_slice(&self.pending.split_to(count));
        Ok(count)
    }
}

struct DecodedResponseBody {
    endpoint: Url,
    reader: Pin<Box<dyn AsyncRead + Send>>,
}

impl DecodedResponseBody {
    fn new(response: Response, encodings: &[ContentEncoding]) -> Self {
        let endpoint = response.url().clone();
        let stream_endpoint = endpoint.clone();
        let stream = response.bytes_stream().map(move |chunk| {
            chunk.map_err(|error| {
                std::io::Error::other(UpstreamBodyError(
                    upstream::body_failure(error, &stream_endpoint).into(),
                ))
            })
        });

        let mut buf_reader: Pin<Box<dyn AsyncBufRead + Send>> = Box::pin(StreamReader::new(stream));
        let mut iter = encodings.iter().rev().peekable();
        let reader = loop {
            let Some(encoding) = iter.next() else {
                unreachable!("DecodedResponseBody requires at least one encoding");
            };
            let decoded: Pin<Box<dyn AsyncRead + Send>> = match encoding {
                ContentEncoding::Gzip => {
                    let mut decoder = GzipDecoder::new(buf_reader);
                    decoder.multiple_members(true);
                    Box::pin(decoder)
                }
                ContentEncoding::Deflate => Box::pin(ZlibDecoder::new(buf_reader)),
                ContentEncoding::Brotli => Box::pin(BrotliDecoder::new(buf_reader)),
                ContentEncoding::Zstd => {
                    let mut decoder = ZstdDecoder::new(buf_reader);
                    decoder.multiple_members(true);
                    Box::pin(decoder)
                }
            };
            if iter.peek().is_none() {
                break decoded;
            }
            buf_reader = Box::pin(BufReader::new(decoded));
        };

        Self { endpoint, reader }
    }
}

#[async_trait]
impl ByteReader for DecodedResponseBody {
    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize, DomainError> {
        self.reader.read(buffer).await.map_err(|error| {
            let message = error.to_string();
            match error
                .into_inner()
                .and_then(|inner| inner.downcast::<UpstreamBodyError>().ok())
            {
                Some(upstream) => upstream.0,
                None => DomainError::InternalError(format!(
                    "Failed to decode response from {}: {message}",
                    self.endpoint.origin().ascii_serialization()
                )),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_compression::tokio::write::{GzipEncoder, ZstdEncoder};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use tt_domain::models::endpoint_url::http_origin;
    use tt_ports::user_endpoint_access::UserEndpointGrantRuntime;

    use super::*;

    struct TestTargets {
        pool: Arc<HttpClientPool>,
        allowed: HashSet<String>,
        asked: Mutex<Vec<String>>,
    }

    impl TestTargets {
        fn new(pool: Arc<HttpClientPool>, allowed: impl IntoIterator<Item = String>) -> Self {
            Self {
                pool,
                allowed: allowed.into_iter().collect(),
                asked: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl CorsProxyTargets for TestTargets {
        async fn allow(&self, url: &Url) -> Result<(), DomainError> {
            self.asked.lock().unwrap().push(url.to_string());
            let origin = http_origin(url)?;
            if self.allowed.contains(&origin) {
                self.pool.allow_user_endpoints(&[origin]);
                Ok(())
            } else {
                Err(DomainError::Cancelled(format!("refused {origin}")))
            }
        }
    }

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

        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let targets = TestTargets::new(Arc::clone(&pool), [origin.clone()]);
        let response = HttpCorsProxyRepository::new(pool)
            .send(
                CorsProxyRequest {
                    url: format!("{origin}/v1/tts?format=mp3").parse().unwrap(),
                    method: "POST".to_string(),
                    headers: vec![
                        ("content-type".to_string(), b"application/msgpack".to_vec()),
                        ("x-voice".to_string(), vec![0xe9]),
                    ],
                    body: vec![0x00, 0xff, 0xfe, 0x80],
                },
                &targets,
            )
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
    async fn cross_origin_redirect_requires_approval_and_strips_sensitive_headers() {
        let dest = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dest_origin = format!("http://{}", dest.local_addr().unwrap());
        let dest_url = format!("{dest_origin}/card.png");

        let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_origin = format!("http://{}", source.local_addr().unwrap());

        let source_redirect = dest_url.clone();
        let source_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = source.accept().await.unwrap();
                let _ = read_request(&mut stream).await;
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {source_redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });

        let dest_task = tokio::spawn(async move {
            let (mut stream, _) = dest.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPNG!")
                .await
                .unwrap();
            request
        });

        // First attempt: destination origin is refused and must not be contacted.
        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let denied_targets = TestTargets::new(Arc::clone(&pool), [source_origin.clone()]);
        let err = HttpCorsProxyRepository::new(Arc::clone(&pool))
            .send(
                CorsProxyRequest {
                    url: format!("{source_origin}/start").parse().unwrap(),
                    method: "POST".to_string(),
                    headers: vec![
                        ("authorization".to_string(), b"Bearer secret".to_vec()),
                        ("cookie".to_string(), b"sid=123".to_vec()),
                        ("content-type".to_string(), b"text/plain".to_vec()),
                    ],
                    body: b"payload".to_vec(),
                },
                &denied_targets,
            )
            .await
            .err()
            .expect("unapproved redirect target must be rejected");
        assert!(matches!(err, DomainError::Cancelled(_)));
        assert_eq!(
            *denied_targets.asked.lock().unwrap(),
            [format!("{source_origin}/start"), dest_url.clone()]
        );

        // Second attempt: both origins are approved; 302 on POST rewrites to GET and strips secrets.
        let allowed_targets =
            TestTargets::new(Arc::clone(&pool), [source_origin.clone(), dest_origin]);
        let response = HttpCorsProxyRepository::new(pool)
            .send(
                CorsProxyRequest {
                    url: format!("{source_origin}/start").parse().unwrap(),
                    method: "POST".to_string(),
                    headers: vec![
                        ("authorization".to_string(), b"Bearer secret".to_vec()),
                        ("cookie".to_string(), b"sid=123".to_vec()),
                        ("content-type".to_string(), b"text/plain".to_vec()),
                        ("x-custom".to_string(), b"kept".to_vec()),
                    ],
                    body: b"payload".to_vec(),
                },
                &allowed_targets,
            )
            .await
            .unwrap();

        assert_eq!(response.status, 200);
        let mut body = response.body.unwrap();
        assert_eq!(read_bytes(&mut body, usize::MAX).await, b"PNG!");

        source_task.await.unwrap();
        let dest_request = String::from_utf8_lossy(&dest_task.await.unwrap()).to_ascii_lowercase();
        assert!(dest_request.starts_with("get /card.png http/1.1\r\n"));
        assert!(dest_request.contains("\r\nx-custom: kept\r\n"));
        assert!(!dest_request.contains("authorization:"));
        assert!(!dest_request.contains("cookie:"));
        assert!(!dest_request.contains("content-type:"));
        assert!(!dest_request.contains("payload"));
    }

    #[tokio::test]
    async fn decompresses_gzip_and_zstd_responses_and_removes_encoding_headers() {
        let mut gzip_encoder = GzipEncoder::new(Vec::new());
        gzip_encoder
            .write_all(b"{\"hello\":\"gzip\"}")
            .await
            .unwrap();
        gzip_encoder.shutdown().await.unwrap();
        let gzip_bytes = gzip_encoder.into_inner();

        let mut zstd_encoder = ZstdEncoder::new(Vec::new());
        zstd_encoder
            .write_all(b"{\"hello\":\"zstd\"}")
            .await
            .unwrap();
        zstd_encoder.shutdown().await.unwrap();
        let zstd_bytes = zstd_encoder.into_inner();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (encoding, payload) in [("gzip", gzip_bytes), ("zstd", zstd_bytes)] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request =
                    String::from_utf8_lossy(&read_request(&mut stream).await).to_ascii_lowercase();
                assert!(request.contains("accept-encoding: gzip, deflate, br, zstd"));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(&payload).await.unwrap();
            }
        });

        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let targets = TestTargets::new(Arc::clone(&pool), [origin.clone()]);
        let repo = HttpCorsProxyRepository::new(pool);

        for (path, expected) in [
            ("/gzip", b"{\"hello\":\"gzip\"}" as &[u8]),
            ("/zstd", b"{\"hello\":\"zstd\"}" as &[u8]),
        ] {
            let response = repo
                .send(
                    CorsProxyRequest {
                        url: format!("{origin}{path}").parse().unwrap(),
                        method: "GET".to_string(),
                        headers: Vec::new(),
                        body: Vec::new(),
                    },
                    &targets,
                )
                .await
                .unwrap();

            assert_eq!(response.status, 200);
            assert!(
                !response
                    .headers
                    .iter()
                    .any(|(name, _)| name == "content-encoding" || name == "content-length")
            );
            let mut body = response.body.unwrap();
            assert_eq!(read_bytes(&mut body, usize::MAX).await, expected);
        }

        server.await.unwrap();
    }

    async fn read_bytes(body: &mut Box<dyn ByteReader>, limit: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 64];
        while bytes.len() < limit {
            let read = body.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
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
