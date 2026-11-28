use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, LOCATION};
use reqwest::{Response, StatusCode};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use url::Url;

use tt_adapter_http::{HttpClientPool, HttpClientProfile, upstream};
use tt_domain::errors::DomainError;
use tt_domain::models::endpoint_url::{append_endpoint_path, parse_user_http_endpoint};
use tt_ports::repositories::stable_diffusion_repository::{
    SdRouteCredentials, SdRouteRequest, SdRouteResponse, SdRouteResponseKind,
};
use tt_ports::user_endpoint_access::UserEndpointAuthorizer;

const MAX_IMAGE_DOWNLOAD_REDIRECTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndpointMode {
    ImagesGenerations,
    ChatCompletions,
}

impl EndpointMode {
    fn parse(body: &Value) -> Result<Self, SdRouteResponse> {
        let Some(raw) = body.get("endpoint_mode") else {
            return Ok(Self::ImagesGenerations);
        };
        if raw.is_null() {
            return Ok(Self::ImagesGenerations);
        }
        let Some(mode) = raw.as_str().map(str::trim) else {
            return Err(text_response(400, "Invalid endpoint_mode"));
        };
        match mode {
            "" | "images_generations" => Ok(Self::ImagesGenerations),
            "chat_completions" => Ok(Self::ChatCompletions),
            other => Err(text_response(
                400,
                format!("Unsupported endpoint_mode: {other}"),
            )),
        }
    }

    fn endpoint_path(self) -> &'static str {
        match self {
            Self::ImagesGenerations => "images/generations",
            Self::ChatCompletions => "chat/completions",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExtractedImage {
    DataUri { mime: Option<String>, data: String },
    RawBase64(String),
    RemoteUrl(String),
}

pub(crate) async fn handle_models(
    http_clients: &Arc<HttpClientPool>,
    request: &SdRouteRequest,
    mut cancel: watch::Receiver<bool>,
) -> Result<SdRouteResponse, DomainError> {
    let base_url = match parse_base_url(&request.body) {
        Ok(url) => url,
        Err(response) => return Ok(response),
    };
    let target = append_endpoint_path(base_url.as_str(), "models")?;
    let client = http_clients
        .user_endpoint_client(HttpClientProfile::ProviderMetadata, base_url.as_str())?;

    let mut builder = client.get(target);
    if let Some(api_key) = optional_api_key(request) {
        builder = builder.header(AUTHORIZATION, format!("Bearer {api_key}"));
    }

    let response = send_cancellable(builder, &mut cancel).await?;
    let status = response.status();
    let bytes = read_body_cancellable(response, &mut cancel).await?;

    if !status.is_success() {
        let detail = extract_error_detail(&bytes, status);
        return Ok(text_response(
            status.as_u16(),
            format!("OpenAI-Compatible API error ({status}): {detail}"),
        ));
    }

    let value = serde_json::from_slice::<Value>(&bytes).map_err(invalid_json)?;
    if let Some(err_msg) = top_level_error_message(&value)
        && value.get("data").is_none()
        && value.get("models").is_none()
        && !value.is_array()
    {
        return Ok(text_response(
            502,
            format!("OpenAI-Compatible API error: {err_msg}"),
        ));
    }

    let models = parse_models_response(&value)?;
    Ok(json_response(200, json!(models)))
}

pub(crate) async fn handle_generate(
    http_clients: &Arc<HttpClientPool>,
    request: &SdRouteRequest,
    authorizer: &dyn UserEndpointAuthorizer,
    mut cancel: watch::Receiver<bool>,
) -> Result<SdRouteResponse, DomainError> {
    let base_url = match parse_base_url(&request.body) {
        Ok(url) => url,
        Err(response) => return Ok(response),
    };
    let mode = match EndpointMode::parse(&request.body) {
        Ok(mode) => mode,
        Err(response) => return Ok(response),
    };
    let payload = match build_generation_payload(&request.body, mode) {
        Ok(payload) => payload,
        Err(response) => return Ok(response),
    };

    let target = append_endpoint_path(base_url.as_str(), mode.endpoint_path())?;
    let client =
        http_clients.user_endpoint_client(HttpClientProfile::ImageGeneration, base_url.as_str())?;
    let api_key = optional_api_key(request);

    let mut builder = client
        .post(target)
        .header(CONTENT_TYPE, "application/json")
        .json(&Value::Object(payload));
    if let Some(key) = api_key {
        builder = builder.header(AUTHORIZATION, format!("Bearer {key}"));
    }

    let response = send_cancellable(builder, &mut cancel).await?;
    let status = response.status();
    let bytes = read_body_cancellable(response, &mut cancel).await?;

    if !status.is_success() {
        let detail = extract_error_detail(&bytes, status);
        return Ok(text_response(
            status.as_u16(),
            format!("OpenAI-Compatible API error ({status}): {detail}"),
        ));
    }

    let value = serde_json::from_slice::<Value>(&bytes).map_err(invalid_json)?;
    let output_format_hint = value
        .get("output_format")
        .and_then(Value::as_str)
        .and_then(detect_format_from_extension);

    let extracted = match extract_image(&value, mode) {
        Some(image) => image,
        None => {
            if let Some(err_msg) = top_level_error_message(&value) {
                return Ok(text_response(
                    502,
                    format!("OpenAI-Compatible API error: {err_msg}"),
                ));
            }
            let detail = extract_non_image_detail(&value, mode);
            return Ok(text_response(502, detail));
        }
    };

    let (format, image_base64) = match extracted {
        ExtractedImage::DataUri { mime, data } => {
            finalize_inline_base64(&data, mime.as_deref(), output_format_hint)?
        }
        ExtractedImage::RawBase64(data) => finalize_inline_base64(&data, None, output_format_hint)?,
        ExtractedImage::RemoteUrl(raw_url) => {
            download_remote_image(
                http_clients,
                &base_url,
                api_key,
                &raw_url,
                authorizer,
                &mut cancel,
            )
            .await?
        }
    };

    Ok(json_response(
        200,
        json!({ "format": format, "image": image_base64 }),
    ))
}

fn json_response(status: u16, body: Value) -> SdRouteResponse {
    SdRouteResponse {
        status,
        kind: SdRouteResponseKind::Json,
        body,
    }
}

fn text_response(status: u16, message: impl Into<String>) -> SdRouteResponse {
    SdRouteResponse {
        status,
        kind: SdRouteResponseKind::Text,
        body: Value::String(message.into()),
    }
}

fn invalid_json(error: serde_json::Error) -> DomainError {
    DomainError::InternalError(format!(
        "Image generation response is not valid JSON: {error}"
    ))
}

fn optional_api_key(request: &SdRouteRequest) -> Option<&str> {
    match &request.credentials {
        SdRouteCredentials::OpenAiCompat { api_key } => api_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        SdRouteCredentials::None | SdRouteCredentials::WorkersAi { .. } => None,
    }
}

fn parse_base_url(body: &Value) -> Result<Url, SdRouteResponse> {
    let raw = required_trimmed_string(body, "url", "Base URL is required")?;
    parse_user_http_endpoint(&raw).map_err(|error| text_response(400, error.to_string()))
}

fn required_trimmed_string(
    body: &Value,
    key: &str,
    message: &str,
) -> Result<String, SdRouteResponse> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| text_response(400, message))
}

