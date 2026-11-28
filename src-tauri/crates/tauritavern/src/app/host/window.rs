//! Main-window creation and native window policy.
//!
//! Keep browser-runtime behavior here: resource interception, popup/external-link
//! routing, window-state restore, platform WebView tuning, and Windows tray
//! integration. Feature behavior belongs in frontend/routes/commands, not in
//! native window setup.

use std::sync::Arc;

use crate::presentation::web_resources::tauri_resource_adapter::handle_tauri_web_resource_request;
#[cfg(desktop)]
use tauri::Manager;
#[cfg(desktop)]
use tauri_plugin_opener::OpenerExt;
use tt_application::services::host_resource_service::HostResourceService;
use tt_application::services::server_plugin_service::ServerPluginService;

const SAME_ORIGIN_WINDOW_BRIDGE_SCRIPT: &str =
    include_str!("../../../../../../src/tauri/main/compat/same-origin-window-bridge.js");

#[cfg(desktop)]
const CHILD_WINDOW_DEFAULT_WIDTH: f64 = 1280.0;
#[cfg(desktop)]
const CHILD_WINDOW_DEFAULT_HEIGHT: f64 = 800.0;

pub(crate) fn same_app_origin(app_url: &url::Url, target: &url::Url) -> bool {
    let Some(app_host) = app_url.host_str() else {
        return false;
    };
    let Some(target_host) = target.host_str() else {
        return false;
    };

    app_url.scheme() == target.scheme()
        && app_host == target_host
        && app_url.port_or_known_default() == target.port_or_known_default()
}

#[cfg(any(desktop, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewWindowAction {
    InAppSameOrigin,
    InAppPopup,
    ExternalBrowser,
    AllowDefault,
}

#[cfg(any(desktop, test))]
fn classify_new_window(
    url: &url::Url,
    app_url: Option<&url::Url>,
    has_popup_features: bool,
) -> NewWindowAction {
    let is_about_blank = url.scheme() == "about" && url.path() == "blank";
    let is_same_origin = app_url.is_some_and(|origin| same_app_origin(origin, url));
    if is_same_origin || is_about_blank {
        return NewWindowAction::InAppSameOrigin;
    }

    if has_popup_features {
        return NewWindowAction::InAppPopup;
    }

    if matches!(url.scheme(), "http" | "https" | "mailto" | "tel") {
        return NewWindowAction::ExternalBrowser;
    }

    NewWindowAction::AllowDefault
}

#[cfg(desktop)]
fn attach_desktop_new_window_handler<'a>(
    builder: tauri::webview::WebviewWindowBuilder<'a, tauri::Wry, tauri::AppHandle>,
    app_handle: tauri::AppHandle,
    host_resource_service: Arc<HostResourceService>,
    server_plugin_service: Arc<ServerPluginService>,
) -> tauri::webview::WebviewWindowBuilder<'a, tauri::Wry, tauri::AppHandle> {
    // `window.open()` semantics belong to the host/runtime boundary. Keep
    // same-origin extension windows and OAuth-style popups in-app to preserve
    // opener/postMessage/host-resource behavior, and hand ordinary external
    // links to the operating system.
    builder.on_new_window(move |url, features| {
        let app_url = app_handle
            .get_webview_window("main")
            .and_then(|window| window.url().ok());
        let has_popup_features = features.size().is_some() || features.position().is_some();

        match classify_new_window(&url, app_url.as_ref(), has_popup_features) {
            NewWindowAction::InAppSameOrigin => {
                let label = format!("child-{}", uuid::Uuid::new_v4());
                let resource_service = Arc::clone(&host_resource_service);
                let plugin_service = Arc::clone(&server_plugin_service);
                let mut child = tauri::WebviewWindowBuilder::new(
                    &app_handle,
                    label,
                    tauri::WebviewUrl::External("about:blank".parse().expect("valid URL")),
                )
                .title("TauriTavern")
                .disable_drag_drop_handler()
                .initialization_script_for_all_frames(SAME_ORIGIN_WINDOW_BRIDGE_SCRIPT)
                .on_web_resource_request(move |request, response| {
                    handle_tauri_web_resource_request(
                        resource_service.as_ref(),
                        Some(&plugin_service),
                        &request,
                        response,
                    );
                })
                .on_document_title_changed(|window, title| {
                    let title = title.trim();
                    if !title.is_empty() {
                        let _ = window.set_title(title);
                    }
                });

                if features.size().is_none() {
                    child =
                        child.inner_size(CHILD_WINDOW_DEFAULT_WIDTH, CHILD_WINDOW_DEFAULT_HEIGHT);
                }

                child = child.window_features(features);
                child = attach_desktop_new_window_handler(
                    child,
                    app_handle.clone(),
                    Arc::clone(&host_resource_service),
                    Arc::clone(&server_plugin_service),
                );

                match child.build() {
                    Ok(window) => tauri::webview::NewWindowResponse::Create { window },
                    Err(error) => {
                        tracing::warn!("Failed to create same-origin child window: {error}");
                        tauri::webview::NewWindowResponse::Deny
                    }
                }
            }
            NewWindowAction::InAppPopup => {
                // Fresh labels avoid collisions. The popup inherits only the
                // window features needed by Tauri/Wry; extension-specific window
                // behavior should not spread into frontend code.
                let label = format!("popup-{}", uuid::Uuid::new_v4());
                let title = url.host_str().unwrap_or("Authentication");

                let window = tauri::WebviewWindowBuilder::new(
                    &app_handle,
                    label,
                    tauri::WebviewUrl::External("about:blank".parse().expect("valid URL")),
                )
                .window_features(features)
                .title(title)
                .on_document_title_changed(|window, title| {
                    let title = title.trim();
                    if !title.is_empty() {
                        let _ = window.set_title(title);
                    }
                })
                .build();

                match window {
                    Ok(window) => tauri::webview::NewWindowResponse::Create { window },
                    Err(error) => {
                        tracing::warn!("Failed to create popup window: {error}");
                        tauri::webview::NewWindowResponse::Allow
                    }
                }
            }
            NewWindowAction::ExternalBrowser => {
                let _ = app_handle.opener().open_url(url.as_str(), None::<String>);
                tauri::webview::NewWindowResponse::Deny
            }
            NewWindowAction::AllowDefault => tauri::webview::NewWindowResponse::Allow,
        }
    })
}

