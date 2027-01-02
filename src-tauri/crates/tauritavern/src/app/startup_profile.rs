use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, de::value::StrDeserializer};

use crate::infrastructure::ios_policy_cache::resolve_effective_raw_policy_sync;
use crate::platform::identity::HOST_IDENTITY;
use tt_adapter_storage_core::load_tauritavern_settings_for_data_root_with_progress;
#[cfg(any(test, target_os = "windows"))]
use tt_adapter_storage_core::read_request_proxy_readonly;
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_contracts::host::HostPlatform;
use tt_domain::errors::DomainError;
use tt_domain::ios_policy::{
    IosPolicyActivationReport, IosPolicyProfile, IosPolicyScope, ios_policy_seed,
    resolve_ios_policy_activation_report,
};
use tt_domain::models::settings::{RequestProxySettings, TauriTavernSettings};

#[derive(Debug, Clone)]
pub(crate) struct StartupProfile {
    pub tauritavern_settings: TauriTavernSettings,
    pub ios_policy: IosPolicyActivationReport,
}

impl StartupProfile {
    #[cfg(test)]
    pub(crate) fn load(data_root: &Path) -> Result<Self, DomainError> {
        Self::load_with_progress(data_root, &|_| {}).map(|(profile, _)| profile)
    }

    /// Lightweight read-only proxy lookup used before creating the main window on Windows.
    /// Never runs SQLite migrations, `VACUUM`, interrupted-import recovery, or creates `library.db`.
    #[cfg(any(test, target_os = "windows"))]
    pub(crate) fn load_request_proxy_for_window(
        data_root: &Path,
    ) -> Result<RequestProxySettings, DomainError> {
        let mut request_proxy = read_request_proxy_readonly(data_root)?;
        strip_invalid_request_proxy_bypass(&mut request_proxy);
        Ok(request_proxy)
    }

    pub(crate) fn load_with_progress(
        data_root: &Path,
        on_stage: &dyn Fn(&str),
    ) -> Result<(Self, Option<Arc<SqliteLibrary>>), DomainError> {
        let (mut tauritavern_settings, library) =
            load_tauritavern_settings_for_data_root_with_progress(
                data_root,
                &initial_tauritavern_settings(),
                on_stage,
            )?;
        tauritavern_settings
            .chat_backups
            .validate()
            .map_err(|error| DomainError::InvalidData(error.message()))?;
        strip_invalid_request_proxy_bypass(&mut tauritavern_settings.request_proxy);
        let scope = if HOST_IDENTITY.platform == HostPlatform::Ios {
            IosPolicyScope::Ios
        } else {
            IosPolicyScope::Ignored
        };
        let raw_policy = if scope == IosPolicyScope::Ios {
            resolve_effective_raw_policy_sync(data_root, tauritavern_settings.ios_policy.as_ref())?
        } else {
            None
        };
        let ios_policy = resolve_ios_policy_activation_report(
            scope,
            raw_policy.as_ref(),
            factory_ios_profile(),
        )?;

        Ok((
            Self {
                tauritavern_settings,
                ios_policy,
            },
            library,
        ))
    }
}

/// Earlier versions saved invalid bypass entries, which must not block every request.
fn strip_invalid_request_proxy_bypass(request_proxy: &mut RequestProxySettings) {
    let invalid_bypass = request_proxy.take_invalid_bypass();
    if !invalid_bypass.is_empty() {
        tracing::warn!(
            ?invalid_bypass,
            "Ignoring invalid request proxy bypass entries"
        );
    }
}

/// Native defaults shared by startup loading and repository composition.
pub(super) fn initial_tauritavern_settings() -> TauriTavernSettings {
    TauriTavernSettings {
        ios_policy: factory_ios_profile().map(ios_policy_seed),
        ..TauriTavernSettings::default()
    }
}