fn parse_extra_params(body: &Value) -> Result<Option<Map<String, Value>>, SdRouteResponse> {
    let Some(raw) = body.get("extra_params") else {
        return Ok(None);
    };
    match raw {
        Value::Null => Ok(None),
        Value::Object(map) => Ok(Some(map.clone())),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed = serde_json::from_str::<Value>(trimmed).map_err(|error| {
                text_response(400, format!("Invalid Extra JSON Parameters: {error}"))
            })?;
            match parsed {
                Value::Object(map) => Ok(Some(map)),
                _ => Err(text_response(
                    400,
                    "Extra JSON Parameters must be a JSON object",
                )),
            }
        }
        _ => Err(text_response(
            400,
            "Extra JSON Parameters must be a JSON object",
        )),
    }
}

fn positive_dimension(body: &Value, key: &str) -> Option<u64> {
    let value = body.get(key)?;
    if let Some(n) = value.as_u64() {
        return (n > 0).then_some(n);
    }
    if let Some(n) = value.as_f64() {
        return (n.is_finite() && n >= 1.0).then_some(n.round() as u64);
    }
    value
        .as_str()
        .map(str::trim)
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
}

fn build_generation_payload(
    body: &Value,
    mode: EndpointMode,
) -> Result<Map<String, Value>, SdRouteResponse> {
    let model = required_trimmed_string(body, "model", "Model is required")?;
    let prompt = required_trimmed_string(body, "prompt", "Prompt is required")?;
    let extra = parse_extra_params(body)?;

    let mut payload = Map::new();
    match mode {
        EndpointMode::ImagesGenerations => {
            payload.insert("model".to_string(), Value::String(model));
            payload.insert("prompt".to_string(), Value::String(prompt));
            payload.insert("n".to_string(), json!(1));
            if let (Some(width), Some(height)) = (
                positive_dimension(body, "width"),
                positive_dimension(body, "height"),
            ) {
                payload.insert(
                    "size".to_string(),
                    Value::String(format!("{width}x{height}")),
                );
            }
        }
        EndpointMode::ChatCompletions => {
            payload.insert("model".to_string(), Value::String(model));
            payload.insert(
                "messages".to_string(),
                json!([{ "role": "user", "content": prompt }]),
            );
            payload.insert("modalities".to_string(), json!(["image", "text"]));
        }
    }

    if let Some(extra_map) = extra {
        for (key, value) in extra_map {
            payload.insert(key, value);
        }
    }

    Ok(payload)
}

