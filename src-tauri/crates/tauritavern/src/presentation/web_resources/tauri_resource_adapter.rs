use crate::platform::identity::HOST_IDENTITY;
use std::borrow::Cow;
use std::sync::Arc;
use tt_contracts::client_asset_paths::is_server_plugin_route;
use tt_contracts::host::{HostKind, HostPlatform};

#[cfg(any(dev, debug_assertions))]
use tauri::Manager;
use tauri::http::header::{
    ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, DATE, ETAG,
    EXPIRES, HeaderName, HeaderValue, LAST_MODIFIED, LOCATION, PRAGMA, VARY,
};
use tauri::http::header::{
    CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LOCATION,
};
use tauri::http::{Method, StatusCode};
use tauri::utils::assets::{AssetKey, AssetsIter, CspHash};
use tt_application::dto::server_plugin_dto::ServerPluginRequestDto;
use tt_application::services::host_resource_service::{
    HostResourceDeliveryCapabilities, HostResourceResponse, HostResourceResponseBody,
    HostResourceService, is_host_resource_path,
};
use tt_application::services::server_plugin_service::ServerPluginService;

const MAX_WEB_RESOURCE_PLUGIN_BODY_BYTES: usize = 64 * 1024 * 1024;
const WRY_DELIVERY: HostResourceDeliveryCapabilities = resource_delivery(false);
#[cfg(any(dev, debug_assertions))]
const DEV_IPC_DELIVERY: HostResourceDeliveryCapabilities = resource_delivery(true);

const fn resource_delivery(over_ipc: bool) -> HostResourceDeliveryCapabilities {
    let delivery = match HOST_IDENTITY.platform {
        HostPlatform::Android if over_ipc => HostResourceDeliveryCapabilities::new(false),
        HostPlatform::Android => {
            HostResourceDeliveryCapabilities::new(false).with_streamed_bodies()
        }
        HostPlatform::Windows
        | HostPlatform::Macos
        | HostPlatform::Linux
        | HostPlatform::Ios
        | HostPlatform::Ohos => HostResourceDeliveryCapabilities::new(true),
    };
    match HOST_IDENTITY.kind {
        HostKind::Mobile if !delivery.streams_bodies() => {
            delivery.with_max_third_party_asset_bytes(32 * 1024 * 1024)
        }
        HostKind::Mobile | HostKind::Desktop => delivery,
    }
}

/// Tauri resolves embedded assets before the host callback; `Some(empty)` prevents its
/// index.html fallback for host resource paths.
pub(crate) fn read_host_resource_paths_as_empty_assets<R: tauri::Runtime>(
    context: &mut tauri::Context<R>,
) {
    let embedded = context.set_assets(Box::new(VacantAssets));
    context.set_assets(Box::new(EmbeddedAssetsWithEmptyHostResources { embedded }));
}

struct EmbeddedAssetsWithEmptyHostResources<R: tauri::Runtime> {
    embedded: Box<dyn tauri::Assets<R>>,
}

impl<R: tauri::Runtime> tauri::Assets<R> for EmbeddedAssetsWithEmptyHostResources<R> {
    fn setup(&self, app: &tauri::App<R>) {
        self.embedded.setup(app);
    }

    fn get(&self, key: &AssetKey) -> Option<Cow<'_, [u8]>> {
        if is_host_resource_path(key.as_ref()) || is_server_plugin_route(key.as_ref()) {
            return Some(Cow::Borrowed(&[]));
        }
        self.embedded.get(key)
    }

    fn iter(&self) -> Box<AssetsIter<'_>> {
        self.embedded.iter()
    }

    fn csp_hashes(&self, html_path: &AssetKey) -> Box<dyn Iterator<Item = CspHash<'_>> + '_> {
        self.embedded.csp_hashes(html_path)
    }
}

struct VacantAssets;

impl<R: tauri::Runtime> tauri::Assets<R> for VacantAssets {
    fn get(&self, _key: &AssetKey) -> Option<Cow<'_, [u8]>> {
        unreachable!("the asset slot is refilled before the app is built")
    }

    fn iter(&self) -> Box<AssetsIter<'_>> {
        unreachable!("the asset slot is refilled before the app is built")
    }

    fn csp_hashes(&self, _html_path: &AssetKey) -> Box<dyn Iterator<Item = CspHash<'_>> + '_> {
        unreachable!("the asset slot is refilled before the app is built")
    }
}

