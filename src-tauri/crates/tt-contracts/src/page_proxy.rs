use serde::Serialize;

/// Whether requests the page sends itself follow the saved Request Proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PageProxyStatus {
    Applied,
    AfterRestart,
    UnsupportedProxy,
    AfterRestartUnsupportedProxy,
    UnsupportedSystem,
    ApplyFailed,
}

#[cfg(test)]
mod tests {
    use super::PageProxyStatus;

    #[test]
    fn page_proxy_status_serializes_in_snake_case() {
        for (status, expected) in [
            (PageProxyStatus::Applied, "\"applied\""),
            (PageProxyStatus::AfterRestart, "\"after_restart\""),
            (PageProxyStatus::UnsupportedProxy, "\"unsupported_proxy\""),
            (
                PageProxyStatus::AfterRestartUnsupportedProxy,
                "\"after_restart_unsupported_proxy\"",
            ),
            (PageProxyStatus::UnsupportedSystem, "\"unsupported_system\""),
            (PageProxyStatus::ApplyFailed, "\"apply_failed\""),
        ] {
            assert_eq!(serde_json::to_string(&status).unwrap(), expected);
        }
    }
}
