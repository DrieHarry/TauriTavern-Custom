use std::sync::Arc;

use percent_encoding::percent_decode_str;
use tt_contracts::client_asset_paths::SERVER_PLUGINS_ROUTE_PREFIX;
use tt_contracts::server_plugins::ServerPluginStatusDto;
use tt_domain::models::settings::{ServerPluginHostMode, ServerPluginsSettings};
use tt_ports::server_plugins::{ServerPluginRequest, ServerPluginResponse, ServerPluginRuntime};

use crate::dto::server_plugin_dto::ServerPluginRequestDto;
use crate::errors::ApplicationError;

const HOST_CSRF_HEADER: &str = "x-csrf-token";
const PLUGIN_SECRET_HEADER: &str = "x-tauritavern-plugin-secret";

pub struct ServerPluginService {
    runtime: Arc<dyn ServerPluginRuntime>,
}

impl ServerPluginService {
    pub fn new(runtime: Arc<dyn ServerPluginRuntime>) -> Self {
        Self { runtime }
    }

    pub fn supports_local_runtime(&self) -> bool {
        self.runtime.supports_local_runtime()
    }

    pub fn validate_settings(
        &self,
        settings: &ServerPluginsSettings,
    ) -> Result<ServerPluginsSettings, ApplicationError> {
        let normalized = settings.normalized();
        if !normalized.enabled {
            return Ok(normalized);
        }

        match normalized.mode {
            ServerPluginHostMode::Local => {
                if !self.runtime.supports_local_runtime() {
                    return Err(ApplicationError::ValidationError(
                        "Local Node.js server plugins are only available on desktop. Switch to Remote mode to connect to an external plugin host."
                            .to_string(),
                    ));
                }
            }
            ServerPluginHostMode::Remote => {
                let _ = normalized
                    .remote_base_url()
                    .map_err(|error| ApplicationError::ValidationError(error.to_string()))?;
            }
        }

        Ok(normalized)
    }

    pub async fn apply_settings(
        &self,
        settings: ServerPluginsSettings,
    ) -> Result<(), ApplicationError> {
        let normalized = self.validate_settings(&settings)?;
        Ok(self.runtime.apply_settings(normalized).await?)
    }

    pub async fn reload(&self) -> Result<ServerPluginStatusDto, ApplicationError> {
        Ok(self.runtime.reload().await?)
    }

    pub async fn status(&self) -> ServerPluginStatusDto {
        self.runtime.status().await
    }

    pub fn prepare_request(
        &self,
        dto: ServerPluginRequestDto,
    ) -> Result<ServerPluginRequest, ApplicationError> {
        prepare_request(dto)
    }

    pub async fn forward(
        &self,
        request: ServerPluginRequest,
    ) -> Result<Option<ServerPluginResponse>, ApplicationError> {
        Ok(self.runtime.forward(request).await?)
    }

    pub async fn shutdown(&self) {
        self.runtime.shutdown().await;
    }
}

fn prepare_request(dto: ServerPluginRequestDto) -> Result<ServerPluginRequest, ApplicationError> {
    let raw = dto.path_and_query.trim();
    if raw.is_empty()
        || !raw.starts_with(SERVER_PLUGINS_ROUTE_PREFIX)
        || raw.chars().any(|ch| ch.is_control())
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid server plugin path: {raw}"
        )));
    }

    let path = raw.split_once('?').map_or(raw, |(path, _)| path);
    let suffix = path
        .strip_prefix(SERVER_PLUGINS_ROUTE_PREFIX)
        .unwrap_or_default();
    let plugin_id_segment = suffix.split('/').next().unwrap_or_default();
    let decoded_plugin_id = percent_decode_str(plugin_id_segment)
        .decode_utf8()
        .map_err(|_| {
            ApplicationError::ValidationError(format!(
                "Invalid server plugin identifier: {plugin_id_segment}"
            ))
        })?;

    if decoded_plugin_id.is_empty()
        || decoded_plugin_id == "."
        || decoded_plugin_id == ".."
        || decoded_plugin_id.contains('/')
        || decoded_plugin_id.contains('\\')
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid server plugin identifier: {plugin_id_segment}"
        )));
    }

    // Reject path traversal segments anywhere in the plugin route path.
    for segment in suffix.split('/') {
        if segment.is_empty() {
            continue;
        }
        let decoded = percent_decode_str(segment).decode_utf8().map_err(|_| {
            ApplicationError::ValidationError(format!(
                "Invalid server plugin path segment: {segment}"
            ))
        })?;
        if decoded == ".." {
            return Err(ApplicationError::ValidationError(
                "Server plugin path must not contain '..' segments".to_string(),
            ));
        }
    }

    let headers = dto
        .headers
        .into_iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case(HOST_CSRF_HEADER)
                && !name.eq_ignore_ascii_case(PLUGIN_SECRET_HEADER)
        })
        .collect();

    Ok(ServerPluginRequest {
        path_and_query: raw.to_string(),
        method: dto.method,
        headers,
        body: dto.body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dto(path: &str) -> ServerPluginRequestDto {
        ServerPluginRequestDto {
            method: "GET".to_string(),
            path_and_query: path.to_string(),
            headers: vec![
                ("x-csrf-token".to_string(), b"dummy".to_vec()),
                ("x-tauritavern-plugin-secret".to_string(), b"spoof".to_vec()),
                ("accept".to_string(), b"application/json".to_vec()),
            ],
            body: Vec::new(),
        }
    }

    #[test]
    fn prepared_request_keeps_query_and_strips_internal_headers() {
        let req =
            prepare_request(dto("/api/plugins/cl-helper/avatar-thumb/foo.png?s=256")).unwrap();
        assert_eq!(
            req.path_and_query,
            "/api/plugins/cl-helper/avatar-thumb/foo.png?s=256"
        );
        assert_eq!(
            req.headers,
            vec![("accept".to_string(), b"application/json".to_vec())]
        );

        for invalid in [
            "/api/ping",
            "/api/plugins/",
            "/api/plugins/../secret",
            "/api/plugins/cl-helper/../../etc/passwd",
            "/api/plugins/cl-helper/%2e%2e/secret",
            "/api/plugins/a%2fb/health",
        ] {
            assert!(prepare_request(dto(invalid)).is_err(), "{invalid}");
        }
    }
}