fn parse_models_response(value: &Value) -> Result<Vec<Value>, DomainError> {
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array())
        .ok_or_else(|| {
            DomainError::InternalError(
                "OpenAI-Compatible /models response did not contain a models array.".to_string(),
            )
        })?;

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for item in items {
        let (id, text) = match item {
            Value::String(id) => {
                let id = id.trim();
                if id.is_empty() {
                    continue;
                }
                (id.to_string(), id.to_string())
            }
            Value::Object(map) => {
                let Some(id) = map
                    .get("id")
                    .or_else(|| map.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let label = map
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id);
                (id.to_string(), label.to_string())
            }
            _ => continue,
        };

        if seen.insert(id.clone()) {
            entries.push((id, text));
        }
    }

    entries.sort_by_key(|a| a.0.to_ascii_lowercase());

    Ok(entries
        .into_iter()
        .map(|(value, text)| json!({ "value": value, "text": text }))
        .collect())
}

fn extract_image(value: &Value, mode: EndpointMode) -> Option<ExtractedImage> {
    match mode {
        EndpointMode::ImagesGenerations => extract_from_images_generations(value),
        EndpointMode::ChatCompletions => extract_from_chat_completions(value),
    }
}

fn extract_from_images_generations(value: &Value) -> Option<ExtractedImage> {
    let data = value.get("data").and_then(Value::as_array)?;
    for item in data {
        if let Some(b64) = item
            .get("b64_json")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(classify_inline_or_data_uri(b64));
        }
        if let Some(url) = item
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(classify_url_or_data_uri(url));
        }
    }
    None
}

fn extract_from_chat_completions(value: &Value) -> Option<ExtractedImage> {
    let choices = value.get("choices").and_then(Value::as_array)?;
    for choice in choices {
        let Some(message) = choice.get("message") else {
            continue;
        };

        if let Some(images) = message.get("images").and_then(Value::as_array) {
            for item in images {
                if let Some(extracted) = extract_image_from_part(item) {
                    return Some(extracted);
                }
            }
        }

        if let Some(content) = message.get("content") {
            match content {
                Value::Array(parts) => {
                    for part in parts {
                        if let Some(extracted) = extract_image_from_part(part) {
                            return Some(extracted);
                        }
                    }
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str)
                            && let Some(extracted) = extract_image_from_text(text)
                        {
                            return Some(extracted);
                        }
                    }
                }
                Value::String(text) => {
                    if let Some(extracted) = extract_image_from_text(text) {
                        return Some(extracted);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn extract_image_from_part(part: &Value) -> Option<ExtractedImage> {
    if let Some(raw) = part.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(classify_url_or_data_uri(raw));
    }

    let obj = part.as_object()?;

    if let Some(image_url) = obj.get("image_url")
        && let Some(url) = image_url
            .as_str()
            .or_else(|| image_url.get("url").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Some(classify_url_or_data_uri(url));
    }

    if let Some(url) = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(classify_url_or_data_uri(url));
    }

    if let Some(b64) = obj
        .get("b64_json")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(classify_inline_or_data_uri(b64));
    }

    if let Some(source) = obj.get("source").and_then(Value::as_object)
        && let Some(data) = source
            .get("data")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let mime = source
            .get("media_type")
            .or_else(|| source.get("mime_type"))
            .and_then(Value::as_str)
            .map(str::to_string);
        return Some(ExtractedImage::DataUri {
            mime,
            data: data.to_string(),
        });
    }

    if let Some(inline) = obj
        .get("inline_data")
        .or_else(|| obj.get("inlineData"))
        .and_then(Value::as_object)
        && let Some(data) = inline
            .get("data")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let mime = inline
            .get("mime_type")
            .or_else(|| inline.get("mimeType"))
            .and_then(Value::as_str)
            .map(str::to_string);
        return Some(ExtractedImage::DataUri {
            mime,
            data: data.to_string(),
        });
    }

    None
}

