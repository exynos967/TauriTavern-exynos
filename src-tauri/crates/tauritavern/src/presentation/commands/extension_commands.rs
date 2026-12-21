use std::sync::Arc;

use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::log_command;
use crate::presentation::errors::CommandError;
use tt_domain::ios_policy::{IosPolicyActivationReport, IosPolicyScope};
use tt_domain::models::extension::{Extension, ExtensionType};

/// Built-in extensions shipped by TauriTavern.
const SYSTEM_EXTENSIONS: &[&str] = &[
    "regex",
    "code-render",
    "connection-manager",
    "data-migration",
    "assets",
    "attachments",
    "caption",
    "expressions",
    "gallery",
    "memory",
    "quick-reply",
    "token-counter",
    "vectors",
    "tauritavern-version",
    "agent-system",
    "in-app-agent",
    "mcp-manager",
    "translate",
    "tts",
];

fn collect_system_extensions(ios_policy: &IosPolicyActivationReport) -> Vec<Extension> {
    let mut extensions = SYSTEM_EXTENSIONS
        .iter()
        .map(|name| Extension {
            name: (*name).to_string(),
            extension_type: ExtensionType::System,
        })
        .collect::<Vec<_>>();

    if ios_policy.scope == IosPolicyScope::Ios {
        let system_allowlist = &ios_policy.capabilities.extensions.system_allowlist;

        let before = extensions.len();
        extensions.retain(|extension| system_allowlist.allows(&extension.name));

        let filtered = before.saturating_sub(extensions.len());
        if filtered > 0 {
            tracing::info!(
                filtered,
                before,
                profile = ?ios_policy.profile,
                "iOS policy filtered extensions during discovery"
            );
        }
    }

    extensions
}

#[tauri::command]
pub async fn get_extensions(
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<Extension>, CommandError> {
    log_command("get_extensions");
    Ok(collect_system_extensions(&app_state.ios_policy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_domain::ios_policy::{IosPolicyProfile, resolve_ios_policy_activation_report};

    #[test]
    fn desktop_returns_all_19_builtin_system_extensions() {
        let policy =
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
        let extensions = collect_system_extensions(&policy);

        assert_eq!(extensions.len(), 19);
        assert!(
            extensions
                .iter()
                .all(|extension| extension.extension_type == ExtensionType::System)
        );
        let first = serde_json::to_value(&extensions[0]).unwrap();
        assert_eq!(
            first,
            serde_json::json!({ "name": "regex", "extension_type": "System" })
        );
    }

    #[test]
    fn ios_policy_filters_builtin_extensions_by_system_allowlist() {
        let policy = resolve_ios_policy_activation_report(
            IosPolicyScope::Ios,
            None,
            Some(IosPolicyProfile::IosExternalBeta),
        )
        .unwrap();
        let names = collect_system_extensions(&policy)
            .into_iter()
            .map(|extension| extension.name)
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                "regex",
                "data-migration",
                "quick-reply",
                "token-counter",
                "tauritavern-version",
            ]
        );
    }
}
