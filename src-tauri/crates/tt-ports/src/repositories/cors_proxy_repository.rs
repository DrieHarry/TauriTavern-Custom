use async_trait::async_trait;
use url::Url;

use tt_domain::errors::DomainError;

use crate::byte_reader::ByteReader;

/// Header names with their raw values, in order.
pub type Headers = Vec<(String, Vec<u8>)>;

pub struct CorsProxyRequest {
    pub url: Url,
    pub method: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

pub struct CorsProxyResponse {
    pub status: u16,
    pub headers: Headers,
    /// `None` when HTTP gives the response no content.
    pub body: Option<Box<dyn ByteReader>>,
}

/// Asked before the initial request and before following each redirect hop.
#[async_trait]
pub trait CorsProxyTargets: Send + Sync {
    async fn allow(&self, url: &Url) -> Result<(), DomainError>;
}

#[async_trait]
pub trait CorsProxyRepository: Send + Sync {
    async fn send(
        &self,
        request: CorsProxyRequest,
        targets: &dyn CorsProxyTargets,
    ) -> Result<CorsProxyResponse, DomainError>;
}
