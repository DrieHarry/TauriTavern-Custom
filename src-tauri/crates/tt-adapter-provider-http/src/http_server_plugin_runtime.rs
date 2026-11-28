use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use reqwest::header::{
    ACCEPT_ENCODING, CONNECTION, CONTENT_LENGTH, HOST, HeaderValue, RANGE, TE, TRAILER,
    TRANSFER_ENCODING, UPGRADE,
};
use reqwest::{Method, StatusCode, Url};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tt_adapter_http::{HttpClientPool, HttpClientProfile, upstream};
use tt_contracts::server_plugins::{
    LoadedServerPluginDto, ServerPluginLoadErrorDto, ServerPluginRuntimeStateDto,
    ServerPluginStatusDto,
};
use tt_domain::errors::DomainError;
use tt_domain::models::settings::{ServerPluginHostMode, ServerPluginsSettings};
use tt_ports::server_plugins::{ServerPluginRequest, ServerPluginResponse, ServerPluginRuntime};
use uuid::Uuid;

use crate::http_passthrough::{ACCEPTED_ENCODINGS, build_header_map, prepare_response_stream};

const READY_PREFIX: &str = "TAURITAVERN_PLUGIN_HOST_READY:";
const SECRET_HEADER: &str = "x-tauritavern-plugin-secret";
const INTERNAL_STATUS_PATH: &str = "/__tt_plugin_host__/status";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(4);
const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_TAIL_LIMIT: usize = 20;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone)]
enum ActiveTarget {
    Disabled,
    Local { base_url: Url, secret: String },
    Remote { base_url: Url },
    Error(String),
}

struct ManagedChild {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
    stderr_tail: Arc<StdMutex<VecDeque<String>>>,
}

