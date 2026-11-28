use async_trait::async_trait;
use tt_contracts::server_plugins::ServerPluginStatusDto;
use tt_domain::errors::DomainError;
use tt_domain::models::settings::ServerPluginsSettings;

use crate::byte_reader::ByteReader;

pub type ServerPluginHeaders = Vec<(String, Vec<u8>)>;

pub struct ServerPluginRequest {
    /// Path and optional query string starting with `/api/plugins/`.
    pub path_and_query: String,
    pub method: String,
    pub headers: ServerPluginHeaders,
    pub body: Vec<u8>,
}

pub struct ServerPluginResponse {
    pub status: u16,
    pub headers: ServerPluginHeaders,
    pub body: Option<Box<dyn ByteReader>>,
}

#[async_trait]
pub trait ServerPluginRuntime: Send + Sync {
    fn supports_local_runtime(&self) -> bool;

    async fn apply_settings(&self, settings: ServerPluginsSettings) -> Result<(), DomainError>;

    async fn reload(&self) -> Result<ServerPluginStatusDto, DomainError>;

    async fn status(&self) -> ServerPluginStatusDto;

    /// Returns `Ok(None)` when server plugins are disabled.
    async fn forward(
        &self,
        request: ServerPluginRequest,
    ) -> Result<Option<ServerPluginResponse>, DomainError>;

    async fn shutdown(&self);
}
