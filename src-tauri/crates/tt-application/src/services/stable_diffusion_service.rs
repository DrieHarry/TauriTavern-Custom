use std::sync::Arc;

use serde_json::Value;
use url::Url;

use crate::dto::stable_diffusion_dto::{SdRouteResponseDto, SdRouteResponseKindDto};
use crate::errors::ApplicationError;
use crate::services::request_cancellation::CancellationRegistry;
use tt_domain::models::endpoint_url::parse_user_http_endpoint;
use tt_domain::models::secret::SecretKeys;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::stable_diffusion_repository::{
    SdRouteCredentials, SdRouteRequest, SdRouteResponseKind, StableDiffusionRepository,
};
use tt_ports::user_endpoint_access::UserEndpointAuthorizer;

const COMFY_WORKFLOW_ROUTES: [&str; 5] = [
    "comfy/workflows",
    "comfy/workflow",
    "comfy/save-workflow",
    "comfy/delete-workflow",
    "comfy/rename-workflow",
];

pub struct StableDiffusionService {
    repository: Arc<dyn StableDiffusionRepository>,
    secret_repository: Arc<dyn SecretRepository>,
    active_requests: CancellationRegistry,
}

impl StableDiffusionService {
    pub fn new(
        repository: Arc<dyn StableDiffusionRepository>,
        secret_repository: Arc<dyn SecretRepository>,
    ) -> Self {
        Self {
            repository,
            secret_repository,
            active_requests: CancellationRegistry::default(),
        }
    }

    pub fn resolve_user_endpoint(
        &self,
        path: &str,
        body: &Value,
    ) -> Result<Option<Url>, ApplicationError> {
        let path = normalize_path(path);
        if is_workers_ai_route(&path) || COMFY_WORKFLOW_ROUTES.contains(&path.as_str()) {
            return Ok(None);
        }
        let Some(url) = body
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            return Ok(None);
        };
        if is_openai_compat_route(&path) {
            return parse_user_http_endpoint(url)
                .map(Some)
                .map_err(ApplicationError::from);
        }
        Url::parse(url).map(Some).map_err(|error| {
            ApplicationError::ValidationError(format!("Invalid server URL {url:?}: {error}"))
        })
    }

    pub async fn handle_request(
        &self,
        request_id: &str,
        path: String,
        body: Value,
        authorizer: &dyn UserEndpointAuthorizer,
    ) -> Result<SdRouteResponseDto, ApplicationError> {
        let path = normalize_path(&path);
        let credentials = if is_workers_ai_route(&path) {
            let Some(api_key) = self
                .secret_repository
                .read_secret(SecretKeys::WORKERS_AI, None)
                .await?
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
            else {
                return Ok(text_response(
                    400,
                    "Cloudflare Workers AI API key is required",
                ));
            };
            SdRouteCredentials::WorkersAi { api_key }
        } else if is_openai_compat_route(&path) {
            let api_key = self
                .secret_repository
                .read_secret(SecretKeys::OPENAI_COMPAT_IMAGE, None)
                .await?
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            SdRouteCredentials::OpenAiCompat { api_key }
        } else {
            SdRouteCredentials::None
        };

        let request = self.active_requests.register(request_id)?;
        let result = self
            .repository
            .handle(
                SdRouteRequest {
                    path,
                    body,
                    credentials,
                },
                authorizer,
                request.receiver(),
            )
            .await;
        drop(request);

        let response = result.map_err(ApplicationError::from)?;

        Ok(SdRouteResponseDto {
            status: response.status,
            kind: match response.kind {
                SdRouteResponseKind::Json => SdRouteResponseKindDto::Json,
                SdRouteResponseKind::Text => SdRouteResponseKindDto::Text,
                SdRouteResponseKind::Empty => SdRouteResponseKindDto::Empty,
            },
            body: response.body,
        })
    }

    pub fn cancel_request(&self, request_id: &str) -> bool {
        self.active_requests.cancel(request_id)
    }
}

fn normalize_path(path: &str) -> String {
    path.trim().trim_matches('/').to_ascii_lowercase()
}

fn is_workers_ai_route(path: &str) -> bool {
    matches!(path, "workersai/models" | "workersai/generate")
}

fn is_openai_compat_route(path: &str) -> bool {
    matches!(path, "openai-compat/models" | "openai-compat/generate")
}