impl ManagedChild {
    async fn stop(mut self) {
        // Closing stdin notifies `--watch-stdin` in server-plugin-host.mjs to run plugin exit() hooks.
        self.stdin.take();
        let exited = tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, self.child.wait()).await;
        if exited.is_err() {
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        }
        self.stdout_task.abort();
        self.stderr_task.abort();
    }

    fn stderr_summary(&self) -> String {
        let lines = self.stderr_tail.lock().unwrap();
        lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

struct LifecycleState {
    settings: ServerPluginsSettings,
    state: ServerPluginRuntimeStateDto,
    node_version: Option<String>,
    endpoint: Option<String>,
    error: Option<String>,
    plugins: Vec<LoadedServerPluginDto>,
    load_errors: Vec<ServerPluginLoadErrorDto>,
    child: Option<ManagedChild>,
}

impl LifecycleState {
    fn new() -> Self {
        Self {
            settings: ServerPluginsSettings::default(),
            state: ServerPluginRuntimeStateDto::Disabled,
            node_version: None,
            endpoint: None,
            error: None,
            plugins: Vec::new(),
            load_errors: Vec::new(),
            child: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostReadyMessage {
    host: String,
    port: u16,
    node_version: Option<String>,
    #[serde(default)]
    plugins: Vec<LoadedServerPluginDto>,
    #[serde(default)]
    errors: Vec<ServerPluginLoadErrorDto>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteHostStatusPayload {
    ok: bool,
    node_version: Option<String>,
    #[serde(default)]
    plugins: Vec<LoadedServerPluginDto>,
    #[serde(default)]
    errors: Vec<ServerPluginLoadErrorDto>,
}

pub struct HttpServerPluginRuntime {
    http_clients: Arc<HttpClientPool>,
    supports_local_runtime: bool,
    data_root: PathBuf,
    plugins_dir: PathBuf,
    host_script_path: PathBuf,
    host_script_bytes: Vec<u8>,
    target: RwLock<ActiveTarget>,
    lifecycle: Mutex<LifecycleState>,
}

impl HttpServerPluginRuntime {
    pub fn new(
        http_clients: Arc<HttpClientPool>,
        supports_local_runtime: bool,
        data_root: PathBuf,
        host_script_path: PathBuf,
        host_script_bytes: Vec<u8>,
    ) -> Self {
        let plugins_dir = data_root.join("plugins");
        Self {
            http_clients,
            supports_local_runtime,
            data_root,
            plugins_dir,
            host_script_path,
            host_script_bytes,
            target: RwLock::new(ActiveTarget::Disabled),
            lifecycle: Mutex::new(LifecycleState::new()),
        }
    }

    async fn apply_settings_locked(
        &self,
        state: &mut LifecycleState,
        settings: ServerPluginsSettings,
    ) -> Result<(), DomainError> {
        let settings = settings.normalized();
        if let Some(child) = state.child.take() {
            child.stop().await;
        }

        state.settings = settings.clone();
        state.node_version = None;
        state.endpoint = None;
        state.error = None;
        state.plugins.clear();
        state.load_errors.clear();

        if !settings.enabled {
            state.state = ServerPluginRuntimeStateDto::Disabled;
            *self.target.write().await = ActiveTarget::Disabled;
            return Ok(());
        }

        match settings.mode {
            ServerPluginHostMode::Local => {
                if !self.supports_local_runtime {
                    let message = "Local Node.js server plugins are only available on desktop. Switch to Remote mode to connect to an external plugin host.".to_string();
                    state.state = ServerPluginRuntimeStateDto::Error;
                    state.error = Some(message.clone());
                    *self.target.write().await = ActiveTarget::Error(message.clone());
                    return Err(DomainError::InvalidData(message));
                }

                state.state = ServerPluginRuntimeStateDto::Starting;
                match self.spawn_local_host(&settings).await {
                    Ok((child, base_url, secret, ready)) => {
                        state.state = ServerPluginRuntimeStateDto::Running;
                        state.node_version = ready.node_version;
                        state.endpoint = Some(base_url.as_str().trim_end_matches('/').to_string());
                        state.plugins = ready.plugins;
                        state.load_errors = ready.errors;
                        state.child = Some(child);
                        *self.target.write().await = ActiveTarget::Local { base_url, secret };
                        Ok(())
                    }
                    Err(error) => {
                        let message = error.to_string();
                        state.state = ServerPluginRuntimeStateDto::Error;
                        state.error = Some(message.clone());
                        *self.target.write().await = ActiveTarget::Error(message);
                        Err(error)
                    }
                }
            }
            ServerPluginHostMode::Remote => {
                let base_url = match settings.remote_base_url() {
                    Ok(Some(url)) => url,
                    Ok(None) => {
                        let message = "Server plugin host URL is required".to_string();
                        state.state = ServerPluginRuntimeStateDto::Error;
                        state.error = Some(message.clone());
                        *self.target.write().await = ActiveTarget::Error(message.clone());
                        return Err(DomainError::InvalidData(message));
                    }
                    Err(error) => {
                        let message = error.to_string();
                        state.state = ServerPluginRuntimeStateDto::Error;
                        state.error = Some(message.clone());
                        *self.target.write().await = ActiveTarget::Error(message);
                        return Err(error);
                    }
                };

                state.endpoint = Some(base_url.as_str().trim_end_matches('/').to_string());
                *self.target.write().await = ActiveTarget::Remote {
                    base_url: base_url.clone(),
                };
                self.probe_remote_host(state, &base_url).await;
                Ok(())
            }
        }
    }

    async fn spawn_local_host(
        &self,
        settings: &ServerPluginsSettings,
    ) -> Result<(ManagedChild, Url, String, HostReadyMessage), DomainError> {
        tokio::fs::create_dir_all(&self.plugins_dir)
            .await
            .map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to create server plugins directory {}: {error}",
                    self.plugins_dir.display()
                ))
            })?;
        ensure_host_script(&self.host_script_path, &self.host_script_bytes).await?;

        let program = if settings.node_path.is_empty() {
            "node"
        } else {
            settings.node_path.as_str()
        };
        let secret = format!(
            "{}{}{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let cwd = compute_node_cwd(&self.data_root);
        let user_dir = self.data_root.join("default-user");

        let mut command = Command::new(program);
        command
            .arg(&self.host_script_path)
            .arg("--managed")
            .arg("--watch-stdin")
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg("0")
            .current_dir(&cwd)
            .env("TAURITAVERN_PLUGINS_DIR", &self.plugins_dir)
            .env("TAURITAVERN_DATA_ROOT", &self.data_root)
            .env("TAURITAVERN_USER_DIR", &user_dir)
            .env("TAURITAVERN_PLUGIN_SECRET", &secret)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);

        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                DomainError::InternalError(format!(
                    "Node.js executable '{program}' was not found. Install Node.js (>= 20) or set the Node.js path in TauriTavern Settings."
                ))
            } else {
                DomainError::InternalError(format!(
                    "Failed to start server plugin host '{program}': {error}"
                ))
            }
        })?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| {
            DomainError::InternalError("Server plugin host stdout pipe was unavailable".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            DomainError::InternalError("Server plugin host stderr pipe was unavailable".to_string())
        })?;

        let stderr_tail = Arc::new(StdMutex::new(VecDeque::with_capacity(STDERR_TAIL_LIMIT)));
        let stderr_tail_writer = Arc::clone(&stderr_tail);
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!(target: "server_plugins", "{line}");
                let mut buffer = stderr_tail_writer.lock().unwrap();
                if buffer.len() == STDERR_TAIL_LIMIT {
                    buffer.pop_front();
                }
                buffer.push_back(line);
            }
        });

        let mut stdout_lines = BufReader::new(stdout).lines();
        let ready = tokio::time::timeout(STARTUP_TIMEOUT, async {
            while let Some(line) = stdout_lines.next_line().await.map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed reading server plugin host output: {error}"
                ))
            })? {
                if let Some(json_str) = line.strip_prefix(READY_PREFIX) {
                    return serde_json::from_str::<HostReadyMessage>(json_str).map_err(|error| {
                        DomainError::InternalError(format!(
                            "Invalid server plugin host handshake: {error}"
                        ))
                    });
                }
                tracing::debug!(target: "server_plugins", "stdout: {line}");
            }
            Err(DomainError::InternalError(
                "Server plugin host exited before reporting ready".to_string(),
            ))
        })
        .await;

        let ready = match ready {
            Ok(Ok(message)) => message,
            Ok(Err(error)) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                stderr_task.abort();
                let tail = stderr_tail
                    .lock()
                    .unwrap()
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(if tail.is_empty() {
                    error
                } else {
                    DomainError::InternalError(format!("{error}\n{tail}"))
                });
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                stderr_task.abort();
                let tail = stderr_tail
                    .lock()
                    .unwrap()
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(DomainError::InternalError(if tail.is_empty() {
                    "Timed out waiting for server plugin host to start".to_string()
                } else {
                    format!("Timed out waiting for server plugin host to start\n{tail}")
                }));
            }
        };

        // Keep draining stdout so plugins writing to stdout later cannot fill the pipe buffer.
        let stdout_task = tokio::spawn(async move {
            while let Ok(Some(line)) = stdout_lines.next_line().await {
                tracing::debug!(target: "server_plugins", "stdout: {line}");
            }
        });

        let base_url =
            Url::parse(&format!("http://{}:{}", ready.host, ready.port)).map_err(|error| {
                DomainError::InternalError(format!(
                    "Invalid local server plugin host address: {error}"
                ))
            })?;

        Ok((
            ManagedChild {
                child,
                stdin,
                stdout_task,
                stderr_task,
                stderr_tail,
            },
            base_url,
            secret,
            ready,
        ))
    }

    async fn probe_remote_host(&self, state: &mut LifecycleState, base_url: &Url) {
        let probe_url = match join_base_and_path(base_url, INTERNAL_STATUS_PATH) {
            Ok(url) => url,
            Err(error) => {
                state.state = ServerPluginRuntimeStateDto::Error;
                state.error = Some(error.to_string());
                return;
            }
        };

        let client = match self
            .http_clients
            .user_endpoint_client(HttpClientProfile::CorsProxy, probe_url.as_str())
        {
            Ok(client) => client,
            Err(error) => {
                state.state = ServerPluginRuntimeStateDto::Error;
                state.error = Some(error.to_string());
                return;
            }
        };

        let response =
            match tokio::time::timeout(REMOTE_PROBE_TIMEOUT, client.get(probe_url).send()).await {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => {
                    state.state = ServerPluginRuntimeStateDto::Error;
                    state.error = Some(upstream::request_failure(error).to_string());
                    return;
                }
                Err(_) => {
                    state.state = ServerPluginRuntimeStateDto::Error;
                    state.error =
                        Some("Timed out connecting to remote server plugin host".to_string());
                    return;
                }
            };

        if response.status() == StatusCode::OK {
            if let Ok(payload) = response.json::<RemoteHostStatusPayload>().await
                && payload.ok
            {
                state.state = ServerPluginRuntimeStateDto::RemoteReady;
                state.node_version = payload.node_version;
                state.plugins = payload.plugins;
                state.load_errors = payload.errors;
                state.error = None;
                return;
            }
            state.state = ServerPluginRuntimeStateDto::RemoteReady;
            state.error = None;
            return;
        }

        // A full SillyTavern server does not expose /__tt_plugin_host__/status and returns 404.
        if response.status() == StatusCode::NOT_FOUND {
            state.state = ServerPluginRuntimeStateDto::RemoteReady;
            state.error = None;
            return;
        }

        state.state = ServerPluginRuntimeStateDto::Error;
        state.error = Some(format!(
            "Remote server plugin host responded with HTTP {}",
            response.status().as_u16()
        ));
    }

    async fn check_local_child_health(&self, state: &mut LifecycleState) {
        let Some(managed) = state.child.as_mut() else {
            return;
        };
        if let Ok(Some(exit_status)) = managed.child.try_wait() {
            let tail = managed.stderr_summary();
            let message = if tail.is_empty() {
                format!("Server plugin host exited unexpectedly ({exit_status})")
            } else {
                format!("Server plugin host exited unexpectedly ({exit_status})\n{tail}")
            };
            state.state = ServerPluginRuntimeStateDto::Error;
            state.error = Some(message.clone());
            state.child = None;
            *self.target.write().await = ActiveTarget::Error(message);
        }
    }

    fn status_snapshot(&self, state: &LifecycleState) -> ServerPluginStatusDto {
        let mode = match state.settings.mode {
            ServerPluginHostMode::Local => "local",
            ServerPluginHostMode::Remote => "remote",
        };
        ServerPluginStatusDto {
            enabled: state.settings.enabled,
            supports_local_runtime: self.supports_local_runtime,
            mode: mode.to_string(),
            state: state.state,
            plugins_dir: self.plugins_dir.display().to_string(),
            node_version: state.node_version.clone(),
            endpoint: state.endpoint.clone(),
            error: state.error.clone(),
            plugins: state.plugins.clone(),
            load_errors: state.load_errors.clone(),
        }
    }
}