pub(crate) fn handle_tauri_web_resource_request(
    host_resources: &HostResourceService,
    server_plugins: Option<&Arc<ServerPluginService>>,
    request: &tauri::http::Request<Vec<u8>>,
    response: &mut tauri::http::Response<Cow<'static, [u8]>>,
) {
    if let Some(host_response) = dispatch_tauri_host_resource_request(host_resources, request) {
        apply_host_resource_response(response, host_response);
        return;
    }

    if is_tauri_app_uri(request.uri())
        && is_server_plugin_route(request.uri().path())
        && let Some(server_plugins) = server_plugins
    {
        let host_response = serve_server_plugin_web_resource_sync(server_plugins, request);
        apply_host_resource_response(response, host_response);
    }
}

pub(crate) fn dispatch_tauri_host_resource_request(
    host_resources: &HostResourceService,
    request: &tauri::http::Request<Vec<u8>>,
) -> Option<HostResourceResponse> {
    if !is_tauri_app_uri(request.uri()) {
        return None;
    }
    host_resources.try_serve(request, WRY_DELIVERY)
}

#[cfg(any(dev, debug_assertions))]
pub(crate) fn serve_dev_protocol_resource_from_app<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    request: &tauri::http::Request<Vec<u8>>,
) -> HostResourceResponse {
    serve_dev_web_resource_from_app(app_handle, request, WRY_DELIVERY)
}

#[cfg(any(dev, debug_assertions))]
pub(crate) fn serve_dev_ipc_resource_from_app<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    request: &tauri::http::Request<Vec<u8>>,
) -> HostResourceResponse {
    serve_dev_web_resource_from_app(app_handle, request, DEV_IPC_DELIVERY)
}

#[cfg(any(dev, debug_assertions))]
pub(crate) async fn serve_dev_server_plugin_from_app<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    request: &tauri::http::Request<Vec<u8>>,
) -> HostResourceResponse {
    let server_plugins = app_handle.state::<Arc<ServerPluginService>>();
    serve_server_plugin_web_resource_async(server_plugins.inner(), request).await
}

#[cfg(any(dev, debug_assertions))]
fn serve_dev_web_resource_from_app<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    request: &tauri::http::Request<Vec<u8>>,
    delivery: HostResourceDeliveryCapabilities,
) -> HostResourceResponse {
    let host_resources = app_handle.state::<Arc<HostResourceService>>();
    host_resources.serve(request, delivery)
}

fn serve_server_plugin_web_resource_sync(
    server_plugins: &Arc<ServerPluginService>,
    request: &tauri::http::Request<Vec<u8>>,
) -> HostResourceResponse {
    let service = Arc::clone(server_plugins);
    let owned_request = clone_request(request);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    tauri::async_runtime::spawn(async move {
        let response = serve_server_plugin_web_resource_async(&service, &owned_request).await;
        let _ = tx.send(response);
    });
    rx.recv().unwrap_or_else(|_| {
        text_host_response(StatusCode::BAD_GATEWAY, "Server plugin task failed")
    })
}

pub(crate) async fn serve_server_plugin_web_resource_async(
    server_plugins: &ServerPluginService,
    request: &tauri::http::Request<Vec<u8>>,
) -> HostResourceResponse {
    let method = request.method();
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        let mut response = text_host_response(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
        response
            .headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET, HEAD, OPTIONS"));
        return response;
    }

    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());

    let headers = request
        .headers()
        .iter()
        .filter(|(name, _)| is_forwarded_subresource_request_header(name.as_str()))
        .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
        .collect();

    let prepared = match server_plugins.prepare_request(ServerPluginRequestDto {
        method: method.as_str().to_string(),
        path_and_query,
        headers,
        body: Vec::new(),
    }) {
        Ok(prepared) => prepared,
        Err(error) => return text_host_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };

    let plugin_response = match server_plugins.forward(prepared).await {
        Ok(Some(response)) => response,
        Ok(None) => return text_host_response(StatusCode::NOT_FOUND, "Not Found"),
        Err(error) => return text_host_response(StatusCode::BAD_GATEWAY, &error.to_string()),
    };

    let status = StatusCode::from_u16(plugin_response.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let body_bytes = if *method == Method::HEAD {
        Vec::new()
    } else if let Some(mut reader) = plugin_response.body {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 32 * 1024];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => {
                    if bytes.len() + read > MAX_WEB_RESOURCE_PLUGIN_BODY_BYTES {
                        return text_host_response(
                            StatusCode::BAD_GATEWAY,
                            "Server plugin subresource response exceeded size limit",
                        );
                    }
                    bytes.extend_from_slice(&chunk[..read]);
                }
                Err(error) => {
                    return text_host_response(StatusCode::BAD_GATEWAY, &error.to_string());
                }
            }
        }
        bytes
    } else {
        Vec::new()
    };

    let mut host_response = HostResourceResponse::new(HostResourceResponseBody::Bytes(body_bytes));
    *host_response.status_mut() = status;
    for (name, value) in plugin_response.headers {
        if !is_forwarded_subresource_response_header(&name) {
            continue;
        }
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(&value),
        ) {
            host_response
                .headers_mut()
                .append(header_name, header_value);
        }
    }
    if *method != Method::HEAD
        && let Ok(length) = HeaderValue::from_str(&host_response.body().len().to_string())
    {
        host_response.headers_mut().insert(CONTENT_LENGTH, length);
    }
    host_response
}

