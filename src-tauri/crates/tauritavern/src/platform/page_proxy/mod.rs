//! The Request Proxy for requests the page sends itself. The app's own go through `HttpClientPool`.
use tauri::{AppHandle, Manager};
use tt_contracts::page_proxy::PageProxyStatus;
use tt_domain::errors::DomainError;
use tt_domain::models::settings::RequestProxySettings;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
#[cfg(any(
    target_os = "windows",
    target_os = "android",
    target_env = "ohos",
    test
))]
mod chromium;
#[cfg(any(target_os = "android", target_env = "ohos"))]
mod plugin;
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
mod webkitgtk;
#[cfg(any(target_os = "windows", test))]
mod webview2;

#[cfg(any(target_os = "macos", target_os = "ios"))]
use apple as engine;
#[cfg(any(target_os = "android", target_env = "ohos"))]
use plugin as engine;
#[cfg(any(target_os = "android", target_env = "ohos"))]
pub use plugin::plugin;
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
use webkitgtk as engine;
#[cfg(target_os = "windows")]
use webview2 as engine;
#[cfg(target_os = "windows")]
pub use webview2::browser_arguments;

/// Combines an engine's runtime application result with whether the requested proxy
/// was rejected as unsupported by that engine.
///
/// Crucially, when the engine reports `AfterRestart` (e.g. Windows WebView2 started with
/// an earlier supported proxy that stays active for the rest of this session), switching to
/// an unsupported proxy produces `AfterRestartUnsupportedProxy` rather than hiding the active
/// startup proxy behind `UnsupportedProxy`.
pub(crate) fn finalize_page_proxy_status(
    engine_status: PageProxyStatus,
    unsupported: bool,
) -> PageProxyStatus {
    if !unsupported {
        return engine_status;
    }
    match engine_status {
        PageProxyStatus::AfterRestart => PageProxyStatus::AfterRestartUnsupportedProxy,
        PageProxyStatus::Applied
        | PageProxyStatus::UnsupportedProxy
        | PageProxyStatus::AfterRestartUnsupportedProxy
        | PageProxyStatus::UnsupportedSystem
        | PageProxyStatus::ApplyFailed => PageProxyStatus::UnsupportedProxy,
    }
}

/// A proxy the engine cannot use leaves the page on the system network settings
/// (or on its startup proxy until restart when the engine cannot switch live).
pub async fn apply(
    app: &AppHandle,
    settings: &RequestProxySettings,
) -> Result<PageProxyStatus, DomainError> {
    let requested = settings.proxy()?;
    let proxy = requested.as_ref().and_then(engine::Proxy::new);
    let unsupported = requested.is_some() && proxy.is_none();
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| DomainError::NotFound("Main window".to_string()))?;
    let status = engine::apply(&window, proxy)
        .await
        .map_err(|error| DomainError::InternalError(format!("Page proxy: {error}")))?;
    Ok(finalize_page_proxy_status(status, unsupported))
}