fn classify_inline_or_data_uri(raw: &str) -> ExtractedImage {
    if let Some(parsed) = parse_data_uri(raw) {
        parsed
    } else {
        ExtractedImage::RawBase64(raw.to_string())
    }
}

fn classify_url_or_data_uri(raw: &str) -> ExtractedImage {
    if let Some(parsed) = parse_data_uri(raw) {
        parsed
    } else {
        ExtractedImage::RemoteUrl(raw.to_string())
    }
}

fn parse_data_uri(raw: &str) -> Option<ExtractedImage> {
    let trimmed = raw.trim();
    if trimmed.len() < 5 || !trimmed[..5].eq_ignore_ascii_case("data:") {
        return None;
    }
    let rest = &trimmed[5..];
    let (meta, payload) = rest.split_once(',')?;
    let payload = payload.trim();
    if payload.is_empty() {
        return None;
    }
    let meta_parts: Vec<&str> = meta.split(';').map(str::trim).collect();
    if !meta_parts
        .iter()
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        return None;
    }
    let mime = meta_parts
        .first()
        .copied()
        .filter(|part| !part.is_empty() && !part.eq_ignore_ascii_case("base64"))
        .map(str::to_string);
    Some(ExtractedImage::DataUri {
        mime,
        data: payload.to_string(),
    })
}

fn extract_image_from_text(text: &str) -> Option<ExtractedImage> {
    // 1. Embedded data:image/...;base64,... URI
    if let Some(start) = find_ascii_case_insensitive(text, "data:image/") {
        let candidate = scan_until_delimiter(&text[start..]);
        if let Some(parsed) = parse_data_uri(candidate) {
            return Some(parsed);
        }
    }

    // 2. Markdown image ![alt](https://...)
    let mut search_from = 0;
    while let Some(rel_bang) = text[search_from..].find("![") {
        let bang_idx = search_from + rel_bang;
        if let Some(rel_mid) = text[bang_idx + 2..].find("](") {
            let url_start = bang_idx + 2 + rel_mid + 2;
            let rest = text[url_start..].trim_start();
            let candidate = rest
                .split(|c: char| c.is_whitespace() || c == ')')
                .next()
                .unwrap_or("")
                .trim_matches(['<', '>', '"', '\'']);
            if is_http_or_https(candidate) {
                return Some(ExtractedImage::RemoteUrl(candidate.to_string()));
            }
            search_from = url_start;
        } else {
            break;
        }
    }

    // 3. Bare http(s):// URL
    let start = find_ascii_case_insensitive(text, "https://")
        .or_else(|| find_ascii_case_insensitive(text, "http://"))?;
    let candidate =
        scan_until_delimiter(&text[start..]).trim_end_matches(['.', ',', ';', ':', '!', '?']);
    if is_http_or_https(candidate) {
        return Some(ExtractedImage::RemoteUrl(candidate.to_string()));
    }

    None
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let needle_bytes = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .position(|window| window.eq_ignore_ascii_case(needle_bytes))
}

fn scan_until_delimiter(text: &str) -> &str {
    let end = text
        .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '>' | '<'))
        .unwrap_or(text.len());
    &text[..end]
}

fn is_http_or_https(value: &str) -> bool {
    value.len() >= 8
        && (value[..7].eq_ignore_ascii_case("http://")
            || value[..8].eq_ignore_ascii_case("https://"))
}

fn finalize_inline_base64(
    raw_base64: &str,
    mime_hint: Option<&str>,
    output_format_hint: Option<&'static str>,
) -> Result<(&'static str, String), DomainError> {
    let cleaned: String = raw_base64
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Err(DomainError::InternalError(
            "OpenAI-Compatible API returned empty image data.".to_string(),
        ));
    }

    let prefix_format =
        decode_base64_prefix(&cleaned).and_then(|bytes| detect_format_from_bytes(&bytes));
    let format = prefix_format
        .or_else(|| mime_hint.and_then(detect_format_from_mime))
        .or(output_format_hint)
        .unwrap_or("png");

    Ok((format, cleaned))
}

