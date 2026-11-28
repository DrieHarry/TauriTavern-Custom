use std::fmt;
use std::pin::Pin;

use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder, ZstdDecoder};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::header::{CONTENT_ENCODING, CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Response, StatusCode, Url};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncReadExt, BufReader};
use tokio_util::io::StreamReader;

use tt_adapter_http::upstream;
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;

pub(crate) const ACCEPTED_ENCODINGS: &str = "gzip, deflate, br, zstd";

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

pub(crate) fn build_header_map(
    headers: Vec<(String, Vec<u8>)>,
    context: &str,
) -> Result<HeaderMap, DomainError> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            DomainError::InvalidData(format!("Invalid {context} header name: {name}"))
        })?;
        let value = HeaderValue::from_bytes(&value).map_err(|_| {
            DomainError::InvalidData(format!("Invalid value for {context} header {name}"))
        })?;
        map.append(name, value);
    }
    Ok(map)
}

/// HTTP gives responses to HEAD, and 204, 205 and 304 responses, no content.
pub(crate) fn has_content(method: &Method, status: StatusCode) -> bool {
    *method != Method::HEAD
        && !matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
}

pub(crate) struct PassthroughResponse {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, Vec<u8>)>,
    pub(crate) body: Option<Box<dyn ByteReader>>,
}

pub(crate) fn prepare_response_stream(method: &Method, response: Response) -> PassthroughResponse {
    let status = response.status();
    let has_body = has_content(method, status);
    let encodings = if has_body && response.content_length() != Some(0) {
        parse_supported_encodings(response.headers())
    } else {
        None
    };
    let decoded = encodings.as_deref().is_some_and(|items| !items.is_empty());

    let response_headers = response
        .headers()
        .iter()
        .filter(|&(name, _)| !decoded || (name != CONTENT_ENCODING && name != CONTENT_LENGTH))
        .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
        .collect();

    let response_body = if !has_body {
        None
    } else if let Some(encodings) = encodings.filter(|items| !items.is_empty()) {
        Some(Box::new(DecodedResponseBody::new(response, &encodings)) as Box<dyn ByteReader>)
    } else {
        Some(Box::new(ResponseBody::new(response)) as Box<dyn ByteReader>)
    };

    PassthroughResponse {
        status: status.as_u16(),
        headers: response_headers,
        body: response_body,
    }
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
