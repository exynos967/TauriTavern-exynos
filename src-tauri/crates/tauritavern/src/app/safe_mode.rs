use std::path::Path;
use std::sync::Mutex;

use tt_adapter_storage_core::FileLaunchRecordRepository;
use tt_contracts::safe_mode::{SafeModePrompt, SafeModeReport};
use tt_domain::errors::DomainError;
use tt_domain::models::safe_mode::{LaunchDecision, LaunchRecord};

pub(crate) struct SafeMode {
    repository: FileLaunchRecordRepository,
    rescue: bool,
    state: Mutex<State>,
}

struct State {
    record: LaunchRecord,
    prompt: Option<SafeModePrompt>,
}

impl SafeMode {
    /// A record that cannot be read or saved never stops startup, and a launch it cannot record
    /// decides nothing: a request whose consumption is not saved would rescue every launch.
    pub(crate) fn register_launch(app_root: &Path) -> Self {
        let repository = FileLaunchRecordRepository::new(app_root);
        let mut record = repository.load().unwrap_or_else(|error| {
            tracing::warn!(%error, "Starting a new safe mode launch record");
            LaunchRecord::default()
        });
        let decision = record.register(chrono::Utc::now().timestamp_millis());
        let decision = match repository.save(&record) {
            Ok(()) => decision,
            Err(error) => {
                tracing::warn!(%error, ?decision, "Failed to save the safe mode launch record");
                LaunchDecision::Normal
            }
        };
        if decision != LaunchDecision::Normal {
            tracing::info!(?decision, "Safe mode");
        }

        Self {
            repository,
            rescue: decision == LaunchDecision::Rescue,
            state: Mutex::new(State {
                record,
                prompt: (decision == LaunchDecision::Offer).then_some(SafeModePrompt::Offer),
            }),
        }
    }

    pub(crate) fn rescue_requested(&self) -> bool {
        self.rescue
    }

    pub(crate) fn report(&self, report: SafeModeReport) {
        self.lock().prompt = Some(SafeModePrompt::Report(report));
    }

    pub(crate) fn prompt(&self) -> Option<SafeModePrompt> {
        self.lock().prompt.clone()
    }

    /// A dismissal that is not saved only offers again on a later launch.
    pub(crate) fn dismiss_prompt(&self) {
        let mut state = self.lock();
        if let Some(SafeModePrompt::Offer) = state.prompt.take() {
            state.record.dismiss_offer();
            if let Err(error) = self.repository.save(&state.record) {
                tracing::warn!(%error, "Failed to save the declined safe mode offer");
            }
        }
    }