fn text_response(status: u16, message: impl Into<String>) -> SdRouteResponseDto {
    SdRouteResponseDto {
        status,
        kind: SdRouteResponseKindDto::Text,
        body: Value::String(message.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use serde_json::json;
    use tokio::sync::watch;
    use url::Url;

    use super::StableDiffusionService;
    use tt_domain::errors::DomainError;
    use tt_domain::models::secret::{SecretKeys, Secrets};
    use tt_ports::repositories::secret_repository::SecretRepository;
    use tt_ports::repositories::stable_diffusion_repository::{
        SdRouteCredentials, SdRouteRequest, SdRouteResponse, SdRouteResponseKind,
        StableDiffusionRepository,
    };
    use tt_ports::user_endpoint_access::UserEndpointAuthorizer;

    struct FakeSecretRepo {
        values: HashMap<String, String>,
    }

    #[async_trait]
    impl SecretRepository for FakeSecretRepo {
        async fn load(&self) -> Result<Secrets, DomainError> {
            Ok(Secrets::new())
        }
        async fn save(&self, _secrets: &Secrets) -> Result<(), DomainError> {
            Ok(())
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            Ok(())
        }
        async fn write_secret(
            &self,
            _key: &str,
            _value: &str,
            _label: &str,
        ) -> Result<String, DomainError> {
            Ok(String::new())
        }
        async fn read_secret(
            &self,
            key: &str,
            _id: Option<&str>,
        ) -> Result<Option<String>, DomainError> {
            Ok(self.values.get(key).cloned())
        }
        async fn delete_secret(&self, _key: &str, _id: Option<&str>) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rotate_secret(&self, _key: &str, _id: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rename_secret(
            &self,
            _key: &str,
            _id: &str,
            _label: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct CaptureSdRepo {
        last_credentials: Mutex<Option<SdRouteCredentials>>,
    }

    #[async_trait]
    impl StableDiffusionRepository for CaptureSdRepo {
        async fn handle(
            &self,
            request: SdRouteRequest,
            _authorizer: &dyn UserEndpointAuthorizer,
            _cancel: watch::Receiver<bool>,
        ) -> Result<SdRouteResponse, DomainError> {
            *self.last_credentials.lock().unwrap() = Some(request.credentials);
            Ok(SdRouteResponse {
                status: 200,
                kind: SdRouteResponseKind::Json,
                body: json!({ "ok": true }),
            })
        }
    }

    struct AllowAllAuthorizer;

    #[async_trait]
    impl UserEndpointAuthorizer for AllowAllAuthorizer {
        async fn allow(&self, _url: &Url) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn openai_compat_reads_optional_dedicated_secret_without_requiring_it() {
        let repo = Arc::new(CaptureSdRepo {
            last_credentials: Mutex::default(),
        });
        let keyless_service = StableDiffusionService::new(
            repo.clone(),
            Arc::new(FakeSecretRepo {
                values: HashMap::new(),
            }),
        );
        let response = keyless_service
            .handle_request(
                "req-1",
                "openai-compat/generate".to_string(),
                json!({ "url": "http://127.0.0.1:8000/v1" }),
                &AllowAllAuthorizer,
            )
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            *repo.last_credentials.lock().unwrap(),
            Some(SdRouteCredentials::OpenAiCompat { api_key: None })
        );

        let keyed_service = StableDiffusionService::new(
            repo.clone(),
            Arc::new(FakeSecretRepo {
                values: HashMap::from([(
                    SecretKeys::OPENAI_COMPAT_IMAGE.to_string(),
                    "  sk-test-key  ".to_string(),
                )]),
            }),
        );
        keyed_service
            .handle_request(
                "req-2",
                "openai-compat/models".to_string(),
                json!({ "url": "https://api.example.com/v1" }),
                &AllowAllAuthorizer,
            )
            .await
            .unwrap();
        assert_eq!(
            *repo.last_credentials.lock().unwrap(),
            Some(SdRouteCredentials::OpenAiCompat {
                api_key: Some("sk-test-key".to_string())
            })
        );
    }

    #[test]
    fn openai_compat_endpoint_resolution_rejects_query_fragment_and_userinfo() {
        let repo = Arc::new(CaptureSdRepo {
            last_credentials: Mutex::default(),
        });
        let service = StableDiffusionService::new(
            repo,
            Arc::new(FakeSecretRepo {
                values: HashMap::new(),
            }),
        );

        let parsed = service
            .resolve_user_endpoint(
                "openai-compat/generate",
                &json!({ "url": "https://api.example.com/v1/" }),
            )
            .unwrap()
            .unwrap();
        assert_eq!(parsed.as_str(), "https://api.example.com/v1");

        for bad in [
            "https://user:pass@api.example.com/v1",
            "https://api.example.com/v1?x=1",
            "https://api.example.com/v1#frag",
            "file:///etc/passwd",
        ] {
            assert!(
                service
                    .resolve_user_endpoint("openai-compat/models", &json!({ "url": bad }))
                    .is_err(),
                "{bad}"
            );
        }
    }
}