fn clone_request(request: &tauri::http::Request<Vec<u8>>) -> tauri::http::Request<Vec<u8>> {
    let mut builder = tauri::http::Request::builder()
        .method(request.method().clone())
        .uri(request.uri().clone());
    for (name, value) in request.headers() {
        builder = builder.header(name, value);
    }
    builder
        .body(request.body().clone())
        .expect("cloning valid http request")
}

fn is_forwarded_subresource_request_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept"
            | "accept-language"
            | "cache-control"
            | "if-modified-since"
            | "if-none-match"
            | "if-range"
            | "pragma"
            | "range"
    )
}

fn is_forwarded_subresource_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept-ranges"
            | "allow"
            | "cache-control"
            | "content-disposition"
            | "content-language"
            | "content-length"
            | "content-location"
            | "content-range"
            | "content-type"
            | "date"
            | "etag"
            | "expires"
            | "last-modified"
            | "location"
            | "pragma"
            | "vary"
    )
}

fn text_host_response(status: StatusCode, message: &str) -> HostResourceResponse {
    let bytes = message.as_bytes().to_vec();
    let length = bytes.len();
    let mut response = HostResourceResponse::new(HostResourceResponseBody::Bytes(bytes));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(len) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(CONTENT_LENGTH, len);
    }
    response
}

fn is_tauri_app_uri(uri: &tauri::http::Uri) -> bool {
    uri.scheme_str() == Some("tauri")
        && uri
            .authority()
            .is_some_and(|authority| authority.as_str() == "localhost")
}

pub(crate) fn apply_host_resource_response(
    response: &mut tauri::http::Response<Cow<'static, [u8]>>,
    host_response: HostResourceResponse,
) {
    let (parts, body) = host_response.into_parts();
    *response.status_mut() = parts.status;

    clear_replaced_host_resource_headers(response);
    response.headers_mut().extend(parts.headers);

    *response.body_mut() = match body {
        HostResourceResponseBody::Bytes(bytes) => Cow::Owned(bytes),
        #[cfg(target_os = "android")]
        HostResourceResponseBody::Stream(stream) => {
            super::android_body_stream::hand_over(response, stream)
        }
        #[cfg(not(target_os = "android"))]
        HostResourceResponseBody::Stream(_) => {
            unreachable!("only the Android Wry delivery streams bodies")
        }
    };
}