fn factory_ios_profile() -> Option<IosPolicyProfile> {
    match env!("TAURITAVERN_IOS_POLICY_PROFILE") {
        "" => None,
        value => Some(
            IosPolicyProfile::deserialize(StrDeserializer::<serde::de::value::Error>::new(value))
                .expect("iOS factory profile was validated by build.rs"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;
    use tt_adapter_storage_core::sqlite::SqliteLibrary;

    #[test]
    fn load_creates_default_tauritavern_settings_file() {
        let temp = tempfile::tempdir().expect("create temp dir");

        let profile = StartupProfile::load(temp.path()).expect("load startup profile");

        assert!(temp.path().join("_tauritavern/library.db").is_file());
        assert_eq!(
            profile.tauritavern_settings.ios_policy,
            initial_tauritavern_settings().ios_policy
        );
    }

    #[test]
    fn load_with_progress_reports_schema_upgrade_and_returns_library() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("create library");
        library
            .with_write(|conn| {
                conn.pragma_update(None, "user_version", 5i64)
                    .map_err(|error| {
                        tt_adapter_storage_core::sqlite::map_sqlite_error(
                            "downgrade test schema",
                            error,
                        )
                    })
            })
            .expect("set older schema version");
        library.close_all_connections().expect("close seed library");
        drop(library);

        let stages = Mutex::new(Vec::new());
        let (profile, reopened) = StartupProfile::load_with_progress(temp.path(), &|stage| {
            stages.lock().expect("stages mutex").push(stage.to_string());
        })
        .expect("load and upgrade profile");

        assert_eq!(
            profile.tauritavern_settings.chat_backups,
            initial_tauritavern_settings().chat_backups
        );
        assert!(reopened.is_some());
        assert_eq!(
            stages.lock().expect("stages mutex").as_slice(),
            &["migrating_schema"]
        );
    }

    #[test]
    fn load_rejects_invalid_chat_backup_limits() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let default_user = temp.path().join("default-user");
        fs::create_dir_all(&default_user).expect("create default user dir");
        fs::write(
            default_user.join("tauritavern-settings.json"),
            r#"{
                "chat_backups":{
                    "automatic_enabled":true,
                    "max_files_per_prefix":20,
                    "max_total_files":500,
                    "max_total_bytes":-2
                }
            }"#,
        )
        .expect("write settings");

        assert!(matches!(
            StartupProfile::load(temp.path()),
            Err(DomainError::InvalidData(message)) if message.contains("max_total_bytes")
        ));
    }

    #[test]
    fn load_leaves_out_invalid_bypass_entries() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let default_user = temp.path().join("default-user");
        fs::create_dir_all(&default_user).expect("create default user dir");
        fs::write(
            default_user.join("tauritavern-settings.json"),
            r#"{
                "request_proxy":{
                    "enabled":true,
                    "url":"http://127.0.0.1:7890",
                    "bypass":["192.168.*","localhost, <local>"]
                }
            }"#,
        )
        .expect("write settings");

        let profile = StartupProfile::load(temp.path()).expect("load startup profile");

        assert_eq!(
            profile.tauritavern_settings.request_proxy.bypass,
            ["localhost"]
        );
    }

    #[cfg(not(target_os = "ios"))]
    #[test]
    fn load_ignores_invalid_ios_policy_off_ios() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let default_user = temp.path().join("default-user");
        fs::create_dir_all(&default_user).expect("create default user dir");
        fs::write(
            default_user.join("tauritavern-settings.json"),
            r#"{"ios_policy":{"version":"bad"}}"#,
        )
        .expect("write settings");

        let profile = StartupProfile::load(temp.path()).expect("load startup profile");

        assert_eq!(profile.ios_policy.scope, IosPolicyScope::Ignored);
    }

    #[test]
    fn load_request_proxy_for_window_reads_without_migrating_or_creating_db() {
        let empty = tempfile::tempdir().expect("create empty temp dir");
        let empty_proxy = StartupProfile::load_request_proxy_for_window(empty.path())
            .expect("load proxy on empty data root");
        assert!(!empty_proxy.enabled);
        assert!(
            !empty.path().join("_tauritavern/library.db").exists(),
            "empty directory lookup must not create library.db"
        );

        let temp = tempfile::tempdir().expect("create seeded temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("create seed library");
        library
            .with_write(|conn| {
                let raw = serde_json::json!({
                    "request_proxy": {
                        "enabled": true,
                        "url": "http://127.0.0.1:7890",
                        "bypass": ["192.168.*", "localhost, <local>"]
                    }
                })
                .to_string();
                conn.execute(
                    "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms) VALUES ('tauritavern', ?1, 0)",
                    [raw],
                )
                .map_err(|error| {
                    tt_adapter_storage_core::sqlite::map_sqlite_error("seed native_settings", error)
                })?;
                conn.pragma_update(None, "user_version", 5i64)
                    .map_err(|error| {
                        tt_adapter_storage_core::sqlite::map_sqlite_error(
                            "downgrade test schema",
                            error,
                        )
                    })
            })
            .expect("seed old schema database");
        library.close_all_connections().expect("close seed library");
        drop(library);

        let db_path = temp.path().join("_tauritavern/library.db");
        let before_bytes = fs::read(&db_path).expect("read db before");

        let proxy = StartupProfile::load_request_proxy_for_window(temp.path())
            .expect("load request proxy for window");
        assert!(proxy.enabled);
        assert_eq!(proxy.url, "http://127.0.0.1:7890");
        assert_eq!(
            proxy.bypass,
            ["localhost"],
            "invalid bypass entries must be filtered identically to full startup"
        );

        let after_bytes = fs::read(&db_path).expect("read db after");
        assert_eq!(
            before_bytes, after_bytes,
            "window pre-read must not modify library.db"
        );

        let conn = tt_adapter_storage_core::sqlite::rusqlite::Connection::open_with_flags(
            &db_path,
            tt_adapter_storage_core::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | tt_adapter_storage_core::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("reopen read-only");
        let user_version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version");
        assert_eq!(
            user_version, 5,
            "window pre-read must not migrate SQLite user_version"
        );
    }
}
