use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, de::value::StrDeserializer};

use crate::infrastructure::ios_policy_cache::resolve_effective_raw_policy_sync;
use crate::platform::identity::HOST_IDENTITY;
use tt_adapter_storage_core::load_tauritavern_settings_for_data_root_with_progress;
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_contracts::host::HostPlatform;
use tt_domain::errors::DomainError;
use tt_domain::ios_policy::{
    IosPolicyActivationReport, IosPolicyProfile, IosPolicyScope, ios_policy_seed,
    resolve_ios_policy_activation_report,
};
use tt_domain::models::settings::TauriTavernSettings;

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

    pub(crate) fn load_with_progress(
        data_root: &Path,
        on_stage: &dyn Fn(&str),
    ) -> Result<(Self, Option<Arc<SqliteLibrary>>), DomainError> {
        let (tauritavern_settings, library) =
            load_tauritavern_settings_for_data_root_with_progress(
                data_root,
                &initial_tauritavern_settings(),
                on_stage,
            )?;
        tauritavern_settings
            .chat_backups
            .validate()
            .map_err(|error| DomainError::InvalidData(error.message()))?;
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
}