fn clear_replaced_host_resource_headers(response: &mut tauri::http::Response<Cow<'static, [u8]>>) {
    let headers = response.headers_mut();
    for name in [
        ACCEPT_RANGES,
        ALLOW,
        CACHE_CONTROL,
        CONTENT_DISPOSITION,
        CONTENT_ENCODING,
        CONTENT_LANGUAGE,
        CONTENT_LENGTH,
        CONTENT_LOCATION,
        CONTENT_RANGE,
        CONTENT_TYPE,
        DATE,
        ETAG,
        EXPIRES,
        LAST_MODIFIED,
        LOCATION,
        PRAGMA,
        VARY,
    ] {
        headers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tauri::http::HeaderValue;
    use tauri::http::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, VARY};
    use tauri::http::{Request, Response, StatusCode};

    use tt_ports::host_resource::{
        HostResourceAssetStore, HostResourceSourceRequest, HostResourceStoreError,
        OpenedHostResource,
    };

    use super::*;

    #[derive(Default)]
    struct NoopStore {
        opens: AtomicUsize,
    }

    impl HostResourceAssetStore for NoopStore {
        fn open(
            &self,
            _request: HostResourceSourceRequest<'_>,
        ) -> Result<OpenedHostResource, HostResourceStoreError> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            Err(HostResourceStoreError::not_found("missing"))
        }
    }

    #[test]
    fn production_origin_gate_accepts_only_canonical_tauri_origin() {
        for accepted in [
            "tauri://localhost/backgrounds/a.mp4",
            "tauri://localhost/backgrounds/a.mp4?x=1",
        ] {
            assert!(is_tauri_app_uri(&accepted.parse().expect("accepted URI")));
        }
        for rejected in [
            "/backgrounds/a.mp4",
            "https://example.com/backgrounds/a.mp4",
            "tauri://evil.example/backgrounds/a.mp4",
            "tauri://localhost:80/backgrounds/a.mp4",
        ] {
            assert!(!is_tauri_app_uri(&rejected.parse().expect("rejected URI")));
        }
    }

    #[test]
    fn unhandled_production_request_leaves_response_unchanged() {
        let host_resources = HostResourceService::new(false, Arc::new(NoopStore::default()));
        let request = Request::builder()
            .method("GET")
            .uri("tauri://localhost/index.html")
            .body(Vec::new())
            .expect("request");
        let mut response: Response<Cow<'static, [u8]>> =
            Response::new(Cow::Owned(b"frontend".to_vec()));
        *response.status_mut() = StatusCode::OK;

        handle_tauri_web_resource_request(&host_resources, None, &request, &mut response);

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.body().as_ref(), b"frontend");
        assert!(response.headers().get(CONTENT_TYPE).is_none());
    }

    #[test]
    fn external_matching_path_is_not_dispatched() {
        let store = Arc::new(NoopStore::default());
        let host_resources = HostResourceService::new(false, Arc::clone(&store));
        let request = Request::builder()
            .method("GET")
            .uri("https://example.com/backgrounds/a.mp4")
            .body(Vec::new())
            .expect("request");
        let mut response: Response<Cow<'static, [u8]>> =
            Response::new(Cow::Owned(b"external".to_vec()));

        handle_tauri_web_resource_request(&host_resources, None, &request, &mut response);

        assert_eq!(response.body().as_ref(), b"external");
        assert_eq!(store.opens.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn apply_host_response_applies_status_headers_and_body() {
        let mut host_response =
            HostResourceResponse::new(HostResourceResponseBody::Bytes(b"ab".to_vec()));
        *host_response.status_mut() = StatusCode::PARTIAL_CONTENT;
        host_response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
        host_response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static("2"));
        let mut response: Response<Cow<'static, [u8]>> = Response::new(Cow::Owned(Vec::new()));

        apply_host_resource_response(&mut response, host_response);

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.body().as_ref(), b"ab");
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("video/mp4")
        );
        assert_eq!(
            response
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("2")
        );
    }

    #[test]
    fn apply_host_response_removes_stale_entity_headers() {
        let mut host_response =
            HostResourceResponse::new(HostResourceResponseBody::Bytes(b"ab".to_vec()));
        host_response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        host_response
            .headers_mut()
            .insert(ETAG, HeaderValue::from_static("W/\"new\""));
        let mut response: Response<Cow<'static, [u8]>> = Response::new(Cow::Owned(b"old".to_vec()));
        response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static("999"));
        response
            .headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static("br"));
        response
            .headers_mut()
            .insert(VARY, HeaderValue::from_static("accept-encoding"));
        response
            .headers_mut()
            .insert(ETAG, HeaderValue::from_static("W/\"old\""));
        response.headers_mut().insert(
            LAST_MODIFIED,
            HeaderValue::from_static("Tue, 15 Nov 1994 12:45:26 GMT"),
        );
        response.headers_mut().insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'self'"),
        );

        apply_host_resource_response(&mut response, host_response);

        assert_eq!(response.body().as_ref(), b"ab");
        assert!(response.headers().get(CONTENT_LENGTH).is_none());
        assert!(response.headers().get(CONTENT_ENCODING).is_none());
        assert!(response.headers().get(VARY).is_none());
        assert_eq!(response.headers()[ETAG], "W/\"new\"");
        assert!(!response.headers().contains_key(LAST_MODIFIED));
        assert_eq!(
            response.headers()[CONTENT_SECURITY_POLICY],
            "default-src 'self'"
        );
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/plain")
        );
    }

    #[tokio::test]
    async fn server_plugin_subresource_returns_404_when_disabled_and_405_for_post() {
        use tt_adapter_http::HttpClientPool;
        use tt_adapter_provider_http::HttpServerPluginRuntime;

        let temp = tempfile::tempdir().expect("temp dir");
        let runtime = Arc::new(HttpServerPluginRuntime::new(
            Arc::new(HttpClientPool::new("TauriTavern/test")),
            false,
            temp.path().to_path_buf(),
            temp.path().join("host.mjs"),
            Vec::new(),
        ));
        let service = ServerPluginService::new(runtime);

        let get_req = Request::builder()
            .method(Method::GET)
            .uri("tauri://localhost/api/plugins/cl-helper/avatar-thumb/a.png")
            .body(Vec::new())
            .expect("request");
        let get_resp = serve_server_plugin_web_resource_async(&service, &get_req).await;
        assert_eq!(get_resp.status(), StatusCode::NOT_FOUND);

        let post_req = Request::builder()
            .method(Method::POST)
            .uri("tauri://localhost/api/plugins/cl-helper/self-update")
            .body(Vec::new())
            .expect("request");
        let post_resp = serve_server_plugin_web_resource_async(&service, &post_req).await;
        assert_eq!(post_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