    /// A request that is not saved fails and changes nothing.
    pub(crate) fn request(&self) -> Result<(), DomainError> {
        let mut state = self.lock();
        let mut record = state.record.clone();
        record.request();
        self.repository.save(&record)?;
        state.record = record;
        state.prompt = None;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("safe mode state poisoned")
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tt_domain::models::safe_mode::OFFER_LAUNCH_COUNT;

    use super::*;

    /// Presents `app_root` in a state where `FileLaunchRecordRepository::load()` succeeds and
    /// reads the persisted `safe-mode.json`, while `FileLaunchRecordRepository::save()` fails
    /// deterministically across Unix (including root containers) and Windows (including Admin).
    struct SaveBlockedRoot {
        path: PathBuf,
        #[cfg(unix)]
        _holder: tempfile::TempDir,
        #[cfg(windows)]
        _lock: fs::File,
    }

    impl SaveBlockedRoot {
        #[cfg(unix)]
        fn new(real_app_root: &Path) -> Self {
            use std::io::ErrorKind;

            // Build a nested path just below the kernel's `PATH_MAX` so `<link>/safe-mode.json`
            // (15 bytes) opens and follows the symlink to `real_app_root/safe-mode.json`, while
            // `<link>/.tauritavern-<32-hex>.tmp` (50 bytes) always fails with `ENAMETOOLONG` —
            // even under root / `CAP_DAC_OVERRIDE`, with no `chmod` and no silent skips.
            let holder = tempfile::tempdir().expect("create temp dir for save-blocked root");
            let mut cur = holder.path().to_path_buf();
            let fits_record_path = |candidate: &Path| {
                let probe = candidate.join("l").join("safe-mode.json");
                matches!(
                    fs::symlink_metadata(&probe),
                    Err(err) if err.kind() == ErrorKind::NotFound
                )
            };

            for step in [120usize, 16usize] {
                let segment = "d".repeat(step);
                while cur.as_os_str().len() < 16_384 {
                    let next = cur.join(&segment);
                    if !fits_record_path(&next) {
                        break;
                    }
                    fs::create_dir(&next).expect("create nested directory for save-blocked root");
                    cur = next;
                }
            }

            let link = cur.join("l");
            std::os::unix::fs::symlink(real_app_root, &link)
                .expect("create symlink to real app_root");

            FileLaunchRecordRepository::new(&link)
                .load()
                .expect("save-blocked root must still allow load() to read safe-mode.json");
            let probe_tmp = link.join(".tauritavern-00000000000000000000000000000000.tmp");
            assert!(
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&probe_tmp)
                    .is_err(),
                "save-blocked root must reject staging temp file creation"
            );

            Self {
                path: link,
                _holder: holder,
            }
        }

        #[cfg(windows)]
        fn new(real_app_root: &Path) -> Self {
            use std::os::windows::fs::OpenOptionsExt;

            // Hold `safe-mode.json` open with `FILE_SHARE_READ` (1) only so `load()` can still
            // read it, while atomic `rename` in `save()` fails with a sharing violation even
            // under Administrator privileges.
            let lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(real_app_root.join("safe-mode.json"))
                .expect("open safe-mode.json with read-only share mode to block save");

            Self {
                path: real_app_root.to_path_buf(),
                _lock: lock,
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    #[test]
    fn register_launch_recovers_from_corrupt_record_without_blocking_startup() {
        let temp = tempfile::tempdir().expect("create temp dir");
        fs::write(temp.path().join("safe-mode.json"), b"{corrupt json")
            .expect("write corrupt safe-mode record");

        let safe_mode = SafeMode::register_launch(temp.path());
        assert!(!safe_mode.rescue_requested());
        assert_eq!(safe_mode.prompt(), None);

        // The corrupt file has been replaced by a valid record containing this first launch,
        // so subsequent launches reach the Offer threshold cleanly on the 5th launch.
        let persisted = FileLaunchRecordRepository::new(temp.path())
            .load()
            .expect("record should be overwritten with valid JSON");
        assert_ne!(persisted, LaunchRecord::default());

        for step in 2..OFFER_LAUNCH_COUNT {
            let next = SafeMode::register_launch(temp.path());
            assert!(!next.rescue_requested());
            assert_eq!(next.prompt(), None, "launch {step} should not offer yet");
        }
        let fifth = SafeMode::register_launch(temp.path());
        assert!(!fifth.rescue_requested());
        assert_eq!(fifth.prompt(), Some(SafeModePrompt::Offer));
    }

    #[test]
    fn register_launch_falls_back_to_normal_when_record_path_is_occupied_by_directory() {
        let temp = tempfile::tempdir().expect("create temp dir");
        fs::create_dir(temp.path().join("safe-mode.json"))
            .expect("occupy record path with directory");

        let safe_mode = SafeMode::register_launch(temp.path());
        assert!(!safe_mode.rescue_requested());
        assert_eq!(safe_mode.prompt(), None);
    }

    #[test]
    fn register_launch_downgrades_unconsumable_rescue_to_normal_when_save_fails() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let app_root = temp.path().join("app");
        fs::create_dir(&app_root).expect("create app_root");

        // Persist a pending rescue request while app_root is writable.
        let initial = SafeMode::register_launch(&app_root);
        initial.request().expect("persist rescue request");

        // Block save() while keeping load() readable so `register()` decides `Rescue`
        // and hits the `save()` error downgrade branch.
        let blocked = SaveBlockedRoot::new(&app_root);
        let blocked_rescue = SafeMode::register_launch(blocked.path());
        assert!(
            !blocked_rescue.rescue_requested(),
            "unconsumable rescue request must downgrade to Normal to avoid an infinite rescue loop"
        );
        assert_eq!(blocked_rescue.prompt(), None);
        drop(blocked);

        // Once writable again, the unconsumed rescue request is executed once and consumed.
        let consumed_rescue = SafeMode::register_launch(&app_root);
        assert!(consumed_rescue.rescue_requested());
        assert_eq!(consumed_rescue.prompt(), None);

        let after_rescue = SafeMode::register_launch(&app_root);
        assert!(!after_rescue.rescue_requested());
    }

    #[test]
    fn register_launch_downgrades_unrecordable_offer_to_normal_when_save_fails() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let app_root = temp.path().join("app");
        fs::create_dir(&app_root).expect("create app_root");

        // Accumulate `OFFER_LAUNCH_COUNT - 1` launches so the next launch decides `Offer`.
        for step in 1..OFFER_LAUNCH_COUNT {
            let launch = SafeMode::register_launch(&app_root);
            assert!(!launch.rescue_requested());
            assert_eq!(launch.prompt(), None, "launch {step} should not offer yet");
        }

        let blocked = SaveBlockedRoot::new(&app_root);
        let blocked_offer = SafeMode::register_launch(blocked.path());
        assert!(!blocked_offer.rescue_requested());
        assert_eq!(
            blocked_offer.prompt(),
            None,
            "Offer decision must downgrade to Normal when save() fails"
        );
        drop(blocked);

        // Once writable again, the 5th launch succeeds and offers safe mode.
        let triggered_offer = SafeMode::register_launch(&app_root);
        assert!(!triggered_offer.rescue_requested());
        assert_eq!(triggered_offer.prompt(), Some(SafeModePrompt::Offer));
    }

    #[test]
    fn request_persistence_failure_returns_err_without_mutating_record_or_prompt() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let mut safe_mode = SafeMode::register_launch(temp.path());
        for _ in 1..OFFER_LAUNCH_COUNT {
            safe_mode = SafeMode::register_launch(temp.path());
        }
        assert_eq!(safe_mode.prompt(), Some(SafeModePrompt::Offer));
        let record_before = safe_mode.lock().record.clone();

        // Replace safe-mode.json with a directory so atomic file replacement fails cross-platform.
        let record_path = temp.path().join("safe-mode.json");
        fs::remove_file(&record_path).expect("remove existing record file");
        fs::create_dir(&record_path).expect("occupy record path with directory");

        let err = safe_mode
            .request()
            .expect_err("request must fail when record cannot be persisted");
        assert!(
            matches!(err, DomainError::InternalError(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(safe_mode.prompt(), Some(SafeModePrompt::Offer));
        assert_eq!(safe_mode.lock().record, record_before);

        // Removing the directory collision allows a subsequent request to succeed cleanly.
        fs::remove_dir(&record_path).expect("remove colliding directory");
        safe_mode
            .request()
            .expect("request succeeds once path is writable again");
        assert_eq!(safe_mode.prompt(), None);
        assert!(SafeMode::register_launch(temp.path()).rescue_requested());
    }

    #[test]
    fn dismiss_prompt_persists_dismissal_only_for_offer_and_not_for_report() {
        // Offer dismissal clears the prompt and writes back a cleared LaunchRecord.
        let offer_temp = tempfile::tempdir().expect("create temp dir for offer");
        let mut offer_mode = SafeMode::register_launch(offer_temp.path());
        for _ in 1..OFFER_LAUNCH_COUNT {
            offer_mode = SafeMode::register_launch(offer_temp.path());
        }
        assert_eq!(offer_mode.prompt(), Some(SafeModePrompt::Offer));

        offer_mode.dismiss_prompt();
        assert_eq!(offer_mode.prompt(), None);
        let persisted_after_dismiss = FileLaunchRecordRepository::new(offer_temp.path())
            .load()
            .expect("reload dismissed record");
        assert_eq!(persisted_after_dismiss, LaunchRecord::default());
        assert_eq!(SafeMode::register_launch(offer_temp.path()).prompt(), None);

        // Report dismissal clears the UI prompt without calling dismiss_offer() or overwriting
        // accumulated launch timestamps on disk.
        let report_temp = tempfile::tempdir().expect("create temp dir for report");
        let mut report_mode = SafeMode::register_launch(report_temp.path());
        for _ in 2..OFFER_LAUNCH_COUNT {
            report_mode = SafeMode::register_launch(report_temp.path());
        }
        assert_eq!(report_mode.prompt(), None);
        let record_before_report_dismiss = FileLaunchRecordRepository::new(report_temp.path())
            .load()
            .expect("load record before report dismissal");

        let report = SafeModeReport {
            auto_upload_paused: true,
        };
        report_mode.report(report.clone());
        assert_eq!(report_mode.prompt(), Some(SafeModePrompt::Report(report)));

        report_mode.dismiss_prompt();
        assert_eq!(report_mode.prompt(), None);
        let record_after_report_dismiss = FileLaunchRecordRepository::new(report_temp.path())
            .load()
            .expect("load record after report dismissal");
        assert_eq!(record_after_report_dismiss, record_before_report_dismiss);

        // Because the 4 prior launches were preserved, the next launch triggers Offer.
        let next_launch = SafeMode::register_launch(report_temp.path());
        assert_eq!(next_launch.prompt(), Some(SafeModePrompt::Offer));
    }
}
