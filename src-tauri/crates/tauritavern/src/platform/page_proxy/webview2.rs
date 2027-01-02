#[cfg(target_os = "windows")]
use std::sync::OnceLock;

#[cfg(target_os = "windows")]
use tauri::WebviewWindow;
use tt_contracts::page_proxy::PageProxyStatus;
#[cfg(test)]
use tt_domain::models::request_proxy::RequestProxy;
#[cfg(target_os = "windows")]
use tt_domain::models::settings::RequestProxySettings;

pub(super) use super::chromium::Proxy;

/// wry's own arguments, which a window's arguments replace. Baseline: wry 0.57.0.
#[cfg(target_os = "windows")]
const WRY_ARGUMENTS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required";

/// WebView2 takes a proxy only when its window is created, and keeps it until the app restarts.
#[cfg(target_os = "windows")]
static STARTED_WITH: OnceLock<Proxy> = OnceLock::new();

#[cfg(target_os = "windows")]
pub fn browser_arguments(settings: &RequestProxySettings) -> Option<String> {
    let proxy = Proxy::new(&settings.proxy().ok().flatten()?)?;
    let proxy = STARTED_WITH.get_or_init(|| proxy);
    Some(format!(
        "{WRY_ARGUMENTS} --proxy-server={} --proxy-bypass-list={}",
        proxy.server,
        proxy.bypass.join(";")
    ))
}

/// Pure WebView2 status transition comparing the startup proxy with the effective target proxy.
pub(super) fn decide_status(
    started_with: Option<&Proxy>,
    target: Option<&Proxy>,
) -> PageProxyStatus {
    if target == started_with {
        PageProxyStatus::Applied
    } else {
        PageProxyStatus::AfterRestart
    }
}

/// Pure WebView2 status transition for an arbitrary requested proxy (supported, unsupported, or
/// disabled), keeping the distinction between `UnsupportedProxy` (no startup proxy active) and
/// `AfterRestartUnsupportedProxy` (an earlier supported startup proxy remains active until restart).
#[cfg(test)]
pub(super) fn resolve_status(
    started_with: Option<&Proxy>,
    requested: Option<&RequestProxy>,
) -> PageProxyStatus {
    let target = requested.and_then(Proxy::new);
    let unsupported = requested.is_some() && target.is_none();
    super::finalize_page_proxy_status(decide_status(started_with, target.as_ref()), unsupported)
}

#[cfg(target_os = "windows")]
pub(super) async fn apply(
    _window: &WebviewWindow,
    proxy: Option<Proxy>,
) -> tauri::Result<PageProxyStatus> {
    Ok(decide_status(STARTED_WITH.get(), proxy.as_ref()))
}

#[cfg(test)]
mod tests {
    use tt_contracts::page_proxy::PageProxyStatus;
    use tt_domain::models::request_proxy::RequestProxy;
    use tt_domain::models::settings::RequestProxySettings;

    use super::{Proxy, resolve_status};

    fn requested(url: &str, bypass: &[&str]) -> RequestProxy {
        RequestProxySettings {
            enabled: true,
            url: url.to_string(),
            bypass: bypass.iter().map(ToString::to_string).collect(),
        }
        .proxy()
        .expect("valid request proxy")
        .expect("enabled request proxy")
    }

    fn supported(url: &str, bypass: &[&str]) -> Proxy {
        Proxy::new(&requested(url, bypass)).expect("supported by chromium/webview2")
    }

    #[test]
    fn webview2_status_transitions_cover_supported_unsupported_and_disabled_paths() {
        let proxy_a = supported("http://127.0.0.1:7890", &["localhost"]);
        let requested_a = requested("http://127.0.0.1:7890", &["localhost"]);
        let requested_b_supported = requested("socks5h://127.0.0.1:7891", &["example.com"]);
        let requested_b_unsupported_auth = requested("http://user:pass@127.0.0.1:7890", &[]);
        let requested_b_unsupported_socks4a = requested("socks4a://127.0.0.1:1080", &[]);

        // Started with no proxy
        assert_eq!(resolve_status(None, None), PageProxyStatus::Applied);
        assert_eq!(
            resolve_status(None, Some(&requested_a)),
            PageProxyStatus::AfterRestart
        );
        assert_eq!(
            resolve_status(None, Some(&requested_b_unsupported_auth)),
            PageProxyStatus::UnsupportedProxy
        );
        assert_eq!(
            resolve_status(None, Some(&requested_b_unsupported_socks4a)),
            PageProxyStatus::UnsupportedProxy
        );

        // Started with supported proxy A
        assert_eq!(
            resolve_status(Some(&proxy_a), Some(&requested_a)),
            PageProxyStatus::Applied
        );
        assert_eq!(
            resolve_status(Some(&proxy_a), Some(&requested_b_supported)),
            PageProxyStatus::AfterRestart
        );
        assert_eq!(
            resolve_status(Some(&proxy_a), None),
            PageProxyStatus::AfterRestart
        );
        assert_eq!(
            resolve_status(Some(&proxy_a), Some(&requested_b_unsupported_auth)),
            PageProxyStatus::AfterRestartUnsupportedProxy
        );
        assert_eq!(
            resolve_status(Some(&proxy_a), Some(&requested_b_unsupported_socks4a)),
            PageProxyStatus::AfterRestartUnsupportedProxy
        );
    }
}
