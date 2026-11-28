use async_trait::async_trait;
use url::Url;

use tt_domain::errors::DomainError;

pub trait UserEndpointGrantRuntime: Send + Sync {
    /// `origins` are written by `endpoint_url::http_origin`.
    fn allow_user_endpoints(&self, origins: &[String]);
}

/// Authorizes an outbound user-endpoint URL on demand (for example, when a
/// provider response points to a remote asset on another origin).
#[async_trait]
pub trait UserEndpointAuthorizer: Send + Sync {
    async fn allow(&self, url: &Url) -> Result<(), DomainError>;
}