#[cfg(desktop)]
fn desktop_window_state_flags() -> tauri_plugin_window_state::StateFlags {
    use tauri_plugin_window_state::StateFlags;

    StateFlags::SIZE | StateFlags::POSITION | StateFlags::MAXIMIZED
}

#[cfg(desktop)]
pub(super) fn install_window_state_plugin(
    app_handle: &tauri::AppHandle,
    data_root: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    // Window geometry persistence is desktop shell state. Product/user settings
    // stay in the regular settings model so window policy does not leak into
    // domain logic.
    let flags = desktop_window_state_flags();
    let state_path = data_root.join("_tauritavern").join(".window-state.json");
    std::fs::create_dir_all(
        state_path
            .parent()
            .expect("Window state path must have parent directory"),
    )?;

    app_handle.plugin(
        tauri_plugin_window_state::Builder::new()
            .with_state_flags(flags)
            .with_filename(state_path.to_string_lossy())
            .skip_initial_state("main")
            .build(),
    )?;

    Ok(())
}

pub(super) fn create_main_window(
    app: &mut tauri::App,
    host_resource_service: Arc<HostResourceService>,
    server_plugin_service: Arc<ServerPluginService>,
) -> Result<tauri::webview::WebviewWindow, Box<dyn std::error::Error>> {
    // tauri.conf.json sets `create = false`; the host creates the main window
    // manually so web-resource interception and platform policy are attached
    // before the frontend can load.
    let window_config = app
        .config()
        .app
        .windows
        .iter()
        .find(|config| config.label == "main")
        .expect("Main window config with label 'main' is missing");

    #[cfg(desktop)]
    let child_host_resource_service = Arc::clone(&host_resource_service);
    #[cfg(desktop)]
    let child_server_plugin_service = Arc::clone(&server_plugin_service);

    let builder = tauri::webview::WebviewWindowBuilder::from_config(app.handle(), window_config)?
        .initialization_script(crate::platform::identity::initialization_script())
        .initialization_script_for_all_frames(SAME_ORIGIN_WINDOW_BRIDGE_SCRIPT)
        // Route browser-visible URLs to host-owned file handlers so upstream JS
        // can keep using HTTP-like paths for extensions, thumbnails, and user
        // data assets.
        .on_web_resource_request(move |request, response| {
            handle_tauri_web_resource_request(
                host_resource_service.as_ref(),
                Some(&server_plugin_service),
                &request,
                response,
            );
        });

    #[cfg(desktop)]
    let builder = {
        // Use the frontend's HTML5 drop handlers instead of Tauri's native
        // drag-drop events so each drop target keeps its existing behavior.
        let builder = builder.disable_drag_drop_handler();
        attach_desktop_new_window_handler(
            builder,
            app.handle().clone(),
            child_host_resource_service,
            child_server_plugin_service,
        )
    };

    #[cfg(desktop)]
    // Desktop windows start hidden so restored size/position apply before first
    // paint. Mobile platforms do not use the window-state plugin.
    let builder = builder.visible(false);

    let window = builder.build()?;

    #[cfg(target_os = "ios")]
    // iOS needs explicit WKWebView policy for safe-area/content inset behavior
    // and JS dialogs.
    crate::infrastructure::ios_webview::configure_main_wkwebview(&window)?;

    #[cfg(target_os = "macos")]
    // macOS shares the JS dialog delegate path but not the iOS inset policy.
    crate::infrastructure::macos_webview::configure_main_wkwebview(&window)?;

    #[cfg(desktop)]
    {
        use tauri_plugin_window_state::WindowExt;

        // Restore persisted desktop geometry only after the window exists, then
        // reveal/focus it. Reordering this causes visible first-frame jumps.
        let flags = desktop_window_state_flags();
        window.restore_state(flags)?;
        window.show()?;
        window.set_focus()?;
    }

    Ok(window)
}