fn decode_base64_prefix(cleaned: &str) -> Option<Vec<u8>> {
    // 16 base64 chars decode to 12 bytes, covering PNG (8B), JPEG (3B), WebP (12B), GIF (6B).
    let prefix_len = cleaned.len().min(16);
    let aligned_len = (prefix_len / 4) * 4;
    if aligned_len >= 4
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&cleaned[..aligned_len])
    {
        return Some(bytes);
    }
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(&cleaned[..prefix_len])
        .ok()
}

async fn download_remote_image(
    http_clients: &Arc<HttpClientPool>,
    api_base_url: &Url,
    api_key: Option<&str>,
    raw_url: &str,
    authorizer: &dyn UserEndpointAuthorizer,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(&'static str, String), DomainError> {
    let mut current_url = parse_remote_image_url(raw_url)?;

    for hop in 0..=MAX_IMAGE_DOWNLOAD_REDIRECTS {
        authorizer.allow(&current_url).await?;
        let client =
            http_clients.user_endpoint_client(HttpClientProfile::Download, current_url.as_str())?;

        let mut builder = client.get(current_url.clone());
        if let Some(key) = api_key
            && current_url.origin() == api_base_url.origin()
        {
            builder = builder.header(AUTHORIZATION, format!("Bearer {key}"));
        }

        let response = send_cancellable(builder, cancel).await?;
        if let Some(next_url) = redirect_target(&response)? {
            if hop == MAX_IMAGE_DOWNLOAD_REDIRECTS {
                return Err(DomainError::InternalError(format!(
                    "Generated image download exceeded {MAX_IMAGE_DOWNLOAD_REDIRECTS} redirects."
                )));
            }
            current_url = next_url;
            continue;
        }

        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let bytes = read_body_cancellable(response, cancel).await?;

        if !status.is_success() {
            let detail = extract_error_detail(&bytes, status);
            return Err(DomainError::InternalError(format!(
                "Failed to download generated image ({status}): {detail}"
            )));
        }
        if bytes.is_empty() {
            return Err(DomainError::InternalError(
                "Downloaded generated image is empty.".to_string(),
            ));
        }

        let url_ext = Path::new(current_url.path())
            .extension()
            .and_then(OsStr::to_str)
            .and_then(detect_format_from_extension);
        let format = detect_format_from_bytes(&bytes)
            .or_else(|| content_type.as_deref().and_then(detect_format_from_mime))
            .or(url_ext)
            .unwrap_or("png");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return Ok((format, encoded));
    }

    Err(DomainError::InternalError(format!(
        "Generated image download exceeded {MAX_IMAGE_DOWNLOAD_REDIRECTS} redirects."
    )))
}

fn parse_remote_image_url(raw: &str) -> Result<Url, DomainError> {
    let url = Url::parse(raw.trim()).map_err(|error| {
        DomainError::InvalidData(format!("Invalid generated image URL: {error}"))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(DomainError::InvalidData(
            "Generated image URL must use http or https".to_string(),
        ));
    }
    if url.host_str().is_none() {
        return Err(DomainError::InvalidData(
            "Generated image URL must include a host".to_string(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(DomainError::InvalidData(
            "Generated image URL must not include credentials".to_string(),
        ));
    }
    Ok(url)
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
            "Image download redirect Location header is not valid UTF-8".to_string(),
        )
    })?;
    let mut next = response.url().join(location).map_err(|error| {
        DomainError::InvalidData(format!("Invalid image download redirect target: {error}"))
    })?;
    next.set_fragment(None);
    parse_remote_image_url(next.as_str()).map(Some)
}

fn detect_format_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else {
        None
    }
}

fn detect_format_from_mime(mime: &str) -> Option<&'static str> {
    let media_type = mime.split(';').next()?.trim().to_ascii_lowercase();
    match media_type.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpeg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

fn detect_format_from_extension(ext: &str) -> Option<&'static str> {
    match ext
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpeg"),
        "webp" => Some("webp"),
        "gif" => Some("gif"),
        _ => None,
    }
}

fn top_level_error_message(value: &Value) -> Option<String> {
    let err = value.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(msg) = err.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(msg.to_string());
    }
    if let Some(msg) = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(msg.to_string());
    }
    Some(err.to_string())
}

fn extract_error_detail(bytes: &[u8], status: StatusCode) -> String {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        if let Some(msg) = top_level_error_message(&value) {
            return msg;
        }
        for key in ["message", "detail"] {
            if let Some(msg) = value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return msg.to_string();
            }
        }
    }
    let text = String::from_utf8_lossy(bytes).trim().to_string();
    if text.is_empty() {
        status.to_string()
    } else {
        text
    }
}