#[async_trait]
impl ServerPluginRuntime for HttpServerPluginRuntime {
    fn supports_local_runtime(&self) -> bool {
        self.supports_local_runtime
    }

    async fn apply_settings(&self, settings: ServerPluginsSettings) -> Result<(), DomainError> {
        let mut state = self.lifecycle.lock().await;
        self.apply_settings_locked(&mut state, settings).await
    }

    async fn reload(&self) -> Result<ServerPluginStatusDto, DomainError> {
        let mut state = self.lifecycle.lock().await;
        let current = state.settings.clone();
        self.apply_settings_locked(&mut state, current).await?;
        Ok(self.status_snapshot(&state))
    }

    async fn status(&self) -> ServerPluginStatusDto {
        let mut state = self.lifecycle.lock().await;
        self.check_local_child_health(&mut state).await;
        self.status_snapshot(&state)
    }

    async fn forward(
        &self,
        request: ServerPluginRequest,
    ) -> Result<Option<ServerPluginResponse>, DomainError> {
        let target = self.target.read().await.clone();
        let (base_url, secret, is_local) = match target {
            ActiveTarget::Disabled => return Ok(None),
            ActiveTarget::Error(message) => return Err(DomainError::InternalError(message)),
            ActiveTarget::Local { base_url, secret } => (base_url, Some(secret), true),
            ActiveTarget::Remote { base_url } => (base_url, None, false),
        };

        let method = Method::from_bytes(request.method.as_bytes()).map_err(|_| {
            DomainError::InvalidData(format!("Invalid server plugin method: {}", request.method))
        })?;
        let target_url = join_base_and_path(&base_url, &request.path_and_query)?;
        let mut headers = build_header_map(request.headers, "server plugin")?;

        // Strip hop-by-hop and internal headers from caller requests.
        for forbidden in [
            HOST,
            CONNECTION,
            CONTENT_LENGTH,
            TRANSFER_ENCODING,
            TE,
            TRAILER,
            UPGRADE,
        ] {
            headers.remove(forbidden);
        }
        headers.remove(SECRET_HEADER);

        if let Some(secret) = secret {
            headers.insert(
                SECRET_HEADER,
                HeaderValue::from_str(&secret).map_err(|error| {
                    DomainError::InternalError(format!("Invalid plugin secret header: {error}"))
                })?,
            );
        }

        let body = Bytes::from(request.body);
        if body.is_empty() && matches!(method, Method::POST | Method::PUT | Method::PATCH) {
            headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        }
        if method != Method::HEAD
            && !headers.contains_key(ACCEPT_ENCODING)
            && !headers.contains_key(RANGE)
        {
            headers.insert(
                ACCEPT_ENCODING,
                HeaderValue::from_static(ACCEPTED_ENCODINGS),
            );
        }

        let client = if is_local {
            self.http_clients
                .client(HttpClientProfile::ServerPluginLocal)?
        } else {
            self.http_clients
                .user_endpoint_client(HttpClientProfile::CorsProxy, target_url.as_str())?
        };

        let response = match client
            .request(method.clone(), target_url)
            .headers(headers)
            .body(body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                if is_local {
                    let mut state = self.lifecycle.lock().await;
                    self.check_local_child_health(&mut state).await;
                    if let Some(exit_error) = state.error.clone() {
                        return Err(DomainError::InternalError(exit_error));
                    }
                }
                return Err(upstream::request_failure(error).into());
            }
        };