#[cfg(target_os = "windows")]
pub(super) fn install_windows_tray(
    app_handle: &tauri::AppHandle,
    main_window: &tauri::webview::WebviewWindow,
) -> tauri::Result<()> {
    // Windows tray state is managed by `presentation::windows_tray` because
    // settings commands update it at runtime; backend initialization applies the
    // persisted value.
    let tray_state = Arc::new(crate::presentation::windows_tray::WindowsTrayState::new(
        tt_domain::models::settings::TauriTavernSettings::default().close_to_tray_on_close,
    ));
    crate::presentation::windows_tray::install_windows_tray(app_handle, main_window, tray_state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    #[test]
    fn classifies_same_origin_windows_popups_and_external_links() {
        let windows_app = Url::parse("http://tauri.localhost/").unwrap();
        let unix_app = Url::parse("tauri://localhost/").unwrap();
        let dev_app = Url::parse("http://localhost:1430/").unwrap();

        assert_eq!(
            classify_new_window(
                &Url::parse(
                    "http://tauri.localhost/scripts/extensions/third-party/app/index.html?csrf=1"
                )
                .unwrap(),
                Some(&windows_app),
                false,
            ),
            NewWindowAction::InAppSameOrigin
        );
        assert_eq!(
            classify_new_window(
                &Url::parse(
                    "http://tauri.localhost:80/scripts/extensions/third-party/app/index.html"
                )
                .unwrap(),
                Some(&windows_app),
                false,
            ),
            NewWindowAction::InAppSameOrigin
        );
        assert_eq!(
            classify_new_window(
                &Url::parse("tauri://localhost/scripts/extensions/third-party/app/index.html")
                    .unwrap(),
                Some(&unix_app),
                false,
            ),
            NewWindowAction::InAppSameOrigin
        );
        assert_eq!(
            classify_new_window(
                &Url::parse("http://localhost:1430/scripts/extensions/third-party/app/index.html")
                    .unwrap(),
                Some(&dev_app),
                false,
            ),
            NewWindowAction::InAppSameOrigin
        );
        assert_eq!(
            classify_new_window(
                &Url::parse("about:blank").unwrap(),
                Some(&windows_app),
                false
            ),
            NewWindowAction::InAppSameOrigin
        );

        assert_eq!(
            classify_new_window(
                &Url::parse("http://localhost:8080/other").unwrap(),
                Some(&dev_app),
                false,
            ),
            NewWindowAction::ExternalBrowser
        );
        assert_eq!(
            classify_new_window(
                &Url::parse("https://example.com/docs").unwrap(),
                Some(&windows_app),
                false,
            ),
            NewWindowAction::ExternalBrowser
        );
        assert_eq!(
            classify_new_window(
                &Url::parse("https://auth.example.com/oauth").unwrap(),
                Some(&windows_app),
                true,
            ),
            NewWindowAction::InAppPopup
        );
        assert_eq!(
            classify_new_window(
                &Url::parse("blob:http://tauri.localhost/123").unwrap(),
                Some(&windows_app),
                false,
            ),
            NewWindowAction::AllowDefault
        );
    }
}