fn extract_non_image_detail(value: &Value, mode: EndpointMode) -> String {
    if mode == EndpointMode::ChatCompletions
        && let Some(content) = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let snippet: String = content.chars().take(240).collect();
        return format!("OpenAI-Compatible API did not return an image. Response: {snippet}");
    }
    "OpenAI-Compatible API response did not contain recognizable image data.".to_string()
}

async fn send_cancellable(
    builder: reqwest::RequestBuilder,
    cancel: &mut watch::Receiver<bool>,
) -> Result<Response, DomainError> {
    if *cancel.borrow() {
        return Err(DomainError::generation_cancelled_by_user());
    }
    tokio::select! {
        res = builder.send() => res.map_err(|error| DomainError::from(upstream::request_failure(error))),
        changed = cancel.changed() => {
            let _ = changed;
            Err(DomainError::generation_cancelled_by_user())
        }
    }
}

async fn read_body_cancellable(
    response: Response,
    cancel: &mut watch::Receiver<bool>,
) -> Result<bytes::Bytes, DomainError> {
    if *cancel.borrow() {
        return Err(DomainError::generation_cancelled_by_user());
    }
    tokio::select! {
        res = upstream::read_body(response) => res.map_err(DomainError::from),
        changed = cancel.changed() => {
            let _ = changed;
            Err(DomainError::generation_cancelled_by_user())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use base64::Engine;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::watch;
    use url::Url;

    use super::*;
    use tt_domain::models::endpoint_url::http_origin;
    use tt_ports::user_endpoint_access::UserEndpointGrantRuntime;

    const TINY_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    const TINY_JPEG: &[u8] = b"\xFF\xD8\xFF\xE0\x00\x10JFIF";
    const TINY_WEBP: &[u8] = b"RIFF\x12\x00\x00\x00WEBPVP8 ";

    struct TestAuthorizer {
        pool: Arc<HttpClientPool>,
        allowed: HashSet<String>,
        asked: Mutex<Vec<String>>,
    }

    impl TestAuthorizer {
        fn new(pool: Arc<HttpClientPool>, allowed: impl IntoIterator<Item = String>) -> Self {
            Self {
                pool,
                allowed: allowed.into_iter().collect(),
                asked: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl UserEndpointAuthorizer for TestAuthorizer {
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

    async fn read_http_request(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "client closed before full HTTP request");
            buf.extend_from_slice(&chunk[..n]);
            let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
            let content_len = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= head_end + 4 + content_len {
                return String::from_utf8_lossy(&buf).into_owned();
            }
        }
    }

    #[test]
    fn builds_minimal_default_payloads_and_merges_extra_json() {
        let img_payload = build_generation_payload(
            &json!({
                "model": "gpt-image-1",
                "prompt": "a lighthouse at dawn",
                "width": 1024,
                "height": 768
            }),
            EndpointMode::ImagesGenerations,
        )
        .unwrap();
        assert_eq!(img_payload.get("model"), Some(&json!("gpt-image-1")));
        assert_eq!(
            img_payload.get("prompt"),
            Some(&json!("a lighthouse at dawn"))
        );
        assert_eq!(img_payload.get("n"), Some(&json!(1)));
        assert_eq!(img_payload.get("size"), Some(&json!("1024x768")));
        assert!(
            !img_payload.contains_key("response_format"),
            "must not force response_format by default"
        );

        let merged = build_generation_payload(
            &json!({
                "model": "gpt-image-1",
                "prompt": "sunset",
                "width": 512,
                "height": 512,
                "extra_params": "{\"quality\":\"high\",\"size\":\"auto\",\"style\":\"vivid\"}"
            }),
            EndpointMode::ImagesGenerations,
        )
        .unwrap();
        assert_eq!(merged.get("quality"), Some(&json!("high")));
        assert_eq!(merged.get("size"), Some(&json!("auto")));
        assert_eq!(merged.get("style"), Some(&json!("vivid")));

        let chat_payload = build_generation_payload(
            &json!({
                "model": "google/gemini-2.5-flash-image-preview",
                "prompt": "a red fox",
                "extra_params": "{\"image_config\":{\"aspect_ratio\":\"16:9\"}}"
            }),
            EndpointMode::ChatCompletions,
        )
        .unwrap();
        assert_eq!(
            chat_payload.get("messages"),
            Some(&json!([{ "role": "user", "content": "a red fox" }]))
        );
        assert_eq!(
            chat_payload.get("modalities"),
            Some(&json!(["image", "text"]))
        );
        assert_eq!(
            chat_payload.get("image_config"),
            Some(&json!({ "aspect_ratio": "16:9" }))
        );
    }

    #[test]
    fn rejects_invalid_or_non_object_extra_json_fail_fast() {
        let bad_syntax = build_generation_payload(
            &json!({
                "model": "m",
                "prompt": "p",
                "extra_params": "{not valid json"
            }),
            EndpointMode::ImagesGenerations,
        )
        .unwrap_err();
        assert_eq!(bad_syntax.status, 400);
        assert!(
            bad_syntax
                .body
                .as_str()
                .unwrap()
                .contains("Invalid Extra JSON Parameters")
        );

        let non_object = build_generation_payload(
            &json!({
                "model": "m",
                "prompt": "p",
                "extra_params": "[1, 2, 3]"
            }),
            EndpointMode::ImagesGenerations,
        )
        .unwrap_err();
        assert_eq!(non_object.status, 400);
        assert!(
            non_object
                .body
                .as_str()
                .unwrap()
                .contains("must be a JSON object")
        );
    }

    #[test]
    fn extracts_images_from_images_and_chat_completions_shapes() {
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_PNG);
        let jpeg_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_JPEG);
        let webp_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_WEBP);

        // /images/generations b64_json
        let extracted = extract_image(
            &json!({ "data": [{ "b64_json": jpeg_b64 }] }),
            EndpointMode::ImagesGenerations,
        )
        .unwrap();
        let (fmt, out) = match extracted {
            ExtractedImage::RawBase64(data) => finalize_inline_base64(&data, None, None).unwrap(),
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(fmt, "jpeg");
        assert_eq!(out, jpeg_b64);

        // OpenRouter choices[0].message.images[0].image_url.url data URI
        let openrouter = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Here is your image",
                    "images": [{
                        "type": "image_url",
                        "image_url": { "url": format!("data:image/webp;base64,{webp_b64}") }
                    }]
                }
            }]
        });
        let extracted = extract_image(&openrouter, EndpointMode::ChatCompletions).unwrap();
        let (fmt, out) = match extracted {
            ExtractedImage::DataUri { mime, data } => {
                finalize_inline_base64(&data, mime.as_deref(), None).unwrap()
            }
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(fmt, "webp");
        assert_eq!(out, webp_b64);

        // Structured content array image_url
        let structured = json!({
            "choices": [{
                "message": {
                    "content": [
                        { "type": "text", "text": "Generated:" },
                        { "type": "image_url", "image_url": { "url": "https://cdn.example/img.png" } }
                    ]
                }
            }]
        });
        assert_eq!(
            extract_image(&structured, EndpointMode::ChatCompletions),
            Some(ExtractedImage::RemoteUrl(
                "https://cdn.example/img.png".to_string()
            ))
        );

        // Markdown data URI inside string content
        let md_data = json!({
            "choices": [{
                "message": {
                    "content": format!("![result](data:image/png;base64,{png_b64})")
                }
            }]
        });
        assert_eq!(
            extract_image(&md_data, EndpointMode::ChatCompletions),
            Some(ExtractedImage::DataUri {
                mime: Some("image/png".to_string()),
                data: png_b64,
            })
        );

        // Markdown remote URL inside string content
        let md_url = json!({
            "choices": [{
                "message": {
                    "content": "Done!\n![pic](https://files.example.test/out.jpg?sig=1)"
                }
            }]
        });
        assert_eq!(
            extract_image(&md_url, EndpointMode::ChatCompletions),
            Some(ExtractedImage::RemoteUrl(
                "https://files.example.test/out.jpg?sig=1".to_string()
            ))
        );
    }

    #[tokio::test]
    async fn models_endpoint_handles_optional_api_key_and_base_path() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                captured.push(req);
                let body = r#"{"data":[{"id":"z-model"},{"id":"a-model","name":"Alpha Model"}]}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            captured
        });

        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        pool.allow_user_endpoints(std::slice::from_ref(&origin));
        let (_tx, cancel) = watch::channel(false);

        // Keyless request omits Authorization header
        let keyless_res = handle_models(
            &pool,
            &SdRouteRequest {
                path: "openai-compat/models".to_string(),
                body: json!({ "url": format!("{origin}/api/v1/") }),
                credentials: SdRouteCredentials::OpenAiCompat { api_key: None },
            },
            cancel.clone(),
        )
        .await
        .unwrap();
        assert_eq!(keyless_res.status, 200);
        assert_eq!(
            keyless_res.body,
            json!([
                { "value": "a-model", "text": "Alpha Model" },
                { "value": "z-model", "text": "z-model" }
            ])
        );

        // Keyed request includes Bearer token
        let keyed_res = handle_models(
            &pool,
            &SdRouteRequest {
                path: "openai-compat/models".to_string(),
                body: json!({ "url": format!("{origin}/api/v1") }),
                credentials: SdRouteCredentials::OpenAiCompat {
                    api_key: Some("secret-token".to_string()),
                },
            },
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(keyed_res.status, 200);

        let requests = server.await.unwrap();
        let req0 = requests[0].to_ascii_lowercase();
        assert!(req0.starts_with("get /api/v1/models http/1.1\r\n"));
        assert!(!req0.contains("authorization:"));

        let req1 = requests[1].to_ascii_lowercase();
        assert!(req1.starts_with("get /api/v1/models http/1.1\r\n"));
        assert!(req1.contains("authorization: bearer secret-token\r\n"));
    }

    #[tokio::test]
    async fn remote_image_url_authorizes_other_origin_and_strips_auth_header() {
        let cdn_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn_origin = format!("http://{}", cdn_listener.local_addr().unwrap());
        let cdn_image_url = format!("{cdn_origin}/generated/pic");

        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_origin = format!("http://{}", api_listener.local_addr().unwrap());

        let cdn_url_for_api = cdn_image_url.clone();
        let api_server = tokio::spawn(async move {
            let mut api_requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = api_listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                api_requests.push(req);
                let body = json!({ "data": [{ "url": cdn_url_for_api }] }).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            api_requests
        });

        let cdn_server = tokio::spawn(async move {
            let (mut stream, _) = cdn_listener.accept().await.unwrap();
            let req = read_http_request(&mut stream).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                TINY_WEBP.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(TINY_WEBP).await.unwrap();
            req
        });

        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        pool.allow_user_endpoints(std::slice::from_ref(&api_origin));
        let (_tx, cancel) = watch::channel(false);

        // 1. Denied CDN origin fails before downloading
        let denied = TestAuthorizer::new(Arc::clone(&pool), [api_origin.clone()]);
        let err = handle_generate(
            &pool,
            &SdRouteRequest {
                path: "openai-compat/generate".to_string(),
                body: json!({
                    "url": format!("{api_origin}/v1"),
                    "endpoint_mode": "images_generations",
                    "model": "gpt-image-1",
                    "prompt": "mountain lake"
                }),
                credentials: SdRouteCredentials::OpenAiCompat {
                    api_key: Some("top-secret".to_string()),
                },
            },
            &denied,
            cancel.clone(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Cancelled(_)));
        assert_eq!(
            *denied.asked.lock().unwrap(),
            std::slice::from_ref(&cdn_image_url)
        );

        // 2. Allowed CDN origin downloads bytes, strips Authorization, detects WebP from magic bytes
        let allowed = TestAuthorizer::new(Arc::clone(&pool), [api_origin.clone(), cdn_origin]);
        let res = handle_generate(
            &pool,
            &SdRouteRequest {
                path: "openai-compat/generate".to_string(),
                body: json!({
                    "url": format!("{api_origin}/v1"),
                    "endpoint_mode": "images_generations",
                    "model": "gpt-image-1",
                    "prompt": "mountain lake"
                }),
                credentials: SdRouteCredentials::OpenAiCompat {
                    api_key: Some("top-secret".to_string()),
                },
            },
            &allowed,
            cancel,
        )
        .await
        .unwrap();

        assert_eq!(res.status, 200);
        assert_eq!(
            res.body,
            json!({
                "format": "webp",
                "image": base64::engine::general_purpose::STANDARD.encode(TINY_WEBP)
            })
        );

        let api_reqs = api_server.await.unwrap();
        assert!(
            api_reqs[1]
                .to_ascii_lowercase()
                .contains("authorization: bearer top-secret\r\n")
        );
        let cdn_req = cdn_server.await.unwrap().to_ascii_lowercase();
        assert!(cdn_req.starts_with("get /generated/pic http/1.1\r\n"));
        assert!(
            !cdn_req.contains("authorization:"),
            "cross-origin image download must strip Authorization"
        );
    }
}