        let passthrough = prepare_response_stream(&method, response);
        Ok(Some(ServerPluginResponse {
            status: passthrough.status,
            headers: passthrough.headers,
            body: passthrough.body,
        }))
    }

    async fn shutdown(&self) {
        let mut state = self.lifecycle.lock().await;
        if let Some(child) = state.child.take() {
            child.stop().await;
        }
        state.state = ServerPluginRuntimeStateDto::Disabled;
        *self.target.write().await = ActiveTarget::Disabled;
    }
}

fn compute_node_cwd(data_root: &Path) -> PathBuf {
    if data_root.file_name() == Some(OsStr::new("data"))
        && let Some(parent) = data_root.parent()
    {
        return parent.to_path_buf();
    }
    data_root.to_path_buf()
}

fn join_base_and_path(base: &Url, path_and_query: &str) -> Result<Url, DomainError> {
    if !path_and_query.starts_with('/') || path_and_query.starts_with("//") {
        return Err(DomainError::InvalidData(format!(
            "Invalid server plugin path: {path_and_query}"
        )));
    }
    let joined = format!("{}{}", base.as_str().trim_end_matches('/'), path_and_query);
    let target = Url::parse(&joined).map_err(|error| {
        DomainError::InvalidData(format!("Invalid server plugin target URL: {error}"))
    })?;
    if target.origin() != base.origin() {
        return Err(DomainError::InvalidData(
            "Server plugin request escaped host origin".to_string(),
        ));
    }
    Ok(target)
}

