use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::http::StatusCode;
use tauri::{Manager, ResourceId, State, WebviewWindow};

use super::access_consent::{ConsentCopy, ask, localized};
use super::byte_reader_commands::ByteResource;
use super::chunk_body::{
    chunk_bytes_from_request, decode_byte_string_headers, decode_json_header,
    encode_byte_string_headers,
};
use super::helpers::{log_command, map_command_error};
use super::user_endpoint_access::allow_user_endpoint;
use crate::app::AppState;
use crate::presentation::errors::CommandError;
use tt_application::dto::server_plugin_dto::ServerPluginRequestDto;
use tt_application::dto::settings_dto::ServerPluginsSettingsDto;
use tt_contracts::server_plugins::ServerPluginStatusDto;
use tt_domain::models::settings::{ServerPluginHostMode, ServerPluginsSettings};

const REQUEST_HEADER: &str = "server-plugin-request";
const READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestMetadata {
    method: String,
    path_and_query: String,
    headers: Vec<(String, String)>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPluginResponseDto {
    handled: bool,
    status: u16,
    status_text: &'static str,
    headers: Vec<(String, String)>,
    rid: Option<ResourceId>,
}

#[tauri::command]
pub async fn send_server_plugin_request(
    request: tauri::ipc::Request<'_>,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ServerPluginResponseDto, CommandError> {
    log_command("send_server_plugin_request");

    let metadata: RequestMetadata = decode_json_header(&request, REQUEST_HEADER)?;
    let headers = decode_byte_string_headers(metadata.headers)?;

    let dto = ServerPluginRequestDto {
        method: metadata.method,
        path_and_query: metadata.path_and_query,
        headers,
        body: chunk_bytes_from_request(&request)?.into_owned(),
    };

    let service = &app_state.services.server_plugin_service;
    let prepared = service
        .prepare_request(dto)
        .map_err(map_command_error("Server plugin request is invalid"))?;
    let response = service
        .forward(prepared)
        .await
        .map_err(map_command_error("Server plugin request failed"))?;

    let Some(response) = response else {
        return Ok(ServerPluginResponseDto {
            handled: false,
            status: 404,
            status_text: "Not Found",
            headers: Vec::new(),
            rid: None,
        });
    };

    Ok(ServerPluginResponseDto {
        handled: true,
        status: response.status,
        status_text: StatusCode::from_u16(response.status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .unwrap_or_default(),
        headers: encode_byte_string_headers(response.headers),
        rid: response.body.map(|body| {
            window
                .resources_table()
                .add(ByteResource::new(body, READ_CHUNK_BYTES))
        }),
    })
}

#[tauri::command]
pub async fn get_server_plugin_status(
    app_state: State<'_, Arc<AppState>>,
) -> Result<ServerPluginStatusDto, CommandError> {
    log_command("get_server_plugin_status");
    Ok(app_state.services.server_plugin_service.status().await)
}

#[tauri::command]
pub async fn set_server_plugins(
    settings: ServerPluginsSettingsDto,
    locale: String,
    app_state: State<'_, Arc<AppState>>,
    window: WebviewWindow,
) -> Result<ServerPluginStatusDto, CommandError> {
    log_command("set_server_plugins");

    let next = ServerPluginsSettings::from(settings);
    let plugin_service = &app_state.services.server_plugin_service;
    let normalized = plugin_service
        .validate_settings(&next)
        .map_err(map_command_error("Invalid server plugin settings"))?;

    if normalized.enabled {
        match normalized.mode {
            ServerPluginHostMode::Local => {
                let status = plugin_service.status().await;
                let subject = if normalized.node_path.is_empty() {
                    status.plugins_dir
                } else {
                    format!("{}\nNode: {}", status.plugins_dir, normalized.node_path)
                };
                ensure_local_server_plugins_consent(&window, &locale, &subject).await?;
            }
            ServerPluginHostMode::Remote => {
                if let Some(remote_url) = normalized
                    .remote_base_url()
                    .map_err(map_command_error("Invalid server plugin host URL"))?
                {
                    allow_user_endpoint(
                        &remote_url,
                        &locale,
                        &window,
                        &app_state.services.user_endpoint_access_service,
                    )
                    .await
                    .map_err(map_command_error("Failed to authorize server plugin host"))?;
                }
            }
        }
    }

    plugin_service
        .apply_settings(normalized.clone())
        .await
        .map_err(map_command_error("Failed to apply server plugin settings"))?;

    app_state
        .services
        .settings_service
        .set_server_plugins(normalized)
        .await
        .map_err(map_command_error("Failed to save server plugin settings"))?;

    Ok(plugin_service.status().await)
}

#[tauri::command]
pub async fn reload_server_plugins(
    app_state: State<'_, Arc<AppState>>,
) -> Result<ServerPluginStatusDto, CommandError> {
    log_command("reload_server_plugins");
    app_state
        .services
        .server_plugin_service
        .reload()
        .await
        .map_err(map_command_error("Failed to reload server plugins"))
}

async fn ensure_local_server_plugins_consent(
    window: &WebviewWindow,
    locale: &str,
    subject: &str,
) -> Result<(), CommandError> {
    let copy = localized(locale, &ZH_HANS, &ZH_HANT, &EN);
    if ask(window, Some(subject), copy).await? {
        Ok(())
    } else {
        Err(CommandError::Cancelled(
            "Server plugins activation cancelled by user".to_string(),
        ))
    }
}

static ZH_HANS: ConsentCopy = ConsentCopy {
    title: "允许运行本地服务器插件？",
    subject_label: "插件目录：",
    warning: "第三方扩展也可能发起此更改。启用后，TauriTavern 将通过本地 Node.js 运行插件目录中的 SillyTavern 服务器插件。服务器插件拥有与本机 Node.js 进程相同的权限，可访问你的数据目录与网络。仅在你信任所有已安装的插件时继续。",
    http_warning: None,
    confirm: "启用服务器插件",
    cancel: "取消",
};

static ZH_HANT: ConsentCopy = ConsentCopy {
    title: "允許執行本機伺服器外掛程式？",
    subject_label: "外掛程式目錄：",
    warning: "第三方擴充功能也可能發起此變更。啟用後，TauriTavern 將透過本機 Node.js 執行外掛程式目錄中的 SillyTavern 伺服器外掛程式。伺服器外掛程式擁有與本機 Node.js 程序相同的權限，可存取你的資料目錄與網路。僅在你信任所有已安裝的外掛程式時繼續。",
    http_warning: None,
    confirm: "啟用伺服器外掛程式",
    cancel: "取消",
};

static EN: ConsentCopy = ConsentCopy {
    title: "Enable local server plugins?",
    subject_label: "Plugins folder:",
    warning: "A third-party extension can also request this change. When enabled, TauriTavern runs SillyTavern server plugins from this folder using local Node.js. Server plugins run with full Node.js access to your data directory and network. Continue only if you trust every plugin installed in this folder.",
    http_warning: None,
    confirm: "Enable Server Plugins",
    cancel: "Cancel",
};