async fn ensure_host_script(path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
    if bytes.is_empty() {
        return Err(DomainError::InternalError(
            "Bundled server-plugin-host.mjs resource is missing".to_string(),
        ));
    }
    if let Ok(existing) = tokio::fs::read(path).await
        && existing == bytes
    {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create runtime directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    let temp = path.with_file_name(format!(
        ".server-plugin-host-{}.tmp",
        Uuid::new_v4().simple()
    ));
    tokio::fs::write(&temp, bytes).await.map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to stage server plugin host script {}: {error}",
            temp.display()
        ))
    })?;
    tokio::fs::rename(&temp, path).await.map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        DomainError::InternalError(format!(
            "Failed to publish server plugin host script {}: {error}",
            path.display()
        ))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tt_ports::byte_reader::ByteReader;

    fn repo_host_script_bytes() -> Vec<u8> {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let script = manifest_dir.join("../../../default/server-plugins/server-plugin-host.mjs");
        std::fs::read(&script).expect("read default/server-plugins/server-plugin-host.mjs")
    }

    async fn read_all(body: &mut Box<dyn ByteReader>) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = body.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    }

    #[test]
    fn computes_node_cwd_and_rejects_origin_escape() {
        assert_eq!(
            compute_node_cwd(Path::new("/app/data")),
            PathBuf::from("/app")
        );
        assert_eq!(
            compute_node_cwd(Path::new("/custom-root")),
            PathBuf::from("/custom-root")
        );

        let base = Url::parse("http://127.0.0.1:8123").unwrap();
        assert_eq!(
            join_base_and_path(&base, "/api/plugins/demo/health?x=1")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8123/api/plugins/demo/health?x=1"
        );
        assert!(join_base_and_path(&base, "//evil.example/api/plugins/demo").is_err());
    }

    #[tokio::test]
    async fn local_host_spawns_forwards_enforces_secret_and_shuts_down() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_root = temp.path().join("data");
        let plugin_dir = data_root.join("plugins").join("echo-plugin");
        tokio::fs::create_dir_all(&plugin_dir).await.unwrap();
        tokio::fs::write(
            plugin_dir.join("package.json"),
            r#"{"name":"echo-plugin","type":"module","main":"index.js"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            plugin_dir.join("index.js"),
            r#"
export const info = { id: 'echo-plugin', name: 'Echo Plugin', description: 'Test' };
export async function init(router) {
    router.get('/hello/:name', (req, res) => {
        res.json({
            name: req.params.name,
            q: req.query.q ?? null,
            admin: !!req.user?.profile?.admin,
            hasCharsDir: typeof req.user?.directories?.characters === 'string',
        });
    });
    router.post('/proxy/*', (req, res) => {
        res.status(201).set('X-Echo', 'ok').json({
            wildcard: req.params[0],
            body: req.body,
        });
    });
}
"#,
        )
        .await
        .unwrap();

        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let runtime = HttpServerPluginRuntime::new(
            Arc::clone(&pool),
            true,
            data_root.clone(),
            temp.path().join("runtime").join("server-plugin-host.mjs"),
            repo_host_script_bytes(),
        );

        // Disabled returns None.
        let disabled = runtime
            .forward(ServerPluginRequest {
                path_and_query: "/api/plugins/echo-plugin/hello/world".to_string(),
                method: "GET".to_string(),
                headers: Vec::new(),
                body: Vec::new(),
            })
            .await
            .unwrap();
        assert!(disabled.is_none());

        runtime
            .apply_settings(ServerPluginsSettings {
                enabled: true,
                mode: ServerPluginHostMode::Local,
                node_path: String::new(),
                remote_url: String::new(),
            })
            .await
            .expect("start local host");

        let status = runtime.status().await;
        assert_eq!(status.state, ServerPluginRuntimeStateDto::Running);
        assert_eq!(status.plugins.len(), 1);
        assert_eq!(status.plugins[0].id, "echo-plugin");
        let endpoint = status.endpoint.clone().expect("local endpoint");

        // Direct call without secret must be rejected with 403.
        let direct = pool
            .client(HttpClientProfile::ServerPluginLocal)
            .unwrap()
            .get(format!("{endpoint}/api/plugins/echo-plugin/hello/intruder"))
            .send()
            .await
            .unwrap();
        assert_eq!(direct.status(), StatusCode::FORBIDDEN);

        // Forwarded GET with params + query + req.user.
        let get_resp = runtime
            .forward(ServerPluginRequest {
                path_and_query: "/api/plugins/echo-plugin/hello/alice?q=42".to_string(),
                method: "GET".to_string(),
                headers: Vec::new(),
                body: Vec::new(),
            })
            .await
            .unwrap()
            .expect("active response");
        assert_eq!(get_resp.status, 200);
        let get_json: serde_json::Value =
            serde_json::from_slice(&read_all(&mut get_resp.body.unwrap()).await).unwrap();
        assert_eq!(get_json["name"], "alice");
        assert_eq!(get_json["q"], "42");
        assert_eq!(get_json["admin"], true);
        assert_eq!(get_json["hasCharsDir"], true);

        // Forwarded POST with Express-4 wildcard + JSON body.
        let post_resp = runtime
            .forward(ServerPluginRequest {
                path_and_query: "/api/plugins/echo-plugin/proxy/a/b/c".to_string(),
                method: "POST".to_string(),
                headers: vec![("content-type".to_string(), b"application/json".to_vec())],
                body: br#"{"ping":true}"#.to_vec(),
            })
            .await
            .unwrap()
            .expect("active response");
        assert_eq!(post_resp.status, 201);
        assert!(
            post_resp
                .headers
                .contains(&("x-echo".to_string(), b"ok".to_vec()))
        );
        let post_json: serde_json::Value =
            serde_json::from_slice(&read_all(&mut post_resp.body.unwrap()).await).unwrap();
        assert_eq!(post_json["wildcard"], "a/b/c");
        assert_eq!(post_json["body"]["ping"], true);

        runtime.shutdown().await;
        assert_eq!(
            runtime.status().await.state,
            ServerPluginRuntimeStateDto::Disabled
        );
    }
}
