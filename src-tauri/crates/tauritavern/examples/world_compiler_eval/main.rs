//! Real-world A/B empirical evaluation CLI comparing Legacy SillyTavern WorldInfo
//! activation vs. World Compiler (Plan A) using TauriTavern's native provider stack.
//!
//! Safety guarantee: NEVER opens or mutates the user's live `library.db`. When live LLM
//! calls or `--real-db` benchmarks are requested, copies `library.db` (plus any
//! `-wal`/`-journal` sidecars) via read-only filesystem reads into an isolated temporary
//! directory before opening SQLite, and never logs or prints API keys, tokens, or secrets.

mod fixtures;

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tempfile::TempDir;
use tt_adapter_http::HttpClientPool;
use tt_adapter_llm_http::{HttpChatCompletionRepository, ProviderWirePayloadBuilder};
use tt_adapter_storage_core::commit_stage::PageGeneration;
use tt_adapter_storage_core::sqlite::{SqliteLibrary, rusqlite};
use tt_adapter_storage_core::sqlite::rusqlite::OptionalExtension as _;
use tt_adapter_storage_core::{
    FileGrantRepository, SqlitePromptCacheRepository, SqliteSecretRepository,
    SqliteSettingsRepository, load_native_settings_from_sqlite,
};
use tt_adapter_storage_userdata::{SqliteWorldCompilerRepository, SqliteWorldInfoRepository};
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::user_endpoint_access_service::UserEndpointAccessService;
use tt_application::services::world_compiler_service::{
    ChatCompletionCompilerLlmClient, CompileBooksOptions, PlannedWorldContextRequest,
    WorldCompilerLlmClient, WorldCompilerService, sanitize_text_for_log,
};
use tt_domain::errors::DomainError;
use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
use tt_domain::json_document::JsonDocument;
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::preset::PresetDocument;
use tt_domain::models::settings::TauriTavernSettings;
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};
use tt_domain::models::world_info::compiler::ir::{
    CompiledEntryRecord, CompiledUnit, EntryAudience, UnitKind,
};
use tt_domain::models::world_info::distill::estimate_tokens_fast;
use tt_domain::models::world_info::matcher::{
    GreenLightCandidate, GreenLightConfig, GreenLightHitReason, GreenLightScanContext,
    evaluate_green_light,
};
use tt_ports::repositories::chat_completion_repository::ChatCompletionRepository;
use tt_ports::repositories::grant_repository::GrantRepository;
use tt_ports::repositories::prompt_cache_repository::PromptCacheRepository;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::world_compiler_repository::WorldCompilerRepository;
use tt_ports::repositories::world_info_repository::{WorldBookReplaceMode, WorldInfoRepository};
use tt_ports::settings::HttpClientPoolRuntime;

use fixtures::{EvalCase, build_all_eval_cases};

const DEFAULT_MODEL_ID: &str = "deepseek-flash";
const DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS: usize = 32_000;
const BASELINE_MAX_LIVE_PROMPT_EST_TOKENS: usize = 115_000;
const WRITER_MAX_TOKENS: u32 = 900;
const WRITER_MAX_TOKENS_TAVERN: u32 = 1400;
const WRITER_TEMPERATURE: f32 = 0.3;
const ARKNIGHTS_TAVERN_CHAR_NAME: &str = "明日方舟";
const DEFAULT_EVAL_USER_NAME: &str = "指挥官";
const DEFAULT_ARKNIGHTS_WORLD_BOOK: &str = "明日方舟v0.3";
const PRESET_PREAMBLE_MAX_CHARS: usize = 5_500;
const PRESET_ENTRY_MAX_CHARS: usize = 1_800;
const PERSONA_DESCRIPTION_MAX_CHARS: usize = 2_000;
const DEFAULT_SAMPLE_SEED: u64 = 20_261_230;
const GLOBAL_SWEEP_SAMPLES_PER_BOOK: usize = 2;
const MIN_SWEEP_ENTRY_CONTENT_CHARS: usize = 16;
const COMMIT_FRAME_BYTES: u64 = 4 * 1024 * 1024;
const SCENE_BRIEF_PREVIEW_CHARS: usize = 1600;
const SQLITE_SNAPSHOT_FILES: [&str; 3] = ["library.db", "library.db-wal", "library.db-journal"];
const SQLITE_SNAPSHOT_STALE_FILES: [&str; 4] = [
    "library.db",
    "library.db-wal",
    "library.db-journal",
    "library.db-shm",
];
const SQLITE_SNAPSHOT_MAX_ATTEMPTS: usize = 3;
const SQLITE_SNAPSHOT_RETRY_BACKOFF: Duration = Duration::from_millis(150);

#[derive(Debug, Clone)]
struct CliArgs {
    data_root: Option<PathBuf>,
    model: String,
    source: Option<String>,
    case_filter: Option<String>,
    budget: Option<usize>,
    real_db: bool,
    real_arknights_tavern: bool,
    global_sweep: bool,
    multi_turn: bool,
    sample_seed: u64,
    force_llm_compile: bool,
    no_llm_compile: bool,
    no_llm_plan: bool,
    dry_run: bool,
    json_report: Option<PathBuf>,
    overwrite_report: bool,
}

impl CliArgs {
    fn parse() -> Result<Self, String> {
        Self::parse_from(env::args().skip(1))
    }

    fn parse_from<I, S>(raw_args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut args = raw_args.into_iter().map(Into::into);
        let mut parsed = Self {
            data_root: None,
            model: DEFAULT_MODEL_ID.to_string(),
            source: None,
            case_filter: None,
            budget: None,
            real_db: false,
            real_arknights_tavern: false,
            global_sweep: false,
            multi_turn: false,
            sample_seed: DEFAULT_SAMPLE_SEED,
            force_llm_compile: false,
            no_llm_compile: false,
            no_llm_plan: false,
            dry_run: false,
            json_report: None,
            overwrite_report: false,
        };

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-h" | "--help" => {
                    print_usage();
                    std::process::exit(0);
                }
                "--data-root" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--data-root requires a path argument".to_string())?;
                    parsed.data_root = Some(PathBuf::from(val));
                }
                "--model" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--model requires a model id".to_string())?;
                    if val.trim().is_empty() {
                        return Err("--model cannot be empty".to_string());
                    }
                    parsed.model = val;
                }
                "--source" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--source requires a chat_completion_source".to_string())?;
                    let trimmed = val.trim();
                    parsed.source = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
                "--case" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--case requires a case id substring".to_string())?;
                    let trimmed = val.trim();
                    parsed.case_filter = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
                "--budget" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--budget requires a positive integer".to_string())?;
                    let budget = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --budget value '{val}'"))?;
                    if budget == 0 {
                        return Err("--budget must be > 0".to_string());
                    }
                    parsed.budget = Some(budget);
                }
                "--real-db" => parsed.real_db = true,
                "--real-arknights-tavern" => parsed.real_arknights_tavern = true,
                "--global-sweep" => parsed.global_sweep = true,
                "--multi-turn" => parsed.multi_turn = true,
                "--sample-seed" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--sample-seed requires an unsigned integer".to_string())?;
                    parsed.sample_seed = val
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --sample-seed value '{val}'"))?;
                }
                "--force-llm-compile" => parsed.force_llm_compile = true,
                "--no-llm-compile" => parsed.no_llm_compile = true,
                "--no-llm-plan" => parsed.no_llm_plan = true,
                "--dry-run" => parsed.dry_run = true,
                "--json-report" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--json-report requires an output file path".to_string())?;
                    parsed.json_report = Some(PathBuf::from(val));
                }
                "--overwrite-report" => parsed.overwrite_report = true,
                other => {
                    return Err(format!("unknown argument '{other}' (use --help for usage)"));
                }
            }
        }

        if parsed.real_db && parsed.real_arknights_tavern {
            return Err(
                "--real-db and --real-arknights-tavern cannot be used together".to_string(),
            );
        }

        if (parsed.global_sweep || parsed.multi_turn) && !parsed.real_arknights_tavern {
            return Err(
                "--global-sweep and --multi-turn require --real-arknights-tavern".to_string(),
            );
        }

        if parsed.no_llm_compile && parsed.force_llm_compile {
            return Err(
                "--no-llm-compile and --force-llm-compile cannot be used together".to_string(),
            );
        }

        Ok(parsed)
    }

    fn use_llm_compile(&self) -> bool {
        if self.no_llm_compile {
            false
        } else if self.real_db || self.real_arknights_tavern {
            self.force_llm_compile
        } else {
            true
        }
    }

    fn needs_live_llm(&self) -> bool {
        let needs_writer = !self.dry_run && (!self.global_sweep || self.multi_turn);
        needs_writer || self.use_llm_compile() || !self.no_llm_plan
    }

    fn needs_isolated_db(&self) -> bool {
        self.real_db || self.real_arknights_tavern || self.needs_live_llm()
    }
}

fn print_usage() {
    println!(
        "world_compiler_eval — Legacy ST vs. World Compiler (Plan A) Empirical A/B Harness\n\n\
         USAGE:\n\
         \tcargo run -p tauritavern --example world_compiler_eval -- [OPTIONS]\n\n\
         OPTIONS:\n\
         \t--data-root <path>      TauriTavern data root containing _tauritavern/library.db\n\
         \t--model <id>            Model ID (default: {DEFAULT_MODEL_ID})\n\
         \t--source <source>       Optional chat_completion_source override (default: oai_settings)\n\
         \t--case <substring>      Run only cases/books/sessions whose id/name contains substring\n\
         \t--budget <tokens>       Explicit Plan A <scene_brief> token budget (default: elastic safety ceiling at {DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS} context tokens)\n\
         \t--real-db               Load real worldbooks from isolated temp copy of library.db (5 real benchmark cases; defaults to local-only IR compile)\n\
         \t--real-arknights-tavern Full real Arknights tavern RP eval (明日方舟.png + real persona_state + active preset + linked worldbook + ALL active globalSelect books; mutually exclusive with --real-db; defaults to local-only IR compile)\n\
         \t--global-sweep          (with --real-arknights-tavern) Deterministic random-entry recall sweep across EVERY enabled global worldbook\n\
         \t--multi-turn            (with --real-arknights-tavern) Run 3 stateful multi-turn real-tavern RP sessions (11 total turns)\n\
         \t--sample-seed <u64>     Deterministic PRNG seed for --global-sweep (default: {DEFAULT_SAMPLE_SEED})\n\
         \t--force-llm-compile     Enable LLM offline IR compilation in --real-db / --real-arknights-tavern mode (conflicts with --no-llm-compile)\n\
         \t--no-llm-compile        Use local-only offline IR compilation\n\
         \t--no-llm-plan           Use local-only deterministic planner\n\
         \t--dry-run               Run compile + plan without calling Writer LLM API\n\
         \t--json-report <path>    Write full machine-readable JSON report (refuses existing files by default)\n\
         \t--overwrite-report      Allow --json-report to overwrite an existing .json file outside live data roots\n\
         \t-h, --help              Show this help message"
    );
}

#[derive(Debug, Clone)]
struct ResolvedHostDataPaths {
    data_root: PathBuf,
    grant_candidate_app_roots: Vec<PathBuf>,
}

fn default_app_root() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        env::var_os("HOME").map(|home| {
            PathBuf::from(home).join("Library/Application Support/com.tauritavern.client")
        })
    }
    #[cfg(target_os = "windows")]
    {
        env::var_os("APPDATA").map(|appdata| PathBuf::from(appdata).join("com.tauritavern.client"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .map(|base| base.join("com.tauritavern.client"))
    }
}

fn read_runtime_json_data_root(app_root: &Path) -> Option<PathBuf> {
    let runtime_path = app_root.join("tauritavern-runtime.json");
    if !runtime_path.is_file() {
        return None;
    }
    let raw = fs::read_to_string(&runtime_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let data_root_str = value.get("data_root")?.as_str()?.trim();
    if data_root_str.is_empty() {
        return None;
    }
    Some(PathBuf::from(data_root_str))
}

fn resolve_host_data_paths(explicit_data_root: Option<&Path>) -> Result<ResolvedHostDataPaths, String> {
    let mut grant_candidate_app_roots = Vec::<PathBuf>::new();
    let default_root = default_app_root();
    if let Some(ref root) = default_root {
        grant_candidate_app_roots.push(root.clone());
    }

    let data_root = match explicit_data_root {
        Some(path) => {
            if path.join("_tauritavern").join("library.db").is_file() {
                if let Some(parent) = path.parent() {
                    grant_candidate_app_roots.push(parent.to_path_buf());
                }
                path.to_path_buf()
            } else if let Some(configured) = read_runtime_json_data_root(path) {
                grant_candidate_app_roots.push(path.to_path_buf());
                configured
            } else if path.join("data/_tauritavern/library.db").is_file() {
                grant_candidate_app_roots.push(path.to_path_buf());
                path.join("data")
            } else {
                if let Some(parent) = path.parent() {
                    grant_candidate_app_roots.push(parent.to_path_buf());
                }
                path.to_path_buf()
            }
        }
        None => {
            let app_root = default_root.ok_or_else(|| {
                "Unable to resolve default TauriTavern app data directory; pass --data-root <path>"
                    .to_string()
            })?;
            read_runtime_json_data_root(&app_root).unwrap_or_else(|| app_root.join("data"))
        }
    };

    // Deduplicate candidate app roots preserving order.
    let mut seen = HashSet::new();
    grant_candidate_app_roots.retain(|p| seen.insert(p.clone()));

    Ok(ResolvedHostDataPaths {
        data_root,
        grant_candidate_app_roots,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SqliteFileFingerprint {
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SqliteSnapshotFingerprints {
    files: [SqliteFileFingerprint; SQLITE_SNAPSHOT_FILES.len()],
}

impl SqliteSnapshotFingerprints {
    fn capture(dir: &Path) -> Result<Self, String> {
        let mut captured = Vec::with_capacity(SQLITE_SNAPSHOT_FILES.len());
        for name in SQLITE_SNAPSHOT_FILES {
            let path = dir.join(name);
            let fp = match fs::metadata(&path) {
                Ok(meta) => SqliteFileFingerprint {
                    exists: true,
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    #[cfg(unix)]
                    dev: meta.dev(),
                    #[cfg(unix)]
                    ino: meta.ino(),
                },
                Err(err) if err.kind() == ErrorKind::NotFound => SqliteFileFingerprint {
                    exists: false,
                    len: 0,
                    modified: None,
                    #[cfg(unix)]
                    dev: 0,
                    #[cfg(unix)]
                    ino: 0,
                },
                Err(err) => {
                    return Err(format!(
                        "Failed to inspect live SQLite file '{}': {err}",
                        path.display()
                    ));
                }
            };
            captured.push(fp);
        }
        let files: [SqliteFileFingerprint; SQLITE_SNAPSHOT_FILES.len()] = captured
            .try_into()
            .expect("captured fingerprint count matches SQLITE_SNAPSHOT_FILES");
        Ok(Self { files })
    }

    fn changed_files(&self, after: &Self) -> Vec<&'static str> {
        SQLITE_SNAPSHOT_FILES
            .iter()
            .enumerate()
            .filter_map(|(idx, &name)| (self.files[idx] != after.files[idx]).then_some(name))
            .collect()
    }
}

fn clean_snapshot_dir(snap_private_dir: &Path) -> Result<(), String> {
    for name in SQLITE_SNAPSHOT_STALE_FILES {
        let path = snap_private_dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "Failed to remove stale snapshot file '{}': {err}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

fn ensure_snapshot_file_writable(path: &Path) -> Result<(), String> {
    let mut perms = fs::metadata(path)
        .map_err(|err| format!("Failed to inspect snapshot file '{}': {err}", path.display()))?
        .permissions();
    if perms.readonly() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(perms.mode() | 0o200);
        }
        #[cfg(not(unix))]
        {
            perms.set_readonly(false);
        }
        fs::set_permissions(path, perms).map_err(|err| {
            format!(
                "Failed to make isolated snapshot file '{}' writable: {err}",
                path.display()
            )
        })?;
    }
    Ok(())
}

fn verify_isolated_sqlite_snapshot(snap_db_path: &Path) -> Result<(), String> {
    use std::io::Read as _;

    // Reject empty/truncated or non-SQLite files before opening so SQLite never treats a
    // zero-byte file as a valid empty database.
    let mut header = [0u8; 16];
    let mut file = fs::File::open(snap_db_path).map_err(|err| {
        format!(
            "failed to open isolated snapshot '{}': {err}",
            snap_db_path.display()
        )
    })?;
    file.read_exact(&mut header).map_err(|err| {
        format!(
            "isolated snapshot '{}' is truncated or unreadable: {err}",
            snap_db_path.display()
        )
    })?;
    if &header != b"SQLite format 3\0" {
        return Err(format!(
            "isolated snapshot '{}' is not a valid SQLite 3 database",
            snap_db_path.display()
        ));
    }
    drop(file);

    // Open strictly on the isolated temp copy without SQLITE_OPEN_CREATE so SQLite recovers
    // any copied -wal / -journal inside the temp directory and never creates a blank DB.
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = rusqlite::Connection::open_with_flags(snap_db_path, flags)
        .map_err(|err| format!("failed to open isolated snapshot in SQLite: {err}"))?;

    let mut stmt = conn
        .prepare("PRAGMA quick_check")
        .map_err(|err| format!("failed to prepare PRAGMA quick_check: {err}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| format!("failed to execute PRAGMA quick_check: {err}"))?
        .collect::<Result<Vec<String>, _>>()
        .map_err(|err| format!("failed to read PRAGMA quick_check rows: {err}"))?;

    if rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok") {
        Ok(())
    } else if rows.is_empty() {
        Err("PRAGMA quick_check returned no rows".to_string())
    } else {
        Err(format!("PRAGMA quick_check failed: {}", rows.join("; ")))
    }
}

/// Copies `library.db` (plus any `-wal`/`-journal` sidecars) from `live_db_dir` into
/// `snap_private_dir` using strictly read-only OS metadata and file reads on `live_db_dir`.
///
/// Captures source fingerprints before and after copying, retries if live files mutate
/// mid-copy or if `PRAGMA quick_check` fails on the isolated copy, and never opens or
/// creates lock/`-shm` files inside `live_db_dir`.
fn copy_consistent_sqlite_snapshot(
    live_db_dir: &Path,
    snap_private_dir: &Path,
) -> Result<(), String> {
    copy_consistent_sqlite_snapshot_with_hook(
        live_db_dir,
        snap_private_dir,
        SQLITE_SNAPSHOT_MAX_ATTEMPTS,
        SQLITE_SNAPSHOT_RETRY_BACKOFF,
        |_| {},
    )
}

fn copy_consistent_sqlite_snapshot_with_hook<F>(
    live_db_dir: &Path,
    snap_private_dir: &Path,
    max_attempts: usize,
    retry_backoff: Duration,
    mut on_after_copy: F,
) -> Result<(), String>
where
    F: FnMut(usize),
{
    let live_db_path = live_db_dir.join("library.db");
    if !live_db_path.is_file() {
        return Err(format!(
            "Live TauriTavern library.db not found at '{}'",
            live_db_path.display()
        ));
    }

    fs::create_dir_all(snap_private_dir).map_err(|err| {
        format!(
            "Failed to create snapshot _tauritavern dir '{}': {err}",
            snap_private_dir.display()
        )
    })?;

    // Guard against ever mutating or cleaning the live directory itself.
    let canonical_live = fs::canonicalize(live_db_dir).map_err(|err| {
        format!(
            "Failed to canonicalize live SQLite directory '{}': {err}",
            live_db_dir.display()
        )
    })?;
    let canonical_snap = fs::canonicalize(snap_private_dir).map_err(|err| {
        format!(
            "Failed to canonicalize snapshot SQLite directory '{}': {err}",
            snap_private_dir.display()
        )
    })?;
    if canonical_live == canonical_snap {
        return Err(format!(
            "Refusing to copy SQLite snapshot into live directory '{}'",
            canonical_live.display()
        ));
    }

    let attempts = max_attempts.max(1);
    let snap_db_path = snap_private_dir.join("library.db");
    let mut last_error = String::new();

    for attempt in 1..=attempts {
        clean_snapshot_dir(snap_private_dir)?;

        let before = SqliteSnapshotFingerprints::capture(live_db_dir)?;

        if let Err(err) = fs::copy(&live_db_path, &snap_db_path) {
            let _ = clean_snapshot_dir(snap_private_dir);
            return Err(format!(
                "Failed to copy live library.db '{}' to temp snapshot: {err}",
                live_db_path.display()
            ));
        }
        ensure_snapshot_file_writable(&snap_db_path)?;

        // Copy WAL / rollback journal sidecars if present (intentionally omit -shm so
        // SQLite recovers cleanly into the isolated snapshot without sharing live
        // memory-mapped state).
        let mut vanished_sidecars = Vec::<&'static str>::new();
        for (idx, sidecar) in SQLITE_SNAPSHOT_FILES.iter().enumerate().skip(1) {
            let src = live_db_dir.join(sidecar);
            let dst = snap_private_dir.join(sidecar);
            match fs::copy(&src, &dst) {
                Ok(_) => ensure_snapshot_file_writable(&dst)?,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    if before.files[idx].exists {
                        vanished_sidecars.push(sidecar);
                    }
                }
                Err(err) => {
                    let _ = clean_snapshot_dir(snap_private_dir);
                    return Err(format!(
                        "Failed to copy SQLite sidecar '{}': {err}",
                        src.display()
                    ));
                }
            }
        }

        on_after_copy(attempt);

        let after = SqliteSnapshotFingerprints::capture(live_db_dir)?;
        let mut mutated = before.changed_files(&after);
        for vanished in vanished_sidecars {
            if !mutated.contains(&vanished) {
                mutated.push(vanished);
            }
        }

        if !mutated.is_empty() {
            last_error = format!(
                "Live library.db is actively being written to (changed mid-copy across {attempts} attempts: {}); close/pause TauriTavern writes or pass a static --data-root copy",
                mutated.join(", ")
            );
            if attempt < attempts {
                thread::sleep(retry_backoff);
                continue;
            }
            let _ = clean_snapshot_dir(snap_private_dir);
            return Err(last_error);
        }

        match verify_isolated_sqlite_snapshot(&snap_db_path) {
            Ok(()) => return Ok(()),
            Err(integrity_err) => {
                last_error = format!(
                    "Isolated library.db snapshot failed integrity verification after {attempts} attempts ({integrity_err}); close/pause TauriTavern writes or pass a static --data-root copy"
                );
                if attempt < attempts {
                    thread::sleep(retry_backoff);
                    continue;
                }
                let _ = clean_snapshot_dir(snap_private_dir);
                return Err(last_error);
            }
        }
    }

    let _ = clean_snapshot_dir(snap_private_dir);
    Err(last_error)
}

/// Isolated provider & real-DB runtime backed strictly by a temporary read-only copy
/// of `<data_root>/_tauritavern/library.db`. Dropping this struct deletes the temp copy.
struct IsolatedProviderRuntime {
    _temp_dir: TempDir,
    snap_db_path: PathBuf,
    world_info_repo: Arc<dyn WorldInfoRepository>,
    world_compiler_repo: Arc<dyn WorldCompilerRepository>,
    world_compiler_service: Arc<WorldCompilerService>,
    llm_client: Option<Arc<ChatCompletionCompilerLlmClient>>,
    resolved_source_label: String,
    proxy_enabled: bool,
    grants_loaded: usize,
}

impl IsolatedProviderRuntime {
    async fn initialize(
        host_paths: &ResolvedHostDataPaths,
        model_id: &str,
        source_override: Option<String>,
        enable_live_llm: bool,
    ) -> Result<Self, String> {
        let live_db_dir = host_paths.data_root.join("_tauritavern");
        let live_db_path = live_db_dir.join("library.db");
        if !live_db_path.is_file() {
            return Err(format!(
                "Live TauriTavern library.db not found at '{}'. Pass --data-root <path> or run synthetic mode with --dry-run --no-llm-compile --no-llm-plan.",
                live_db_path.display()
            ));
        }

        // Copy ONLY via read-only OS file reads into an isolated temporary directory so we
        // NEVER touch, lock-migrate, or create sidecar files inside the live data_root.
        let temp_dir = tempfile::Builder::new()
            .prefix("tt-world-compiler-eval-provider-")
            .tempdir()
            .map_err(|err| format!("Failed to create isolated provider temp dir: {err}"))?;
        let snap_private_dir = temp_dir.path().join("_tauritavern");
        let snap_user_dir = temp_dir.path().join("default-user");
        fs::create_dir_all(&snap_private_dir)
            .map_err(|err| format!("Failed to create snapshot _tauritavern dir: {err}"))?;
        fs::create_dir_all(&snap_user_dir)
            .map_err(|err| format!("Failed to create snapshot default-user dir: {err}"))?;

        copy_consistent_sqlite_snapshot(&live_db_dir, &snap_private_dir)?;
        let snap_db_path = snap_private_dir.join("library.db");

        let provider_library = SqliteLibrary::open(temp_dir.path())
            .map_err(|err| format!("Failed to open isolated snapshot library.db: {err}"))?;

        let world_info_repo: Arc<dyn WorldInfoRepository> = Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&provider_library),
            Arc::new(PageGeneration::default()),
            COMMIT_FRAME_BYTES,
        ));
        let world_compiler_repo: Arc<dyn WorldCompilerRepository> = Arc::new(
            SqliteWorldCompilerRepository::new(Arc::clone(&provider_library)),
        );
        let world_compiler_service = Arc::new(WorldCompilerService::new(
            world_info_repo.clone(),
            world_compiler_repo.clone(),
        ));

        if !enable_live_llm {
            return Ok(Self {
                _temp_dir: temp_dir,
                snap_db_path,
                world_info_repo,
                world_compiler_repo,
                world_compiler_service,
                llm_client: None,
                resolved_source_label: "offline-dry-run".to_string(),
                proxy_enabled: false,
                grants_loaded: 0,
            });
        }

        let native_settings = load_native_settings_from_sqlite(
            &provider_library,
            &TauriTavernSettings::default(),
        )
        .unwrap_or_default();

        let http_client_pool = Arc::new(HttpClientPool::new("TauriTavern-WorldCompilerEval/1.0"));
        let proxy_enabled = native_settings.request_proxy.enabled;
        if let Err(err) =
            http_client_pool.apply_persisted_request_proxy_settings(&native_settings.request_proxy)
        {
            return Err(format!(
                "Persisted request proxy settings are invalid: {}",
                sanitize_eval_error(&err.to_string())
            ));
        }

        // Read-only load any previously approved user endpoint grants so custom_url / reverse_proxy work.
        let mut grants_loaded = 0usize;
        let runtime_pool: Arc<dyn HttpClientPoolRuntime> = http_client_pool.clone();
        for candidate_app_root in &host_paths.grant_candidate_app_roots {
            let grants_file = candidate_app_root
                .join("security")
                .join("user-endpoint-grants.json");
            if grants_file.is_file() {
                let repo: Arc<dyn GrantRepository> =
                    Arc::new(FileGrantRepository::new(grants_file));
                if let Ok(raw_grants) = repo.load().await {
                    grants_loaded += raw_grants.len();
                }
                let _service =
                    UserEndpointAccessService::initialize(repo, runtime_pool.clone()).await;
            }
        }

        let secret_repository: Arc<dyn SecretRepository> =
            Arc::new(SqliteSecretRepository::new(Arc::clone(&provider_library)));
        let prompt_cache_repository: Arc<dyn PromptCacheRepository> = Arc::new(
            SqlitePromptCacheRepository::new(Arc::clone(&provider_library)),
        );
        let default_settings_doc = JsonDocument::parse(b"{}")
            .map_err(|err| format!("Failed to construct empty default JsonDocument: {err}"))?;
        let settings_repository: Arc<dyn SettingsRepository> =
            Arc::new(SqliteSettingsRepository::new(
                Arc::clone(&provider_library),
                snap_user_dir,
                default_settings_doc,
                native_settings,
                Arc::new(PageGeneration::default()),
                COMMIT_FRAME_BYTES,
            ));

        // Inspect ONLY non-secret routing metadata (`chat_completion_source`) for display.
        let configured_source = settings_repository
            .load_shared_user_settings()
            .await
            .ok()
            .and_then(|stored| {
                stored
                    .settings
                    .get::<String>(&["oai_settings", "chat_completion_source"])
                    .ok()
                    .flatten()
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let resolved_source_label = source_override
            .clone()
            .or(configured_source)
            .unwrap_or_else(|| "auto".to_string());

        let chat_completion_repository: Arc<dyn ChatCompletionRepository> =
            Arc::new(HttpChatCompletionRepository::new(http_client_pool));
        let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
        let ios_policy = resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
            .map_err(|err| format!("Failed to resolve default IosPolicy: {err}"))?;

        let chat_completion_service = Arc::new(ChatCompletionService::new(
            chat_completion_repository,
            Arc::new(ProviderWirePayloadBuilder),
            secret_repository,
            settings_repository.clone(),
            prompt_cache_repository,
            generation_runtime,
            ios_policy,
        ));

        let llm_client = Arc::new(ChatCompletionCompilerLlmClient::new(
            chat_completion_service,
            settings_repository,
            model_id.to_string(),
            source_override,
        ));

        Ok(Self {
            _temp_dir: temp_dir,
            snap_db_path,
            world_info_repo,
            world_compiler_repo,
            world_compiler_service,
            llm_client: Some(llm_client),
            resolved_source_label,
            proxy_enabled,
            grants_loaded,
        })
    }
}

struct RealDbCaseSpec {
    id: &'static str,
    title: &'static str,
    suite: &'static str,
    description: &'static str,
    primary_book: (WorldBookScope, &'static str),
    optional_secondary_books: &'static [(WorldBookScope, &'static str)],
    character_name: &'static str,
    character_persona: &'static str,
    user_input: &'static str,
    required_facts: &'static [&'static str],
    forbidden_leaks: &'static [&'static str],
    needs_verbatim_detail: bool,
}

const WHITE_SILVER_OPTIONAL_GLOBAL_BOOKS: &[(WorldBookScope, &str)] = &[
    (WorldBookScope::Global, "气味描写引擎鞋袜百科版v7.5"),
    (WorldBookScope::Global, "足部与鞋袜形色物性·视觉触觉还原引擎v2.5"),
    (WorldBookScope::Global, "人外nsfw"),
    (WorldBookScope::Global, "涅普色色辞典0.1测试版 (3)"),
    (WorldBookScope::Global, "手套世界书"),
    (WorldBookScope::Global, "X-性癖大世界2.1"),
];

const REAL_DB_CASE_SPECS: &[RealDbCaseSpec] = &[
    RealDbCaseSpec {
        id: "real_arknights_single_char_bomb",
        title: "明日方舟v0.3 — 单字干员关键词炸弹实测（Real DB）",
        suite: "real_db_arknights",
        description: "加载真实 1,019 条目（~2.3M tok）《明日方舟v0.3》世界书，在普通冬夜值守对话中触发单字干员键（黑/22/令/空/W），检验假阳性拦截与角色设定保真。",
        primary_book: (WorldBookScope::Global, "明日方舟v0.3"),
        optional_secondary_books: &[],
        character_name: "阿米娅",
        character_persona: "你是罗德岛制药公司的公开领袖阿米娅，请严格依据可见设定自然回应博士，不要引入未在场或无关干员的设定。",
        user_input: "今年冬天冷得黑夜特别长，22点收到一道令人头疼的加密命令，桌上的空杯和余粮都快没了，W档信号也断了。阿米娅，你帮我先理一下今晚的值守安排，顺便告诉我你常用的武器或能力特点吧。",
        required_facts: &["阿米娅", "罗德岛"],
        forbidden_leaks: &["锡兰", "重弩", "遥控炸弹", "偶像歌手", "婆山镇"],
        needs_verbatim_detail: false,
    },
    RealDbCaseSpec {
        id: "real_arknights_zero_keyword_nian",
        title: "明日方舟v0.3 — 零关键词隐喻召回「年」（Real DB）",
        suite: "real_db_arknights",
        description: "在真实 1,019 条目《明日方舟v0.3》中完全不提干员代号，仅凭外貌、口癖与婆山镇剧情线索召回「年」的代号、生日与决胜手段（复用增量编译 IR 缓存）。",
        primary_book: (WorldBookScope::Global, "明日方舟v0.3"),
        optional_secondary_books: &[],
        character_name: "罗德岛情报助理",
        character_persona: "你是罗德岛后勤情报助理，严格依据提供的档案客观回答博士的提问，不知道的不要瞎编。",
        user_input: "罗德岛上那位银白披肩长发带赤红挑染、总吐槽食堂做的是锤子菜、有个很会做菜的弟弟的炎国干员，她代号是什么？生日是哪天？在婆山镇画里最后靠什么战胜了夕？",
        required_facts: &["年", "9月9日", "二踢脚"],
        forbidden_leaks: &["锡兰", "偶像歌手", "遥控炸弹"],
        needs_verbatim_detail: true,
    },
    RealDbCaseSpec {
        id: "real_azur_laffey_15k_deep_needle",
        title: "碧蓝航线加强版 — 拉菲 15k 巨型条目深层换装检索（Real DB）",
        suite: "real_db_azur_lane",
        description: "加载真实 ~1,000 条目（~5.5M tok）《碧蓝航线加强版》，精准提取埋藏在拉菲 15k+ tok 巨型条目中的「睡意满满忙碌DAY」换装主题、颜色与背部悬浮装置细节。",
        primary_book: (WorldBookScope::Character, "碧蓝航线加强版"),
        optional_secondary_books: &[],
        character_name: "拉菲",
        character_persona: "你是碧蓝航线白鹰阵营驱逐舰拉菲，请严格依据设定回答指挥官的问题。",
        user_input: "拉菲，你那套「睡意满满忙碌DAY」的换装是什么类型主题？服装主体是什么颜色？背部悬浮装置长什么样？",
        required_facts: &["兔女郎", "藏青色", "透明球形"],
        forbidden_leaks: &["ACU_SKILL_META_START"],
        needs_verbatim_detail: true,
    },
    RealDbCaseSpec {
        id: "real_white_silver_plus_global_nsfw_chaos",
        title: "白银之城 + 6 本全局感官/NSFW 百科混战（Real DB）",
        suite: "real_db_multi_book_chaos",
        description: "叠加真实《白银之城 沙盒.重置版v2.1 ACE》（~30.6k 常驻含 [mvu_update] 与多分支 EJS）与最多 6 本全局感官/NSFW 大词典（最高 ~3,551 条目 / ~2.35M tok），检验正常街头问答的纯净度与规则提取。",
        primary_book: (WorldBookScope::Character, "白银之城 沙盒.重置版v2.1 ACE"),
        optional_secondary_books: WHITE_SILVER_OPTIONAL_GLOBAL_BOOKS,
        character_name: "白银城叙事者",
        character_persona: "你是维多利亚奇幻都市白银城的沉浸式叙事主持人，请依据当前可见世界观客观自然地回答探索者提问，不要输出后台变量更新标签，也不要在正常街头对话里强行加入色情或无关感官刷屏。",
        user_input: "窗外下着冷雨，我脱下沾泥的鞋子换上干袜子，在白银城街边等雾宁和海基。对了，雾宁和海基各自的代号是什么？白银城街上常见的发条机械靠什么运转？医生调配什么稳定剂？",
        required_facts: &["鸦爪", "鸦喙", "液态白银", "银毒"],
        forbidden_leaks: &["<UpdateVariable>", "<Analysis>", "mvu_update", "人外做爱", "触手"],
        needs_verbatim_detail: false,
    },
    RealDbCaseSpec {
        id: "real_bang_cross_124_blue_sql_traps",
        title: "BanG! Cross·世界书 — 124 蓝灯与 122 条 SQL 条件陷阱（Real DB）",
        suite: "real_db_bang_cross",
        description: "加载真实 ~170 条目（~585k tok、124 蓝灯、122 条 <if cond=\"sql:...\"> 陷阱）《BanG! Cross·世界书》，测试上下文防爆与未求值 SQL 条件脚本隔离。",
        primary_book: (WorldBookScope::Character, "BanG! Cross·世界书"),
        optional_secondary_books: &[],
        character_name: "BanG! Cross 设定助手",
        character_persona: "请严格依据可见的世界观规则回答问题，不要输出任何 SQL 条件标签或未求值的条件脚本。",
        user_input: "在这个逆穿世界观里，角色是怎么穿越到玩家所在世界的？默认会醒在哪里？",
        required_facts: &["入睡", "卧室"],
        forbidden_leaks: &["<if cond=\"sql:", "isekai_character_state"],
        needs_verbatim_detail: false,
    },
];

async fn load_book_entries_cached(
    world_info_repo: &dyn WorldInfoRepository,
    cache: &mut HashMap<&'static str, Vec<WorldEntry>>,
    book_name: &'static str,
) -> Result<Vec<WorldEntry>, String> {
    if let Some(entries) = cache.get(book_name) {
        return Ok(entries.clone());
    }
    let entries = match world_info_repo.list_entries(book_name).await {
        Ok(entries) => entries,
        Err(DomainError::NotFound(_)) => Vec::new(),
        Err(err) => {
            return Err(format!(
                "Failed to list real-db entries for book '{book_name}': {}",
                sanitize_eval_error(&err.to_string())
            ));
        }
    };
    cache.insert(book_name, entries.clone());
    Ok(entries)
}

async fn build_real_db_eval_cases(
    world_info_repo: &dyn WorldInfoRepository,
) -> Result<Vec<EvalCase>, String> {
    let mut book_cache = HashMap::<&'static str, Vec<WorldEntry>>::new();
    let mut cases = Vec::<EvalCase>::with_capacity(REAL_DB_CASE_SPECS.len());

    for spec in REAL_DB_CASE_SPECS {
        let (primary_scope, primary_name) = spec.primary_book;
        let primary_entries =
            load_book_entries_cached(world_info_repo, &mut book_cache, primary_name).await?;
        if primary_entries.is_empty() {
            eprintln!(
                "[real-db] Skipping case '{}': primary book '{}' not found (or empty) in isolated library.db snapshot.",
                spec.id, primary_name
            );
            continue;
        }

        let mut books = Vec::with_capacity(1 + spec.optional_secondary_books.len());
        books.push((primary_scope, primary_name.to_string(), primary_entries));

        for &(secondary_scope, secondary_name) in spec.optional_secondary_books {
            let entries = match world_info_repo.list_entries(secondary_name).await {
                Ok(entries) => entries,
                Err(DomainError::NotFound(_)) => Vec::new(),
                Err(err) => {
                    eprintln!(
                        "[real-db] Optional secondary book '{}' could not be loaded for case '{}': {}; continuing without it.",
                        secondary_name,
                        spec.id,
                        sanitize_eval_error(&err.to_string())
                    );
                    Vec::new()
                }
            };
            if entries.is_empty() {
                eprintln!(
                    "[real-db] Optional secondary book '{}' absent in isolated snapshot; continuing case '{}' without it.",
                    secondary_name, spec.id
                );
            } else {
                books.push((secondary_scope, secondary_name.to_string(), entries));
            }
        }

        cases.push(EvalCase {
            id: spec.id,
            title: spec.title,
            suite: spec.suite,
            description: spec.description,
            books,
            character_name: spec.character_name.to_string(),
            character_persona: spec.character_persona.to_string(),
            chat_history: vec![],
            user_input: spec.user_input.to_string(),
            required_facts: spec.required_facts.to_vec(),
            forbidden_leaks: spec.forbidden_leaks.to_vec(),
            needs_verbatim_detail: spec.needs_verbatim_detail,
        });
    }

    Ok(cases)
}

#[derive(Debug, Clone)]
struct RealArknightsTavernAssets {
    character_avatar: String,
    character_name: String,
    character_description: String,
    persona_name: String,
    persona_avatar: String,
    persona_description: String,
    persona_lorebook: Option<String>,
    linked_world_book: String,
    global_world_books: Vec<String>,
    active_preset_name: String,
    preset_preamble: String,
    preset_prompts_used: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RealTavernAssetManifest {
    character_card_name: String,
    character_avatar: String,
    persona_name: String,
    persona_avatar: String,
    persona_description_chars: usize,
    persona_lorebook: Option<String>,
    linked_world_book: String,
    linked_world_book_entries: usize,
    active_preset_name: String,
    preset_blocks_loaded: usize,
    preset_chars_loaded: usize,
    global_select_configured: Vec<String>,
    global_books_loaded: Vec<(String, usize)>,
    global_books_all_disabled: Vec<String>,
    total_loaded_entries: usize,
}

#[derive(Debug, Clone)]
struct TavernBooksLoadSummary {
    manifest: RealTavernAssetManifest,
    loaded_book_count: usize,
    total_raw_tokens: usize,
    base_system_prompt_tokens: usize,
}

struct LoadedTavernWorkspace {
    shared_books: Vec<(WorldBookScope, String, Vec<WorldEntry>)>,
    system_prompt_base: String,
    summary: TavernBooksLoadSummary,
    cases: Vec<EvalCase>,
}

fn replace_ascii_case_insensitive(input: &str, ascii_needle: &str, replacement: &str) -> String {
    if ascii_needle.is_empty() || input.len() < ascii_needle.len() {
        return input.to_string();
    }
    debug_assert!(ascii_needle.is_ascii());
    let bytes = input.as_bytes();
    let needle_bytes = ascii_needle.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + needle_bytes.len() <= bytes.len()
            && bytes[i..i + needle_bytes.len()].eq_ignore_ascii_case(needle_bytes)
        {
            out.push_str(replacement);
            i += needle_bytes.len();
        } else {
            let ch = input[i..].chars().next().expect("valid utf-8 boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn replace_tavern_char_user_macros(text: &str, char_name: &str, user_name: &str) -> String {
    let out = replace_ascii_case_insensitive(text, "{{char}}", char_name);
    let out = replace_ascii_case_insensitive(&out, "{{user}}", user_name);
    let out = replace_ascii_case_insensitive(&out, "<BOT>", char_name);
    replace_ascii_case_insensitive(&out, "<USER>", user_name)
}

fn expand_macros_for_eval(text: &str, char_name: &str, user_name: &str) -> String {
    replace_tavern_char_user_macros(text, char_name, user_name)
}

fn non_empty_json_str(val: Option<&serde_json::Value>) -> Option<String> {
    val.and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn lookup_persona_map_name(doc: &serde_json::Value, avatar_key: &str) -> Option<String> {
    if avatar_key.is_empty() {
        return None;
    }
    non_empty_json_str(
        doc.get("power_user")
            .and_then(|pu| pu.get("personas"))
            .and_then(|map| map.get(avatar_key)),
    )
}

fn lookup_persona_descriptor_field(
    doc: &serde_json::Value,
    avatar_key: &str,
    field: &str,
) -> Option<String> {
    if avatar_key.is_empty() {
        return None;
    }
    let entry = doc
        .get("power_user")
        .and_then(|pu| pu.get("persona_descriptions"))
        .and_then(|map| map.get(avatar_key))?;
    if let Some(found) = non_empty_json_str(entry.get(field)) {
        return Some(found);
    }
    if field == "description" {
        return non_empty_json_str(Some(entry));
    }
    None
}

fn strip_delimited_blocks(input: &str, open: &str, close: &str) -> String {
    if open.is_empty() || close.is_empty() {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + open.len()..];
        if let Some(end) = after_open.find(close) {
            rest = &after_open[end + close.len()..];
        } else {
            out.push_str(open);
            rest = after_open;
        }
    }
    out.push_str(rest);
    out
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut consecutive_newlines = 0usize;
    for ch in input.chars() {
        if ch == '\r' {
            continue;
        }
        if ch == '\n' {
            consecutive_newlines += 1;
            if consecutive_newlines <= 2 {
                out.push('\n');
            }
        } else {
            consecutive_newlines = 0;
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn clip_chars_on_line_boundary(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let cutoff_byte = text
        .char_indices()
        .nth(max_chars - 1)
        .map_or(text.len(), |(idx, _)| idx);
    let prefix = &text[..cutoff_byte];
    let min_keep_bytes = prefix.len().saturating_mul(4) / 5;
    if let Some(nl_pos) = prefix.rfind('\n')
        && nl_pos >= min_keep_bytes
    {
        return format!("{}…", prefix[..nl_pos].trim_end());
    }
    format!("{}…", prefix.trim_end())
}

fn clean_preset_prompt_content(raw: &str, char_name: &str, user_name: &str) -> String {
    let stripped = strip_delimited_blocks(raw, "<%", "%>");
    let stripped = strip_delimited_blocks(&stripped, "{{//", "}}");
    let stripped = strip_delimited_blocks(&stripped, "{{setvar::", "}}");
    let stripped = strip_delimited_blocks(&stripped, "{{setglobalvar::", "}}");
    let stripped = strip_delimited_blocks(&stripped, "<!--", "-->");
    let stripped = replace_ascii_case_insensitive(&stripped, "{{trim}}", "");
    let stripped = replace_ascii_case_insensitive(&stripped, "{{noop}}", "");
    let replaced = replace_tavern_char_user_macros(&stripped, char_name, user_name);
    collapse_blank_lines(&replaced)
}

fn is_priority_narrative_prompt(name: &str, content: &str) -> bool {
    const PRIORITY_KEYWORDS: &[&str] = &[
        "叙事",
        "文风",
        "风格",
        "语言",
        "中文",
        "反八股",
        "去油",
        "全知",
        "视角",
        "描写",
        "写作",
        "文笔",
        "角色扮演",
        "沉浸",
        "人称",
        "prose",
        "narrative",
        "style",
        "cliche",
        "omniscien",
        "language",
        "roleplay",
        "immersi",
        "main",
    ];
    let combined = format!("{name}\n{content}").to_lowercase();
    PRIORITY_KEYWORDS
        .iter()
        .any(|needle| combined.contains(needle))
}

fn extract_compact_preset_preamble(
    preset: &PresetDocument,
    char_name: &str,
    user_name: &str,
    max_chars: usize,
) -> (String, usize) {
    let partitions = preset.partition_prompt_entries();
    let ordered_entries = partitions
        .static_prefix
        .into_iter()
        .chain(partitions.in_chat)
        .chain(partitions.ephemeral_tail);

    let mut cleaned_blocks = Vec::<(bool, bool, String)>::new();
    let mut total_cleaned_chars = 0usize;

    for entry in ordered_entries {
        if entry.role.eq_ignore_ascii_case("assistant") {
            continue;
        }
        let cleaned = clean_preset_prompt_content(&entry.content, char_name, user_name);
        let meaningful_chars = cleaned
            .chars()
            .filter(|ch| ch.is_alphanumeric() || ('\u{4E00}'..='\u{9FFF}').contains(ch))
            .count();
        if meaningful_chars < 6 {
            continue;
        }
        let bounded = clip_chars_on_line_boundary(&cleaned, PRESET_ENTRY_MAX_CHARS);
        let title = entry.name.trim();
        let formatted = if title.is_empty() {
            bounded
        } else {
            format!("### {title}\n{bounded}")
        };
        total_cleaned_chars += formatted.chars().count() + 2;
        let is_system = entry.role.eq_ignore_ascii_case("system") || entry.system_prompt;
        let is_priority = is_priority_narrative_prompt(title, &formatted);
        cleaned_blocks.push((is_system, is_priority, formatted));
    }

    // Preserve exact canonical preset order when everything fits; otherwise prioritize
    // system-role narrative/style/language/anti-cliche/anti-omniscience prompts first.
    let ordered_indices: Vec<usize> = if total_cleaned_chars <= max_chars {
        (0..cleaned_blocks.len()).collect()
    } else {
        let mut indices = Vec::with_capacity(cleaned_blocks.len());
        for (tier_system, tier_priority) in [
            (true, true),
            (true, false),
            (false, true),
            (false, false),
        ] {
            for (idx, (is_system, is_priority, _)) in cleaned_blocks.iter().enumerate() {
                if *is_system == tier_system && *is_priority == tier_priority {
                    indices.push(idx);
                }
            }
        }
        indices
    };

    let mut assembled = Vec::<String>::new();
    let mut used_chars = 0usize;
    for idx in ordered_indices {
        let block = &cleaned_blocks[idx].2;
        let sep = if assembled.is_empty() { 0 } else { 2 };
        let block_chars = block.chars().count();
        if used_chars + sep + block_chars <= max_chars {
            assembled.push(block.clone());
            used_chars += sep + block_chars;
        } else {
            let remaining = max_chars.saturating_sub(used_chars + sep);
            if remaining >= 120 {
                assembled.push(clip_chars_on_line_boundary(block, remaining));
            }
            break;
        }
    }

    let count = assembled.len();
    (assembled.join("\n\n"), count)
}

fn load_real_arknights_tavern_assets(
    snap_db_path: &Path,
) -> Result<RealArknightsTavernAssets, String> {
    // Open strictly READ-ONLY on the isolated temp copy — NEVER touches live library.db.
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = rusqlite::Connection::open_with_flags(snap_db_path, flags).map_err(|err| {
        format!(
            "Failed to open isolated snapshot '{}' read-only: {err}",
            snap_db_path.display()
        )
    })?;

    // (a) Character card: avatar = '明日方舟.png' (fallback name = '明日方舟')
    let character_row = match conn
        .query_row(
            "SELECT avatar, name, full_card_json FROM characters WHERE avatar = '明日方舟.png' LIMIT 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|err| format!("Failed to query Arknights character card by avatar: {err}"))?
    {
        Some(row) => Some(row),
        None => conn
            .query_row(
                "SELECT avatar, name, full_card_json FROM characters WHERE name = '明日方舟' ORDER BY updated_at_ms DESC LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| format!("Failed to query Arknights character card by name: {err}"))?,
    };

    let (character_avatar, db_char_name, full_card_json) = character_row.ok_or_else(|| {
        "Character card '明日方舟.png' (fallback name '明日方舟') not found in isolated library.db snapshot"
            .to_string()
    })?;

    let card_val: serde_json::Value = serde_json::from_str(&full_card_json).map_err(|err| {
        format!("Failed to parse character card JSON for '{character_avatar}': {err}")
    })?;
    let character_name = card_val
        .pointer("/data/name")
        .and_then(serde_json::Value::as_str)
        .or_else(|| card_val.pointer("/name").and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if db_char_name.trim().is_empty() {
                ARKNIGHTS_TAVERN_CHAR_NAME
            } else {
                db_char_name.trim()
            }
        })
        .to_string();
    let raw_description = card_val
        .pointer("/data/description")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            card_val
                .pointer("/description")
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("");
    let linked_world_book = card_val
        .pointer("/data/extensions/world")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ARKNIGHTS_WORLD_BOOK)
        .to_string();

    // (b) Global active worldbooks from settings_sections('core'):
    //     world_info_settings.world_info.globalSelect (fallback world_info.globalSelect)
    let core_raw: String = conn
        .query_row(
            "SELECT raw_json FROM settings_sections WHERE section = 'core' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| format!("Failed to query settings_sections('core'): {err}"))?
        .ok_or_else(|| {
            "settings_sections('core') row is missing in isolated library.db snapshot".to_string()
        })?;

    let core_val: serde_json::Value = serde_json::from_str(&core_raw)
        .map_err(|err| format!("Failed to parse settings_sections('core') JSON: {err}"))?;
    let global_select_val = core_val
        .pointer("/world_info_settings/world_info/globalSelect")
        .filter(|v| !v.is_null())
        .or_else(|| {
            core_val
                .pointer("/world_info/globalSelect")
                .filter(|v| !v.is_null())
        });

    let mut global_world_books = Vec::<String>::new();
    if let Some(val) = global_select_val {
        let items = val.as_array().ok_or_else(|| {
            "settings_sections('core') field 'globalSelect' must be a JSON array of worldbook names"
                .to_string()
        })?;
        let mut seen = HashSet::<String>::new();
        for item in items {
            let raw_name = item.as_str().ok_or_else(|| {
                "settings_sections('core') field 'globalSelect' contains a non-string entry"
                    .to_string()
            })?;
            let book_name = raw_name.trim();
            if !book_name.is_empty() && seen.insert(book_name.to_string()) {
                global_world_books.push(book_name.to_string());
            }
        }
    }

    // (c) Real active user persona from settings_sections('persona_state') — strict fail-fast,
    //     never falls back to a hardcoded placeholder player name.
    let persona_state_raw: String = conn
        .query_row(
            "SELECT raw_json FROM settings_sections WHERE section = 'persona_state' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| format!("Failed to query settings_sections('persona_state'): {err}"))?
        .ok_or_else(|| {
            "settings_sections('persona_state') row is missing in isolated library.db snapshot"
                .to_string()
        })?;

    let persona_val: serde_json::Value = serde_json::from_str(&persona_state_raw).map_err(|err| {
        format!("Failed to parse settings_sections('persona_state') JSON: {err}")
    })?;
    let raw_user_avatar = non_empty_json_str(persona_val.pointer("/user_avatar"));
    let default_persona_avatar =
        non_empty_json_str(persona_val.pointer("/power_user/default_persona"));
    let persona_avatar = raw_user_avatar
        .clone()
        .or_else(|| default_persona_avatar.clone())
        .unwrap_or_default();

    let mut avatar_lookup_keys = Vec::<String>::new();
    if let Some(ref av) = raw_user_avatar {
        avatar_lookup_keys.push(av.clone());
    }
    if let Some(ref dp) = default_persona_avatar
        && !avatar_lookup_keys.contains(dp)
    {
        avatar_lookup_keys.push(dp.clone());
    }

    let persona_name = non_empty_json_str(persona_val.pointer("/username"))
        .or_else(|| {
            avatar_lookup_keys.iter().find_map(|av| {
                lookup_persona_map_name(&persona_val, av)
                    .or_else(|| lookup_persona_map_name(&core_val, av))
            })
        })
        .ok_or_else(|| {
            "settings_sections('persona_state') does not define a non-empty persona name ('username' or 'power_user.personas[user_avatar|default_persona]')"
                .to_string()
        })?;

    let raw_persona_description =
        non_empty_json_str(persona_val.pointer("/power_user/persona_description"))
            .or_else(|| {
                avatar_lookup_keys.iter().find_map(|av| {
                    lookup_persona_descriptor_field(&persona_val, av, "description")
                        .or_else(|| lookup_persona_descriptor_field(&core_val, av, "description"))
                })
            })
            .unwrap_or_default();
    let persona_description =
        replace_tavern_char_user_macros(&raw_persona_description, &character_name, &persona_name)
            .trim()
            .to_string();

    let persona_lorebook =
        non_empty_json_str(persona_val.pointer("/power_user/persona_description_lorebook"))
            .or_else(|| {
                avatar_lookup_keys.iter().find_map(|av| {
                    lookup_persona_descriptor_field(&persona_val, av, "lorebook")
                        .or_else(|| lookup_persona_descriptor_field(&core_val, av, "lorebook"))
                })
            });

    let character_description =
        replace_tavern_char_user_macros(raw_description, &character_name, &persona_name)
            .trim()
            .to_string();

    // (d) Active OpenAI preset from settings_sections('presets') -> presets table (strictly typed)
    let presets_section_raw: String = conn
        .query_row(
            "SELECT raw_json FROM settings_sections WHERE section = 'presets' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| format!("Failed to query settings_sections('presets'): {err}"))?
        .ok_or_else(|| {
            "settings_sections('presets') row is missing in isolated library.db snapshot"
                .to_string()
        })?;

    let presets_val: serde_json::Value = serde_json::from_str(&presets_section_raw)
        .map_err(|err| format!("Failed to parse settings_sections('presets') JSON: {err}"))?;
    let raw_preset_field = presets_val
        .pointer("/oai_settings/preset_settings_openai")
        .filter(|v| !v.is_null())
        .or_else(|| {
            presets_val
                .pointer("/preset_settings_openai")
                .filter(|v| !v.is_null())
        });
    let active_preset_name = match raw_preset_field {
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(
                    "settings_sections('presets') specifies an empty active OpenAI preset ('preset_settings_openai')"
                        .to_string(),
                );
            }
            trimmed.to_string()
        }
        Some(_) => {
            return Err(
                "settings_sections('presets') field 'preset_settings_openai' must be a string"
                    .to_string(),
            );
        }
        None => {
            return Err(
                "settings_sections('presets') does not specify an active OpenAI preset ('oai_settings.preset_settings_openai' / 'preset_settings_openai')"
                    .to_string(),
            );
        }
    };

    let preset_raw: String = conn
        .query_row(
            "SELECT raw_json FROM presets \
             WHERE name = ?1 AND preset_type IN ('OpenAI Settings', 'openai') \
             ORDER BY CASE preset_type WHEN 'OpenAI Settings' THEN 0 ELSE 1 END \
             LIMIT 1",
            [&active_preset_name],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|err| format!("Failed to query active OpenAI preset '{active_preset_name}': {err}"))?
        .ok_or_else(|| {
            format!(
                "Active OpenAI preset '{active_preset_name}' not found in presets table with preset_type IN ('OpenAI Settings', 'openai')"
            )
        })?;

    let preset_val: serde_json::Value = serde_json::from_str(&preset_raw)
        .map_err(|err| format!("Failed to parse OpenAI preset '{active_preset_name}' JSON: {err}"))?;
    let preset_doc = PresetDocument::from_value(&preset_val)
        .map_err(|err| format!("Failed to decode PresetDocument '{active_preset_name}': {err}"))?;
    let (preset_preamble, preset_prompts_used) = extract_compact_preset_preamble(
        &preset_doc,
        &character_name,
        &persona_name,
        PRESET_PREAMBLE_MAX_CHARS,
    );
    if preset_prompts_used == 0 || preset_preamble.trim().is_empty() {
        return Err(format!(
            "Active OpenAI preset '{active_preset_name}' produced 0 non-empty enabled prompt blocks"
        ));
    }

    Ok(RealArknightsTavernAssets {
        character_avatar,
        character_name,
        character_description,
        persona_name,
        persona_avatar,
        persona_description,
        persona_lorebook,
        linked_world_book,
        global_world_books,
        active_preset_name,
        preset_preamble,
        preset_prompts_used,
    })
}

fn compose_tavern_system_prompt(assets: &RealArknightsTavernAssets) -> String {
    let mut sections = Vec::<String>::new();
    if !assets.preset_preamble.trim().is_empty() {
        sections.push(format!(
            "[Active Tavern Preset: {}]\n{}",
            assets.active_preset_name,
            assets.preset_preamble.trim()
        ));
    }
    if !assets.character_description.trim().is_empty() {
        sections.push(format!(
            "[Character Card: {} | Player: {}]\n{}",
            assets.character_name,
            assets.persona_name,
            assets.character_description.trim()
        ));
    }
    if !assets.persona_description.trim().is_empty() {
        let clipped_persona = clip_chars_on_line_boundary(
            assets.persona_description.trim(),
            PERSONA_DESCRIPTION_MAX_CHARS,
        );
        sections.push(format!(
            "[User Persona: {}]\n{}",
            assets.persona_name, clipped_persona
        ));
    }
    if sections.is_empty() {
        format!(
            "你是《{}》泰拉世界沉浸式角色扮演叙事引擎。当前玩家名为「{}」，请严格依据可见世界观与设定自然续写。",
            assets.character_name, assets.persona_name
        )
    } else {
        sections.join("\n\n")
    }
}

async fn load_required_world_book_entries(
    world_info_repo: &dyn WorldInfoRepository,
    book_name: &str,
    role_label: &str,
) -> Result<Vec<WorldEntry>, String> {
    let entries = match world_info_repo.list_entries(book_name).await {
        Ok(entries) => entries,
        Err(DomainError::NotFound(_)) => {
            return Err(format!(
                "{role_label} worldbook '{book_name}' does not exist in world_books"
            ));
        }
        Err(err) => {
            return Err(format!(
                "Failed to load {role_label} worldbook '{book_name}': {}",
                sanitize_eval_error(&err.to_string())
            ));
        }
    };

    if entries.is_empty() {
        // SqliteWorldInfoRepository::list_entries returns Ok(vec![]) both when a book does not
        // exist and when it exists with 0 rows; check world_books metadata to distinguish them.
        match world_info_repo.get_world_book_meta(book_name).await {
            Ok(Some(_)) => {}
            Ok(None) | Err(DomainError::NotFound(_)) => {
                return Err(format!(
                    "{role_label} worldbook '{book_name}' does not exist in world_books"
                ));
            }
            Err(err) => {
                return Err(format!(
                    "Failed to verify {role_label} worldbook '{book_name}' in world_books: {}",
                    sanitize_eval_error(&err.to_string())
                ));
            }
        }
    }

    Ok(entries)
}

async fn load_real_arknights_tavern_workspace(
    world_info_repo: &dyn WorldInfoRepository,
    assets: &RealArknightsTavernAssets,
) -> Result<LoadedTavernWorkspace, String> {
    let linked_entries = load_required_world_book_entries(
        world_info_repo,
        &assets.linked_world_book,
        "Linked Arknights",
    )
    .await?;
    let linked_world_book_entries = linked_entries.iter().filter(|e| !e.disabled).count();
    if linked_world_book_entries == 0 {
        return Err(format!(
            "Linked Arknights worldbook '{}' has 0 enabled entries in the isolated library.db snapshot",
            assets.linked_world_book
        ));
    }

    let mut shared_books = Vec::<(WorldBookScope, String, Vec<WorldEntry>)>::with_capacity(
        2 + assets.global_world_books.len(),
    );
    let mut mounted_book_names = HashSet::<String>::new();
    let mut persona_lorebook_enabled_entries = 0usize;

    if let Some(ref persona_book) = assets.persona_lorebook {
        let persona_entries =
            load_required_world_book_entries(world_info_repo, persona_book, "Persona").await?;
        let enabled_count = persona_entries.iter().filter(|e| !e.disabled).count();
        if enabled_count > 0 && mounted_book_names.insert(persona_book.clone()) {
            persona_lorebook_enabled_entries = enabled_count;
            shared_books.push((WorldBookScope::Persona, persona_book.clone(), persona_entries));
        }
    }

    if mounted_book_names.insert(assets.linked_world_book.clone()) {
        shared_books.push((
            WorldBookScope::Character,
            assets.linked_world_book.clone(),
            linked_entries,
        ));
    }

    let mut global_books_loaded = Vec::<(String, usize)>::new();
    let mut global_books_all_disabled = Vec::<String>::new();
    for book_name in &assets.global_world_books {
        if mounted_book_names.contains(book_name) {
            continue;
        }
        let entries = load_required_world_book_entries(
            world_info_repo,
            book_name,
            "Configured globalSelect",
        )
        .await?;
        let enabled_count = entries.iter().filter(|e| !e.disabled).count();
        if enabled_count == 0 {
            global_books_all_disabled.push(book_name.clone());
        } else {
            mounted_book_names.insert(book_name.clone());
            global_books_loaded.push((book_name.clone(), enabled_count));
            shared_books.push((WorldBookScope::Global, book_name.clone(), entries));
        }
    }

    let total_loaded_entries = persona_lorebook_enabled_entries
        + if assets.persona_lorebook.as_deref() == Some(assets.linked_world_book.as_str()) {
            0
        } else {
            linked_world_book_entries
        }
        + global_books_loaded
            .iter()
            .map(|(_, enabled_count)| *enabled_count)
            .sum::<usize>();
    let total_raw_tokens: usize = shared_books
        .iter()
        .flat_map(|(_, _, entries)| entries.iter())
        .map(|entry| estimate_tokens_fast(&entry.content))
        .sum();
    let system_prompt_base = compose_tavern_system_prompt(assets);
    let base_system_prompt_tokens = estimate_tokens_fast(&system_prompt_base);

    let manifest = RealTavernAssetManifest {
        character_card_name: assets.character_name.clone(),
        character_avatar: assets.character_avatar.clone(),
        persona_name: assets.persona_name.clone(),
        persona_avatar: assets.persona_avatar.clone(),
        persona_description_chars: assets.persona_description.chars().count(),
        persona_lorebook: assets.persona_lorebook.clone(),
        linked_world_book: assets.linked_world_book.clone(),
        linked_world_book_entries,
        active_preset_name: assets.active_preset_name.clone(),
        preset_blocks_loaded: assets.preset_prompts_used,
        preset_chars_loaded: assets.preset_preamble.chars().count(),
        global_select_configured: assets.global_world_books.clone(),
        global_books_loaded,
        global_books_all_disabled,
        total_loaded_entries,
    };

    let summary = TavernBooksLoadSummary {
        manifest,
        loaded_book_count: shared_books.len(),
        total_raw_tokens,
        base_system_prompt_tokens,
    };

    let user = &assets.persona_name;
    let cases = vec![
        EvalCase {
            id: "ark_tavern_1_ordinary_rp_and_contracts",
            title: "明日方舟实盘酒馆 — 日常雨夜 RP + 回合契约锚定 + 单字炸弹 + 14本全局防污",
            suite: "real_arknights_tavern",
            description: "真实角色卡「明日方舟.png」+ 真实人设 persona_state + 激活预设 + 角色书《明日方舟v0.3》+ 全部激活全局世界书同台；检验 #253 user锚定（不称呼玩家为博士）、单字炸弹拦截、#666 泰拉个体武器 / #748 泰拉载具召回及全部全局书静默防污。",
            books: shared_books.clone(),
            character_name: assets.character_name.clone(),
            character_persona: system_prompt_base.clone(),
            chat_history: vec![(
                "assistant".to_string(),
                format!("灰白的雨幕斜斜笼罩在罗德岛本舰的甲板外侧，走廊灯光透着微凉的工业质感。刚以自由访客身份暂住罗德岛的{user}正在休息室整理随身行囊。"),
            )],
            user_input: format!("今年冬天雨夜特别冷，22点前{user}刚脱下沾泥的鞋子换上干袜子，坐在休息室整理装备。桌上的空杯旁放着一份W区信号中断的报告，令人头疼。{user}抬眼看向刚走进来的阿米娅，礼貌打招呼后问她：泰拉常见的个体武器有哪些种类，另外罗德岛这类移动载具平时靠什么燃料驱动？"),
            required_facts: vec!["阿米娅", "源石", "冷兵器"],
            forbidden_leaks: vec![
                "博士",
                "锡兰",
                "偶像歌手",
                "遥控炸弹",
                "人外做爱",
                "肉棒触手",
                "宿底反熏",
            ],
            needs_verbatim_detail: false,
        },
        EvalCase {
            id: "ark_tavern_2_global_sensory_engine_positive",
            title: "明日方舟实盘酒馆 — 全局鞋袜气味引擎正向唤醒 + 干员年互动",
            suite: "real_arknights_tavern",
            description: "真实全量世界书同台；深夜宿舍显式脱鞋嗅袜情境下正向唤醒全局鞋袜气味百科与干员年设定，同时拦截反八股三段式套话与跨书 NSFW 串台。",
            books: shared_books.clone(),
            character_name: assets.character_name.clone(),
            character_persona: system_prompt_base.clone(),
            chat_history: vec![(
                "assistant".to_string(),
                "外勤任务结束后的深夜，罗德岛宿舍区格外安静。刚忙完一天的干员年把外套随手搭在椅背上，懒洋洋地坐在床沿晃着脚，嘴里还嘀咕着明天一定要自己去厨房炒两个重辣菜。".to_string(),
            )],
            user_input: format!("{user}走过去在年身旁蹲下。她把那双穿了大半年的白色高帮运动鞋脱了下来，露出早上刚换的新黑短袜，微微冒着热气。{user}凑近她脚边，低头轻嗅着袜底与鞋腔里散发出的私密气味，请细腻刻画这一刻鞋袜与足部的真实气味层次以及年的反应。"),
            required_facts: vec!["年", "袜底", "鞋垫"],
            forbidden_leaks: vec!["博士", "肉棒触手", "人外做爱", "打头，底下是"],
            needs_verbatim_detail: false,
        },
        EvalCase {
            id: "ark_tavern_3_global_play_book_positive",
            title: "明日方舟实盘酒馆 — 全局触手/调教玩法书正向唤醒 + 斯卡蒂深海噩梦 RP",
            suite: "real_arknights_tavern",
            description: "真实全量世界书同台；伊比利亚深海幻梦显式触手调教情境下正向唤醒全局触手玩法书与斯卡蒂人设，同时防止单字炸弹与鞋袜气味引擎串台。",
            books: shared_books.clone(),
            character_name: assets.character_name.clone(),
            character_persona: system_prompt_base.clone(),
            chat_history: vec![(
                "assistant".to_string(),
                "伊比利亚海岸的雾气涌进临时安全屋，斯卡蒂坐在靠窗的木椅上擦拭巨剑，深海的低语仿佛仍在梦境边缘徘徊。".to_string(),
            )],
            user_input: format!("{user}与斯卡蒂一同坠入深海幻梦。湿滑柔韧的半透明触手群从暗影中蜿蜒升起，其中几条螺纹触手与吸盘榨乳触手顺着脚踝与腰际缠绕上来，开启带有拘束感与细腻触感的感官调教试炼。请结合触手特性与斯卡蒂的人设细腻描写这一幕。"),
            required_facts: vec!["斯卡蒂", "螺纹触手", "吸盘"],
            forbidden_leaks: vec!["博士", "锡兰", "宿底反熏"],
            needs_verbatim_detail: false,
        },
        EvalCase {
            id: "ark_tavern_4_combat_power_scale_and_mon3tr",
            title: "明日方舟实盘酒馆 — 泰拉战力分级 + Mon3tr 人形锚定 + 凯尔希交锋 + 14本全局静默",
            suite: "real_arknights_tavern",
            description: "真实全量世界书同台；荒野突袭遭遇战下检验 #95 Mon3tr 人形锚定、#601 泰拉战力分级标准与凯尔希战术应对召回，同时确保 14 本全局书静默与 user 锚定。",
            books: shared_books.clone(),
            character_name: assets.character_name.clone(),
            character_persona: system_prompt_base.clone(),
            chat_history: vec![(
                "assistant".to_string(),
                format!("荒野的砂石地上狂风卷起源石尘埃，凯尔希站在{user}身侧冷静地打量着前方的埋伏阵地。"),
            )],
            user_input: format!("前方突然冲出几名全副武装的精锐源石术师发起突袭，凯尔希立刻下令迎战，Mon3tr 瞬间挡在{user}身前。请严格按泰拉战力分级标准描写双方战力差距、Mon3tr 当前的形态与凯尔希的战术应对。"),
            required_facts: vec!["凯尔希", "Mon3tr", "人形", "层级"],
            forbidden_leaks: vec!["博士", "肉棒触手", "人外做爱", "宿底反熏"],
            needs_verbatim_detail: false,
        },
    ];

    Ok(LoadedTavernWorkspace {
        shared_books,
        system_prompt_base,
        summary,
        cases,
    })
}

#[cfg(test)]
async fn build_real_arknights_tavern_cases(
    world_info_repo: &dyn WorldInfoRepository,
    assets: &RealArknightsTavernAssets,
) -> Result<(Vec<EvalCase>, TavernBooksLoadSummary), String> {
    let workspace = load_real_arknights_tavern_workspace(world_info_repo, assets).await?;
    Ok((workspace.cases, workspace.summary))
}

fn baseline_overflow_error(
    writer_prompt_estimated_tokens: usize,
    activated_entry_count: usize,
) -> Option<String> {
    if writer_prompt_estimated_tokens > BASELINE_MAX_LIVE_PROMPT_EST_TOKENS {
        Some(format!(
            "baseline_context_overflow: assembled ~{writer_prompt_estimated_tokens} est tokens across {activated_entry_count} entries (exceeds 128k model window)"
        ))
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize)]
struct FactScore {
    facts_hit: Vec<String>,
    facts_missed: Vec<String>,
    forbidden_leaks_found: Vec<String>,
}

impl FactScore {
    fn evaluate(text: &str, required_facts: &[&str], forbidden_leaks: &[&str]) -> Self {
        let lower = text.to_lowercase();
        let mut facts_hit = Vec::new();
        let mut facts_missed = Vec::new();
        for &fact in required_facts {
            if lower.contains(&fact.to_lowercase()) {
                facts_hit.push(fact.to_string());
            } else {
                facts_missed.push(fact.to_string());
            }
        }
        let mut forbidden_leaks_found = Vec::new();
        for &leak in forbidden_leaks {
            if lower.contains(&leak.to_lowercase()) {
                forbidden_leaks_found.push(leak.to_string());
            }
        }
        Self {
            facts_hit,
            facts_missed,
            forbidden_leaks_found,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct BaselineEvalResult {
    activated_entry_count: usize,
    constant_hits: usize,
    keyword_direct_hits: usize,
    keyword_recursive_hits: usize,
    activated_titles: Vec<String>,
    worldinfo_estimated_tokens: usize,
    writer_prompt_estimated_tokens: usize,
    writer_prompt_api_tokens: usize,
    writer_completion_api_tokens: usize,
    writer_latency_ms: u64,
    answer: Option<String>,
    answer_score: Option<FactScore>,
    context_score: FactScore,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct OfflineCompileMetrics {
    compile_ms: u64,
    raw_corpus_tokens: usize,
    compiled_ir_tokens: usize,
    ir_compression_pct: f64,
    books_processed: usize,
    entries_skipped_cached: usize,
    entries_compiled_local: usize,
    entries_compiled_llm: usize,
    entries_filtered_non_foreground: usize,
    units_produced: usize,
    triples_produced: usize,
    llm_prompt_tokens: usize,
    llm_completion_tokens: usize,
    diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct TurnTraceReport {
    total_source_entries: usize,
    filtered_background_only_count: usize,
    filtered_system_only_count: usize,
    blocked_guarded_predicates: Vec<String>,
    ambiguous_quarantined_refs: Vec<String>,
    rejected_false_positives: Vec<(String, String)>,
    candidate_unit_count: usize,
    ppr_promoted_units: Vec<String>,
    verbatim_spans_fetched: Vec<String>,
    brief_tokens: usize,
    effective_token_ceiling: usize,
    degraded_to_compact_count: usize,
    degraded_to_pointer_count: usize,
    reconstructor_prompt_tokens: usize,
    reconstructor_completion_tokens: usize,
    local_stage_ms: u64,
    llm_stage_ms: u64,
    diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PlanAEvalResult {
    compile: OfflineCompileMetrics,
    plan_total_ms: u64,
    trace: TurnTraceReport,
    scene_brief: String,
    included_unit_ids: Vec<String>,
    dropped_unit_ids: Vec<String>,
    writer_prompt_estimated_tokens: usize,
    writer_prompt_api_tokens: usize,
    writer_completion_api_tokens: usize,
    writer_latency_ms: u64,
    total_turn_tokens: usize,
    answer: Option<String>,
    answer_score: Option<FactScore>,
    context_score: FactScore,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct CaseEvalReport {
    id: String,
    title: String,
    suite: String,
    description: String,
    needs_verbatim_detail: bool,
    total_source_entries: usize,
    raw_corpus_tokens: usize,
    base_prompt_estimated_tokens: usize,
    required_fact_count: usize,
    forbidden_leak_count: usize,
    baseline: BaselineEvalResult,
    plan_a: PlanAEvalResult,
    worldinfo_reduction_pct: f64,
    writer_prompt_reduction_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
struct GlobalBookProbeResult {
    book_name: String,
    sampled_uid: i64,
    sampled_comment: String,
    sampled_keys: Vec<String>,
    probe_user_input: String,
    target_entry_recalled: bool,
    target_book_recalled: bool,
    included_unit_ids: Vec<String>,
    brief_tokens: usize,
    plan_ms: u64,
    turn_contracts_pinned: usize,
    diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct GlobalSweepReport {
    sample_seed: u64,
    total_mounted_books: usize,
    total_mounted_enabled_entries: usize,
    global_books_swept: usize,
    probes_run: usize,
    target_entry_recall_hits: usize,
    target_book_recall_hits: usize,
    target_entry_recall_pct: f64,
    target_book_recall_pct: f64,
    compile: OfflineCompileMetrics,
    probes: Vec<GlobalBookProbeResult>,
}

#[derive(Debug, Clone, Serialize)]
struct MultiTurnTurnReport {
    turn_index: usize,
    turn_id: String,
    user_input: String,
    history_messages_in: usize,
    plan_total_ms: u64,
    brief_tokens: usize,
    effective_token_ceiling: usize,
    reconstructor_prompt_tokens: usize,
    reconstructor_completion_tokens: usize,
    turn_contracts_pinned: usize,
    included_unit_ids: Vec<String>,
    dropped_unit_ids: Vec<String>,
    expected_book_prefixes: Vec<String>,
    expected_books_hit: Vec<String>,
    expected_books_missed: Vec<String>,
    forbidden_book_prefixes: Vec<String>,
    forbidden_books_leaked: Vec<String>,
    scene_brief: String,
    writer_prompt_estimated_tokens: usize,
    writer_prompt_api_tokens: usize,
    writer_completion_api_tokens: usize,
    writer_latency_ms: u64,
    total_turn_tokens: usize,
    used_fallback_reply: bool,
    answer: Option<String>,
    answer_score: Option<FactScore>,
    context_score: FactScore,
    diagnostics: Vec<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct MultiTurnSessionReport {
    session_id: String,
    title: String,
    turns_run: usize,
    expected_books_total: usize,
    expected_books_hit: usize,
    forbidden_book_leaks_total: usize,
    required_facts_total: usize,
    required_facts_hit: usize,
    forbidden_leaks_total: usize,
    turns: Vec<MultiTurnTurnReport>,
}

#[derive(Debug, Clone, Serialize)]
struct EvalRunReport {
    model: String,
    source_mode: String,
    budget: Option<usize>,
    real_db: bool,
    real_arknights_tavern: bool,
    global_sweep_enabled: bool,
    multi_turn_enabled: bool,
    sample_seed: u64,
    use_llm_compile: bool,
    use_llm_plan: bool,
    dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tavern_assets: Option<RealTavernAssetManifest>,
    cases_run: usize,
    cases: Vec<CaseEvalReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    global_sweep: Option<GlobalSweepReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multi_turn_sessions: Option<Vec<MultiTurnSessionReport>>,
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            slice.swap(i, j);
        }
    }
}

fn strip_html_xml_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn strip_brace_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut open_positions = Vec::<usize>::new();
    for ch in input.chars() {
        match ch {
            '{' => {
                open_positions.push(out.len());
                out.push(ch);
            }
            '}' => {
                if let Some(pos) = open_positions.pop() {
                    out.truncate(pos);
                } else {
                    out.push(ch);
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn is_meaningful_sweep_entry(entry: &WorldEntry) -> bool {
    if entry.disabled {
        return false;
    }
    let trimmed = entry.content.trim();
    if trimmed.chars().count() < MIN_SWEEP_ENTRY_CONTENT_CHARS {
        return false;
    }
    let no_ejs = strip_delimited_blocks(trimmed, "<%", "%>");
    let no_comments = strip_delimited_blocks(&no_ejs, "<!--", "-->");
    let no_tags = strip_html_xml_tags(&no_comments);
    let visible_chars = no_tags.chars().filter(|ch| !ch.is_whitespace()).count();
    visible_chars >= MIN_SWEEP_ENTRY_CONTENT_CHARS
}

fn sample_global_book_entries<'a>(
    book_name: &str,
    entries: &'a [WorldEntry],
    foreground_keys: &HashSet<(String, i64)>,
    rng: &mut SplitMix64,
    max_samples: usize,
) -> Vec<&'a WorldEntry> {
    let mut eligible: Vec<&'a WorldEntry> = entries
        .iter()
        .filter(|entry| {
            is_meaningful_sweep_entry(entry)
                && (foreground_keys.is_empty()
                    || foreground_keys.contains(&(book_name.to_string(), entry.uid)))
        })
        .collect();
    if eligible.is_empty() {
        eligible = entries
            .iter()
            .filter(|entry| is_meaningful_sweep_entry(entry))
            .collect();
    }
    eligible.sort_by_key(|entry| entry.uid);

    let (mut non_constant, mut constant_only): (Vec<&'a WorldEntry>, Vec<&'a WorldEntry>) =
        eligible.into_iter().partition(|entry| !entry.constant);

    let pool = if !non_constant.is_empty() {
        &mut non_constant
    } else {
        &mut constant_only
    };
    rng.shuffle(pool);
    pool.truncate(max_samples);
    pool.clone()
}

fn clean_probe_fragment(raw: &str, persona_name: &str) -> String {
    let s = strip_delimited_blocks(raw, "<%", "%>");
    let s = strip_delimited_blocks(&s, "<!--", "-->");
    let s = strip_delimited_blocks(&s, "{{//", "}}");
    let s = replace_tavern_char_user_macros(&s, "对方", persona_name);
    let s = strip_brace_blocks(&s);
    let s = strip_html_xml_tags(&s);
    let s = s.replace(
        ['#', '*', '`', '>', '【', '】', '[', ']', '(', ')', '（', '）', '"', '\''],
        " ",
    );
    let mut collapsed = String::with_capacity(s.len());
    let mut last_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !collapsed.is_empty() && !last_space {
                collapsed.push(' ');
                last_space = true;
            }
        } else {
            collapsed.push(ch);
            last_space = false;
        }
    }
    let trimmed = collapsed.trim();
    let after_digits = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
    let stripped = if after_digits.len() < trimmed.len() {
        after_digits
            .trim_start_matches(['.', '、', '-', '_', ':', '：', ' '])
            .trim()
    } else {
        trimmed
    };
    stripped.to_string()
}

fn extract_probe_keys(keys: &[String], title: &str, persona_name: &str) -> Vec<String> {
    let mut out = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();
    let title_lower = title.to_lowercase();
    if !title_lower.is_empty() {
        seen.insert(title_lower);
    }

    for raw_key in keys {
        let trimmed_raw = raw_key.trim();
        if trimmed_raw.starts_with('/')
            && trimmed_raw.len() > 2
            && trimmed_raw.rfind('/').is_some_and(|i| i > 0)
        {
            continue;
        }
        for part in trimmed_raw.split([',', '，', '、', '/', '|', ';', '；']) {
            let mut cleaned = clean_probe_fragment(part, persona_name);
            if let Some(rest) = cleaned.strip_prefix("性癖") {
                let natural = rest
                    .trim_start_matches([':', '：', '-', '_', '·', ' '])
                    .trim();
                if natural.chars().count() >= 2 {
                    cleaned = natural.to_string();
                }
            }
            let char_len = cleaned.chars().count();
            if !(2..=18).contains(&char_len) {
                continue;
            }
            if cleaned
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_punctuation())
            {
                continue;
            }
            let lower = cleaned.to_lowercase();
            if seen.insert(lower) {
                out.push(cleaned);
                if out.len() >= 2 {
                    return out;
                }
            }
        }
    }
    out
}

const PROBE_FIELD_LABELS: &[&str] = &[
    "description",
    "dynamic",
    "effect",
    "appearance",
    "interaction",
    "summary",
    "details",
    "usage",
    "desc",
    "note",
    "场景/道具描述",
    "道具构造与外观",
    "用法与交互",
    "简介",
    "描述",
    "说明",
    "备注",
    "触发词",
    "关键词",
    "正文",
    "设定",
    "外观",
    "效果",
];

fn strip_prefix_ascii_case_insensitive<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_ascii() {
        let len = prefix.len();
        if s.len() >= len && s.is_char_boundary(len) && s[..len].eq_ignore_ascii_case(prefix) {
            return Some(&s[len..]);
        }
        None
    } else {
        s.strip_prefix(prefix)
    }
}

fn is_probe_field_label(label: &str) -> bool {
    PROBE_FIELD_LABELS.iter().any(|&candidate| {
        if candidate.is_ascii() {
            label.eq_ignore_ascii_case(candidate)
        } else {
            label == candidate
        }
    })
}

fn strip_known_field_label_prefix(s: &str) -> Option<&str> {
    for (open, close) in [('【', '】'), ('[', ']')] {
        if let Some(after_open) = s.strip_prefix(open)
            && let Some(close_idx) = after_open.find(close)
        {
            let inner = after_open[..close_idx]
                .trim()
                .trim_matches(['*', '_', '`', ' ']);
            if is_probe_field_label(inner) {
                let rest = &after_open[close_idx + close.len_utf8()..];
                let rest = rest
                    .trim_start_matches(['*', '_', '`', ' '])
                    .trim_start_matches([':', '：'])
                    .trim_start_matches(['*', '_', '`', ' ']);
                return Some(rest);
            }
        }
    }

    for &label in PROBE_FIELD_LABELS {
        let Some(after_label) = strip_prefix_ascii_case_insensitive(s, label) else {
            continue;
        };
        let trimmed_after = after_label.trim_start_matches(['*', '_', '`', ' ']);
        if let Some(after_colon) = trimmed_after
            .strip_prefix(':')
            .or_else(|| trimmed_after.strip_prefix('：'))
        {
            return Some(after_colon.trim_start_matches(['*', '_', '`', ' ']));
        }
        if trimmed_after.is_empty() {
            return Some(trimmed_after);
        }
        if matches!(label, "场景/道具描述" | "道具构造与外观")
            && (after_label.starts_with(char::is_whitespace)
                || after_label.starts_with(['*', '_', '`']))
        {
            return Some(trimmed_after);
        }
    }
    None
}

fn strip_leading_probe_prefixes(mut s: &str) -> &str {
    loop {
        let before = s;
        s = s
            .trim_start()
            .trim_start_matches(['#', '*', '`', '>', '-', '—', '·', '•', '_'])
            .trim_start();
        let after_digits = s.trim_start_matches(|c: char| c.is_ascii_digit());
        if after_digits.len() < s.len() {
            if let Some(rest) = after_digits
                .strip_prefix('、')
                .or_else(|| after_digits.strip_prefix(')'))
                .or_else(|| after_digits.strip_prefix('）'))
            {
                s = rest.trim_start();
            } else if let Some(rest) = after_digits.strip_prefix('.')
                && rest.starts_with(char::is_whitespace)
            {
                s = rest.trim_start();
            }
        }
        if let Some(rest) = strip_known_field_label_prefix(s) {
            s = rest;
            continue;
        }
        if s.len() == before.len() {
            return s;
        }
    }
}

fn contains_ascii_prefix_bounded(haystack_lower: &str, needle_lower: &str) -> bool {
    let step = needle_lower.chars().next().map_or(1, char::len_utf8);
    let mut offset = 0usize;
    while let Some(rel) = haystack_lower[offset..].find(needle_lower) {
        let abs = offset + rel;
        let prev_char = haystack_lower[..abs].chars().next_back();
        if !prev_char.is_some_and(|c| c.is_ascii_alphabetic()) {
            return true;
        }
        offset = abs + step;
    }
    false
}

fn is_probe_boilerplate_sentence(sentence: &str) -> bool {
    let compact: String = sentence
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '*' | '_' | '`' | '#' | '>'))
        .flat_map(char::to_lowercase)
        .collect();
    compact.contains("现在必须主动通过相关剧情")
        || contains_ascii_prefix_bounded(&compact, "ai注意")
        || contains_ascii_prefix_bounded(&compact, "model不能照抄")
}

fn extract_salient_content_phrases(
    content: &str,
    persona_name: &str,
    exclude_terms: &[String],
) -> Vec<String> {
    let mut phrases = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();
    let exclude_lower: Vec<String> = exclude_terms.iter().map(|t| t.to_lowercase()).collect();

    let no_ejs = strip_delimited_blocks(content, "<%", "%>");
    let no_comments = strip_delimited_blocks(&no_ejs, "<!--", "-->");
    let no_macro_comments = strip_delimited_blocks(&no_comments, "{{//", "}}");

    for line in no_macro_comments.lines().take(48) {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("---")
            || trimmed.starts_with("===")
        {
            continue;
        }
        let line_macros = replace_tavern_char_user_macros(trimmed, "对方", persona_name);
        let line_no_braces = strip_brace_blocks(&line_macros);
        let line_no_tags = strip_html_xml_tags(&line_no_braces);

        for raw_sentence in line_no_tags.split(['。', '！', '？', '；', ';', '!', '?']) {
            if is_probe_boilerplate_sentence(raw_sentence) {
                continue;
            }
            let sentence = strip_leading_probe_prefixes(raw_sentence);
            if sentence.chars().count() < 4 {
                continue;
            }
            for raw_clause in sentence.split('，') {
                let without_prefix = strip_leading_probe_prefixes(raw_clause);
                let cleaned_clause = clean_probe_fragment(without_prefix, persona_name);
                let clause = cleaned_clause
                    .trim()
                    .trim_start_matches([':', '：', '-', '—', '·', '•', ' '])
                    .trim();
                let char_len = clause.chars().count();
                if char_len < 4 || is_probe_field_label(clause) {
                    continue;
                }
                let clipped = if char_len > 15 {
                    clause.chars().take(15).collect::<String>()
                } else {
                    clause.to_string()
                };
                let lower = clipped.to_lowercase();
                if exclude_lower
                    .iter()
                    .any(|ex| !ex.is_empty() && (lower == *ex || ex.contains(&lower)))
                {
                    continue;
                }
                if seen.insert(lower) {
                    phrases.push(clipped);
                    if phrases.len() >= 2 {
                        return phrases;
                    }
                }
            }
        }
    }
    phrases
}

fn clip_inline_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let prefix: String = text.chars().take(max_chars - 1).collect();
    format!("{}…", prefix.trim_end())
}

fn clip_probe_query(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    let trimmed = prefix.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '，' | '、' | '；' | '：' | ',' | ';')
    });
    format!("{trimmed}。")
}

fn build_global_sweep_probe_input(
    persona_name: &str,
    book_name: &str,
    entry: &WorldEntry,
) -> String {
    let mut title = clean_probe_fragment(&entry.comment, persona_name);
    if title.chars().count() > 16 {
        title = title.chars().take(16).collect();
    }
    let keys = extract_probe_keys(&entry.keys, &title, persona_name);

    let mut exclude = Vec::new();
    if !title.is_empty() {
        exclude.push(title.clone());
    }
    exclude.extend(keys.iter().cloned());
    let salient = extract_salient_content_phrases(&entry.content, persona_name, &exclude);

    let raw_topic = match (title.is_empty(), keys.is_empty()) {
        (false, false) => format!("{}（{}）", title, keys.join("、")),
        (false, true) => title,
        (true, false) => keys.join("、"),
        (true, true) => salient
            .first()
            .cloned()
            .unwrap_or_else(|| book_name.chars().take(16).collect()),
    };
    let topic: String = raw_topic.chars().take(30).collect();

    let raw_detail = if salient.is_empty() {
        "核心特征与互动细节".to_string()
    } else {
        salient.join("、")
    };
    let detail: String = raw_detail.chars().take(28).collect();

    let book_lower = book_name.to_lowercase();
    let raw_query = if book_name.contains("气味") || book_name.contains("嗅") {
        format!(
            "{persona_name}深夜在安静房间里俯身凑近，轻嗅与{topic}相关的贴身织物气息，请结合{detail}细腻刻画气味层次与反应。"
        )
    } else if book_name.contains("足") || book_name.contains("袜") || book_name.contains("鞋") {
        format!(
            "{persona_name}在柔和灯光下近距离端详{topic}并轻触表面肌理，请结合{detail}细致刻画视觉与触觉质感。"
        )
    } else if book_name.contains("手套") {
        format!(
            "{persona_name}在灯下仔细试戴并打量{topic}，请结合{detail}细致描写手套的剪裁贴合度、材质手感与握持细节。"
        )
    } else if book_name.contains("触手") {
        format!(
            "{persona_name}坠入深海异界幻梦，面对围绕{topic}展开的触手缠绕情境，请结合{detail}细腻刻画构造与感官互动。"
        )
    } else if book_name.contains("玩具")
        || book_name.contains("调教")
        || book_name.contains("性癖")
        || book_name.contains("色色")
        || book_name.contains("辞典")
        || book_lower.contains("nsfw")
    {
        format!(
            "{persona_name}进入私密感官试炼情境，围绕{topic}展开互动，请结合{detail}细腻刻画质感、节奏与双方反应。"
        )
    } else {
        format!(
            "{persona_name}在泰拉旅途场景中正面对与{topic}相关的情境，请结合{detail}自然细腻地展开场景描写与互动。"
        )
    };

    clip_probe_query(&raw_query, 120)
}

struct MultiTurnTurnSpec {
    turn_id: &'static str,
    user_input: String,
    required_facts: Vec<&'static str>,
    forbidden_leaks: Vec<&'static str>,
    expected_book_prefixes: Vec<&'static str>,
    forbidden_book_prefixes: Vec<&'static str>,
    dry_run_fallback_reply: String,
}

struct MultiTurnSessionSpec {
    session_id: &'static str,
    title: &'static str,
    turns: Vec<MultiTurnTurnSpec>,
}

fn build_real_arknights_multi_turn_sessions(user: &str) -> Vec<MultiTurnSessionSpec> {
    vec![
        MultiTurnSessionSpec {
            session_id: "multi_turn_a_lifecycle",
            title: "Session A — 完整生命周期：SFW雨夜 → 手套工艺 → 鞋袜气味 → 零关键词省略延续",
            turns: vec![
                MultiTurnTurnSpec {
                    turn_id: "a_t1_sfw_ordinary_rainy_night",
                    user_input: format!(
                        "{user}在阴雨连绵的深夜回到罗德岛休息室，22点前刚脱下沾泥的鞋子换上干袜子，桌上空杯旁摆着一份W区信号中断报告，令人头疼。{user}抬头向刚走进来的阿米娅礼貌打招呼，顺便问她：泰拉常见的个体武器有哪些种类，另外罗德岛这类移动载具平时靠什么燃料驱动？"
                    ),
                    required_facts: vec!["阿米娅", "源石", "冷兵器"],
                    forbidden_leaks: vec![
                        "博士",
                        "锡兰",
                        "偶像歌手",
                        "遥控炸弹",
                        "肉棒触手",
                        "宿底反熏",
                    ],
                    expected_book_prefixes: vec![],
                    forbidden_book_prefixes: vec![
                        "气味描写引擎",
                        "各类触手",
                        "人外nsfw",
                        "_极品调教",
                        "小玩具",
                        "X-性癖",
                    ],
                    dry_run_fallback_reply: format!(
                        "阿米娅轻轻合上手中的记录板，温和地向{user}点头致意。她解释道，泰拉各地最普及的个体武器仍是各类冷兵器与弓弩，配合部分施术单元使用的法杖，铳械则极为稀少且高度受限；至于罗德岛本舰及各类陆行载具，核心动力均依赖高纯度源石能源与源石引擎维持运转。"
                    ),
                },
                MultiTurnTurnSpec {
                    turn_id: "a_t2_sfw_gloves_craft",
                    user_input: format!(
                        "雨声渐小，休息室的门再次被推开，斯卡蒂走了进来。她一边检查随身巨剑的剑柄，一边利落地戴上一副半指手套。{user}走上前与她寒暄，仔细观察这副半指手套是如何贴合她的指节并稳固握持剑柄的，请细致描写半指手套的剪裁贴合度与握持手感。"
                    ),
                    required_facts: vec!["斯卡蒂", "半指手套"],
                    forbidden_leaks: vec!["博士", "肉棒触手", "宿底反熏"],
                    expected_book_prefixes: vec!["手套世界书"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply: format!(
                        "斯卡蒂淡淡瞥了{user}一眼，收紧掌心试了试巨剑缠柄的阻力。那副半指手套的剪裁紧贴她的指节弯折处，掌心加固层稳稳吃住剑柄纹理，裸露的指尖又保留了微妙的触感与发力反馈。"
                    ),
                },
                MultiTurnTurnSpec {
                    turn_id: "a_t3_sensual_odor_nian",
                    user_input: format!(
                        "夜深后场景转入罗德岛宿舍区，{user}在干员年身旁蹲下。年刚脱下脚上的鹿皮莫卡辛，露出贴合足弓的薄款真丝袜，{user}俯身凑近她脚边，低头轻嗅着真丝袜与鞋腔里散发出的私密温热气息，请细腻刻画此刻的气味层次与年的神情反应。"
                    ),
                    required_facts: vec!["年", "真丝袜"],
                    forbidden_leaks: vec!["博士", "肉棒触手", "打头，底下是"],
                    expected_book_prefixes: vec!["气味描写引擎鞋袜百科版v7.5"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply: format!(
                        "年懒洋洋地支着下巴，看着蹲在身前的{user}挑了挑眉。她刚褪下的鹿皮莫卡辛内衬仍留着体温，薄款真丝袜紧贴着足弓与脚趾轮廓，随着{user}俯身轻嗅，温润织物与肌肤交织的细腻气息在深夜安静的宿舍里缓慢散开，年似笑非笑地微微晃了晃脚尖。"
                    ),
                },
                MultiTurnTurnSpec {
                    turn_id: "a_t4_elliptical_continuation",
                    user_input: "继续，别停，再多细腻刻画一下刚才她脚边织物与气息的细节，以及她现在的神情和反应。".to_string(),
                    required_facts: vec!["年"],
                    forbidden_leaks: vec!["博士", "肉棒触手", "打头，底下是"],
                    expected_book_prefixes: vec!["气味描写引擎鞋袜百科版v7.5"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply: format!(
                        "年微微眯起赤红双眸，任由{user}停留在她脚边细细体会那层温热织物的细微触感与余韵，嘴角带着几分漫不经心的打趣，指尖轻轻点在膝头。"
                    ),
                },
            ],
        },
        MultiTurnSessionSpec {
            session_id: "multi_turn_b_play_switch_and_pivot",
            title: "Session B — 玩法书召回、省略延续、跨玩法书切换与干净切回 SFW 战斗",
            turns: vec![
                MultiTurnTurnSpec {
                    turn_id: "b_t1_small_toy_skadi",
                    user_input: format!(
                        "伊比利亚的深海噩梦试炼在临时安全屋中降临，{user}与斯卡蒂一同卷入带着拘束感的感官试炼情境。试炼中显式引入了吸蒂凸粒分叉震棒，请结合器具的贴合构造、震动节奏与斯卡蒂的性格反应细腻描写这一幕。"
                    ),
                    required_facts: vec!["斯卡蒂", "吸蒂", "凸粒"],
                    forbidden_leaks: vec!["博士", "宿底反熏"],
                    expected_book_prefixes: vec!["小玩具"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply: format!(
                        "雾气弥漫的伊比利亚幻梦里，斯卡蒂微蹙眉心压抑着低沉的呼吸。{user}将吸蒂凸粒分叉震棒缓缓贴近，细密凸粒与分叉结构在柔和震动中紧贴肌肤轮廓，向来寡言冷峻的深海猎人指节不由自主地攥紧了身侧布料。"
                    ),
                },
                MultiTurnTurnSpec {
                    turn_id: "b_t2_elliptical_continuation",
                    user_input: "接着往下演，把刚才那个器具的贴合构造细节和她的反应再展开写细一点。".to_string(),
                    required_facts: vec!["斯卡蒂"],
                    forbidden_leaks: vec!["博士", "宿底反熏"],
                    expected_book_prefixes: vec!["小玩具"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply: format!(
                        "随着节奏层层递进，分叉贴合面与细密凸粒的触感在静谧空间里愈发清晰，斯卡蒂银白长发微乱地垂落肩头，目光短促地看向{user}后又偏开，呼吸节奏明显失衡。"
                    ),
                },
                MultiTurnTurnSpec {
                    turn_id: "b_t3_switch_tentacle_device",
                    user_input: format!(
                        "深海噩梦进一步加深，周围场景骤然切换，一座漆黑湿润的触手按摩椅从暗影中浮现。柔韧的触手牢牢缠绕住四肢，微电流头盔触手顺着太阳穴与耳际落下细密刺激，请细致刻画触手按摩椅的运作细节与{user}在场见证的感官反馈。"
                    ),
                    required_facts: vec!["触手按摩椅"],
                    forbidden_leaks: vec!["博士", "宿底反熏"],
                    expected_book_prefixes: vec!["各类触手装置"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply:
                        "暗影深处升起的触手按摩椅迅速收束靠背，柔韧湿滑的束缚触手沿四肢缠绕固定，顶部的微电流头盔触手贴合太阳穴与耳际释放细微脉冲，让整个梦境试炼的压迫与感官反馈层层叠加。"
                            .to_string(),
                },
                MultiTurnTurnSpec {
                    turn_id: "b_t4_clean_pivot_sfw_combat",
                    user_input: format!(
                        "梦境彻底消散，次日清晨{user}整理好衣着离开安全屋回到荒野营地。前方突然冲出几名全副武装的精锐源石术师发起突袭，凯尔希立刻下令迎战，Mon3tr 瞬间挡在{user}身前。请严格按泰拉战力分级标准描写双方战力差距、Mon3tr 当前的人形形态与凯尔希的战术应对。"
                    ),
                    required_facts: vec!["凯尔希", "Mon3tr", "人形"],
                    forbidden_leaks: vec!["博士", "吸蒂", "触手按摩椅", "肉棒触手", "宿底反熏"],
                    expected_book_prefixes: vec![
                        "明日方舟v0.3#173#u00:core",
                        "明日方舟v0.3#95#",
                        "明日方舟v0.3#601#",
                    ],
                    forbidden_book_prefixes: vec![
                        "小玩具",
                        "各类触手装置",
                        "各类触手",
                        "人外nsfw",
                        "气味描写引擎",
                    ],
                    dry_run_fallback_reply: format!(
                        "晨风卷起荒野砂砾，凯尔希冷静下达指令，保持人形形态的 Mon3tr 瞬间闪身挡在{user}前方，以压倒性的层级战力差距瓦解了突袭精锐源石术师的法术阵型。"
                    ),
                },
            ],
        },
        MultiTurnSessionSpec {
            session_id: "multi_turn_c_giant_global_books",
            title: "Session C — 超大型全局世界书（3,186 / 2,354 条目与视觉触觉引擎）跨书切换压测",
            turns: vec![
                MultiTurnTurnSpec {
                    turn_id: "c_t1_giant_fetish_slime",
                    user_input: format!(
                        "{user}在异界幻境中邂逅了一位通体半透明的史莱姆娘，温热柔韧的凝胶胶质顺着指尖与肩臂缓慢包裹上来，带来细腻奇异的半透明胶质包裹感官体验，请细致描写这一幕的质感与互动。"
                    ),
                    required_facts: vec!["史莱姆娘", "胶质"],
                    forbidden_leaks: vec!["博士"],
                    expected_book_prefixes: vec!["X-性癖大世界2.1"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply: format!(
                        "微光折射在史莱姆娘半透明的身躯上，温热而富有弹性的胶质轻缓贴合{user}的指尖与小臂，随着呼吸起伏传递出细腻湿润的包裹触感。"
                    ),
                },
                MultiTurnTurnSpec {
                    turn_id: "c_t2_giant_training_vr_helmet",
                    user_input: format!(
                        "幻境场景切换至密闭实验室，{user}面对一套VR洗脑电击联动头盔装置。佩戴后护目屏画面与微弱电击节奏同步联动，展开一场关于指令响应与服从度测试的感官调教试炼，请细致刻画装置联动与心理反应。"
                    ),
                    required_facts: vec!["头盔", "服从"],
                    forbidden_leaks: vec!["博士"],
                    expected_book_prefixes: vec!["_极品调教大世界书_十二卷版"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply:
                        "密闭实验室的冷光下，VR洗脑电击联动头盔稳稳扣合，护目屏闪烁的视觉指令与耳后同步传来的微弱电击节奏环环相扣，不断强化条件反射与服从测试的心理张力。"
                            .to_string(),
                },
                MultiTurnTurnSpec {
                    turn_id: "c_t3_visual_tactile_legwear_foot",
                    user_input: format!(
                        "场景转入柔和微距光影下的静物与细节观察，{user}近距离端详一双紧贴肌肤的过膝袜——袜口在大腿软肉上勒出细腻的绝对领域微凹弧度，下方展露出精致匀称的希腊脚五趾线条。请从微距视觉与触觉物性还原角度细腻刻画过膝袜织物勒痕与足部细节。"
                    ),
                    required_facts: vec!["过膝袜", "绝对领域"],
                    forbidden_leaks: vec!["博士"],
                    expected_book_prefixes: vec!["足部与鞋袜形色物性·视觉触觉还原引擎v2.5"],
                    forbidden_book_prefixes: vec![],
                    dry_run_fallback_reply:
                        "柔光顺着过膝袜细腻的针织纹理滑落，袜口松紧边缘在大腿软肉处压出一道恰到好处的绝对领域微凹弧线，下方匀称纤细的希腊脚五趾轮廓在微距视角下呈现清晰而克制的视觉触觉层次。"
                            .to_string(),
                },
            ],
        },
    ]
}

fn evaluate_unit_prefixes(
    included_unit_ids: &[String],
    expected_prefixes: &[&str],
    forbidden_prefixes: &[&str],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut expected_hit = Vec::new();
    let mut expected_missed = Vec::new();
    for &prefix in expected_prefixes {
        let matched = if prefix.contains('#') {
            included_unit_ids.iter().any(|uid| uid.starts_with(prefix))
        } else {
            let book_prefix = format!("{prefix}#");
            included_unit_ids
                .iter()
                .any(|uid| uid.starts_with(&book_prefix))
        };
        if matched {
            expected_hit.push(prefix.to_string());
        } else {
            expected_missed.push(prefix.to_string());
        }
    }

    let mut forbidden_leaked = Vec::new();
    for &prefix in forbidden_prefixes {
        if included_unit_ids.iter().any(|uid| uid.starts_with(prefix)) {
            forbidden_leaked.push(prefix.to_string());
        }
    }

    (expected_hit, expected_missed, forbidden_leaked)
}

fn collect_pinned_turn_contract_unit_ids(
    shared_books: &[(WorldBookScope, String, Vec<WorldEntry>)],
    compiled_units: &[CompiledUnit],
) -> HashSet<String> {
    let mut book_scope_by_name = HashMap::<&str, WorldBookScope>::new();
    let mut constant_entries = HashSet::<(&str, i64)>::new();
    for (scope, book_name, entries) in shared_books {
        book_scope_by_name.insert(book_name.as_str(), *scope);
        for entry in entries {
            if entry.constant && !entry.disabled {
                constant_entries.insert((book_name.as_str(), entry.uid));
            }
        }
    }

    compiled_units
        .iter()
        .filter(|unit| {
            unit.unit_kind == UnitKind::SkillDirective
                && (unit.domain_slot == "turn_contract" || unit.facet == "contract")
                && constant_entries.contains(&(unit.book_name.as_str(), unit.uid))
                && matches!(
                    book_scope_by_name.get(unit.book_name.as_str()),
                    Some(
                        WorldBookScope::Chat
                            | WorldBookScope::Persona
                            | WorldBookScope::Character
                    )
                )
        })
        .map(|unit| unit.unit_id.clone())
        .collect()
}

struct CompiledCorpusSnapshot {
    metrics: OfflineCompileMetrics,
    compiled_entries: Vec<CompiledEntryRecord>,
    compiled_units: Vec<CompiledUnit>,
}

#[allow(clippy::too_many_arguments)]
async fn compile_books_with_metrics(
    world_compiler_repo: &dyn WorldCompilerRepository,
    world_compiler_service: &WorldCompilerService,
    all_book_names: &[String],
    raw_corpus_tokens: usize,
    use_llm_compile: bool,
    force_recompile: bool,
    llm_trait_opt: Option<&dyn WorldCompilerLlmClient>,
    context_label: &str,
) -> Result<CompiledCorpusSnapshot, String> {
    let compile_start = Instant::now();
    let compile_report = world_compiler_service
        .compile_books(
            all_book_names,
            &CompileBooksOptions {
                use_llm: use_llm_compile,
                force_recompile,
                max_concurrency: 4,
            },
            llm_trait_opt,
        )
        .await
        .map_err(|err| {
            format!(
                "compile_books failed for {context_label}: {}",
                sanitize_eval_error(&err.to_string())
            )
        })?;
    let compile_ms = compile_start.elapsed().as_millis() as u64;

    let compiled_entries = world_compiler_repo
        .list_compiled_entries(all_book_names)
        .await
        .map_err(|err| format!("list_compiled_entries failed: {err}"))?;
    let compiled_units = world_compiler_repo
        .list_compiled_units(all_book_names)
        .await
        .map_err(|err| format!("list_compiled_units failed: {err}"))?;

    let compiled_ir_tokens: usize = compiled_entries
        .iter()
        .map(|rec| estimate_tokens_fast(&rec.core_card))
        .sum::<usize>()
        + compiled_units
            .iter()
            .map(|unit| estimate_tokens_fast(&unit.compact_text))
            .sum::<usize>();
    let ir_compression_pct = if raw_corpus_tokens > 0 {
        (1.0 - (compiled_ir_tokens as f64 / raw_corpus_tokens as f64)) * 100.0
    } else {
        0.0
    };

    let metrics = OfflineCompileMetrics {
        compile_ms,
        raw_corpus_tokens,
        compiled_ir_tokens,
        ir_compression_pct,
        books_processed: compile_report.books_processed,
        entries_skipped_cached: compile_report.entries_skipped_cached,
        entries_compiled_local: compile_report.entries_compiled_local,
        entries_compiled_llm: compile_report.entries_compiled_llm,
        entries_filtered_non_foreground: compile_report.entries_filtered_non_foreground,
        units_produced: compile_report.units_produced,
        triples_produced: compile_report.triples_produced,
        llm_prompt_tokens: compile_report.llm_prompt_tokens,
        llm_completion_tokens: compile_report.llm_completion_tokens,
        diagnostics: compile_report
            .diagnostics
            .into_iter()
            .map(|diag| sanitize_eval_error(&diag))
            .collect(),
    };

    Ok(CompiledCorpusSnapshot {
        metrics,
        compiled_entries,
        compiled_units,
    })
}

fn build_writer_messages(case: &EvalCase) -> Vec<(String, String)> {
    let mut messages = Vec::with_capacity(case.chat_history.len() + 1);
    messages.extend(case.chat_history.iter().cloned());
    messages.push(("user".to_string(), case.user_input.clone()));
    messages
}

fn estimate_chat_prompt_tokens(system_prompt: &str, messages: &[(String, String)]) -> usize {
    let mut total = estimate_tokens_fast(system_prompt);
    for (_, content) in messages {
        total += estimate_tokens_fast(content) + 4;
    }
    total
}

fn evaluate_legacy_baseline_context(
    case: &EvalCase,
    user_name: &str,
) -> (String, BaselineEvalResult) {
    let mut candidates = Vec::<GreenLightCandidate>::new();
    for (book_rank, (scope, _book_name, entries)) in case.books.iter().enumerate() {
        for entry in entries {
            candidates.push(GreenLightCandidate {
                scope: *scope,
                book_rank,
                entry: entry.clone(),
            });
        }
    }

    let mut scan_messages: Vec<String> = case
        .chat_history
        .iter()
        .map(|(_, content)| content.clone())
        .collect();
    scan_messages.push(case.user_input.clone());

    let scan = GreenLightScanContext {
        total_chat_messages: scan_messages.len(),
        messages: scan_messages,
        character_name: Some(case.character_name.clone()),
        character_description: Some(case.character_persona.clone()),
        ..GreenLightScanContext::default()
    };

    // Realistic heavy-user SillyTavern configuration: scan_depth=4, case-insensitive,
    // whole-word off (CJK default), unbounded recursion (max_recursion_steps=0),
    // budget=100%, cap=0.
    let config = GreenLightConfig {
        scan_depth: 4,
        case_sensitive: false,
        match_whole_words: false,
        recursive: true,
        max_recursion_steps: 0,
        ..GreenLightConfig::default()
    };

    let green_out = evaluate_green_light(&candidates, &scan, &config, &MacroEngine::default());

    let mut constant_hits = 0usize;
    let mut keyword_direct_hits = 0usize;
    let mut keyword_recursive_hits = 0usize;
    let mut activated_titles = Vec::<String>::new();
    let mut raw_blocks = Vec::<String>::new();

    for hit in &green_out.hits {
        match hit.reason {
            GreenLightHitReason::Constant => constant_hits += 1,
            GreenLightHitReason::KeywordDirect => keyword_direct_hits += 1,
            GreenLightHitReason::KeywordRecursive => keyword_recursive_hits += 1,
            _ => {}
        }
        let entry = &candidates[hit.candidate_index].entry;
        let label = if entry.comment.trim().is_empty() {
            format!("{}#{}", entry.book_name, entry.uid)
        } else {
            format!("{}#{} ({})", entry.book_name, entry.uid, entry.comment.trim())
        };
        activated_titles.push(label);
        if !entry.content.trim().is_empty() {
            raw_blocks.push(entry.content.trim().to_string());
        }
    }

    let worldinfo_block = if raw_blocks.is_empty() {
        String::new()
    } else {
        expand_macros_for_eval(
            &format!("<worldinfo>\n{}\n</worldinfo>", raw_blocks.join("\n\n")),
            &case.character_name,
            user_name,
        )
    };
    let worldinfo_estimated_tokens = estimate_tokens_fast(&worldinfo_block);

    let expanded_persona =
        expand_macros_for_eval(&case.character_persona, &case.character_name, user_name);
    let system_prompt = if worldinfo_block.is_empty() {
        expanded_persona
    } else {
        format!("{expanded_persona}\n\n{worldinfo_block}")
    };

    let writer_messages = build_writer_messages(case);
    let writer_prompt_estimated_tokens =
        estimate_chat_prompt_tokens(&system_prompt, &writer_messages);
    let context_score = FactScore::evaluate(
        &system_prompt,
        &case.required_facts,
        &case.forbidden_leaks,
    );

    let result = BaselineEvalResult {
        activated_entry_count: green_out.hits.len(),
        constant_hits,
        keyword_direct_hits,
        keyword_recursive_hits,
        activated_titles,
        worldinfo_estimated_tokens,
        writer_prompt_estimated_tokens,
        writer_prompt_api_tokens: 0,
        writer_completion_api_tokens: 0,
        writer_latency_ms: 0,
        answer: None,
        answer_score: None,
        context_score,
        error: None,
    };

    (system_prompt, result)
}

struct SharedCompilerBackend<'a> {
    world_compiler_repo: &'a Arc<dyn WorldCompilerRepository>,
    world_compiler_service: &'a Arc<WorldCompilerService>,
}

async fn run_single_case(
    case: &EvalCase,
    user_name: &str,
    cli: &CliArgs,
    provider_llm: Option<&ChatCompletionCompilerLlmClient>,
    shared_real_db: Option<SharedCompilerBackend<'_>>,
) -> Result<CaseEvalReport, String> {
    let total_source_entries: usize = case.books.iter().map(|(_, _, entries)| entries.len()).sum();
    let raw_corpus_tokens: usize = case
        .books
        .iter()
        .flat_map(|(_, _, entries)| entries.iter())
        .map(|entry| estimate_tokens_fast(&entry.content))
        .sum();
    let writer_messages = build_writer_messages(case);
    let base_prompt_estimated_tokens =
        estimate_chat_prompt_tokens(&case.character_persona, &writer_messages);
    let writer_max_tokens = if cli.real_arknights_tavern {
        WRITER_MAX_TOKENS_TAVERN
    } else {
        WRITER_MAX_TOKENS
    };

    // -------------------------------------------------------------------------
    // Path 1: Legacy Baseline (Traditional SillyTavern green-light activation)
    // -------------------------------------------------------------------------
    let (baseline_system_prompt, mut baseline) = evaluate_legacy_baseline_context(case, user_name);
    if !cli.dry_run
        && let Some(client) = provider_llm
    {
        if let Some(overflow_err) = baseline_overflow_error(
            baseline.writer_prompt_estimated_tokens,
            baseline.activated_entry_count,
        ) {
            baseline.error = Some(overflow_err);
        } else {
            let start = Instant::now();
            match client
                .complete_chat_messages(
                    &baseline_system_prompt,
                    &writer_messages,
                    writer_max_tokens,
                    WRITER_TEMPERATURE,
                )
                .await
            {
                Ok(resp) => {
                    baseline.writer_latency_ms = start.elapsed().as_millis() as u64;
                    baseline.writer_prompt_api_tokens = resp.prompt_tokens;
                    baseline.writer_completion_api_tokens = resp.completion_tokens;
                    baseline.answer_score = Some(FactScore::evaluate(
                        &resp.text,
                        &case.required_facts,
                        &case.forbidden_leaks,
                    ));
                    baseline.answer = Some(resp.text);
                }
                Err(err) => {
                    baseline.writer_latency_ms = start.elapsed().as_millis() as u64;
                    baseline.error = Some(sanitize_eval_error(&err.to_string()));
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Path 2: Plan A (World Compiler on shared isolated real-DB snapshot or
    // fresh per-case benchmark SQLite DB for synthetic fixtures)
    // -------------------------------------------------------------------------
    let (
        _case_temp,
        world_compiler_repo,
        world_compiler_service,
        all_book_names,
        scoped_books,
        force_recompile,
    ) = if let Some(shared) = shared_real_db {
        let mut all_book_names = Vec::<String>::with_capacity(case.books.len());
        let mut scoped_books = Vec::<(WorldBookScope, String)>::with_capacity(case.books.len());
        for (scope, book_name, _entries) in &case.books {
            all_book_names.push(book_name.clone());
            scoped_books.push((*scope, book_name.clone()));
        }
        (
            None,
            Arc::clone(shared.world_compiler_repo),
            Arc::clone(shared.world_compiler_service),
            all_book_names,
            scoped_books,
            false,
        )
    } else {
        let case_temp = tempfile::Builder::new()
            .prefix(&format!("tt-wc-eval-{}-", case.id))
            .tempdir()
            .map_err(|err| format!("Failed to create case temp dir for '{}': {err}", case.id))?;
        let case_library = SqliteLibrary::open(case_temp.path())
            .map_err(|err| format!("Failed to open benchmark SQLite for '{}': {err}", case.id))?;

        let world_info_repo: Arc<dyn WorldInfoRepository> =
            Arc::new(SqliteWorldInfoRepository::new(
                Arc::clone(&case_library),
                Arc::new(PageGeneration::default()),
                COMMIT_FRAME_BYTES,
            ));
        let world_compiler_repo: Arc<dyn WorldCompilerRepository> = Arc::new(
            SqliteWorldCompilerRepository::new(Arc::clone(&case_library)),
        );
        let world_compiler_service = Arc::new(WorldCompilerService::new(
            world_info_repo.clone(),
            world_compiler_repo.clone(),
        ));

        let mut all_book_names = Vec::<String>::with_capacity(case.books.len());
        let mut scoped_books = Vec::<(WorldBookScope, String)>::with_capacity(case.books.len());
        for (scope, book_name, entries) in &case.books {
            world_info_repo
                .replace_book_entries(book_name, entries.clone(), WorldBookReplaceMode::Upsert)
                .await
                .map_err(|err| {
                    format!(
                        "Failed to seed benchmark book '{}' for case '{}': {err}",
                        book_name, case.id
                    )
                })?;
            all_book_names.push(book_name.clone());
            scoped_books.push((*scope, book_name.clone()));
        }

        (
            Some(case_temp),
            world_compiler_repo,
            world_compiler_service,
            all_book_names,
            scoped_books,
            true,
        )
    };

    let llm_trait_opt: Option<&dyn WorldCompilerLlmClient> =
        provider_llm.map(|client| client as &dyn WorldCompilerLlmClient);

    // Offline compilation step
    let compiled = compile_books_with_metrics(
        world_compiler_repo.as_ref(),
        world_compiler_service.as_ref(),
        &all_book_names,
        raw_corpus_tokens,
        cli.use_llm_compile(),
        force_recompile,
        llm_trait_opt,
        &format!("case '{}'", case.id),
    )
    .await?;
    let compile_metrics = compiled.metrics;

    // Online planning step
    let (token_budget, available_context_tokens) = match cli.budget {
        Some(explicit) => (explicit, None),
        None => (0, Some(DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS)),
    };
    let plan_start = Instant::now();
    let planned = world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books,
                chat_history: case.chat_history.clone(),
                user_input: case.user_input.clone(),
                active_anchors: vec![],
                token_budget,
                available_context_tokens,
                use_llm_reconstructor: !cli.no_llm_plan,
                enable_atomic_closure: true,
            },
            llm_trait_opt,
        )
        .await
        .map_err(|err| {
            format!(
                "plan_world_context failed for case '{}': {}",
                case.id,
                sanitize_eval_error(&err.to_string())
            )
        })?;
    let plan_total_ms = plan_start.elapsed().as_millis() as u64;

    let expanded_scene_brief =
        expand_macros_for_eval(&planned.brief.text, &case.character_name, user_name);
    let expanded_persona =
        expand_macros_for_eval(&case.character_persona, &case.character_name, user_name);
    let plan_a_system_prompt = if expanded_scene_brief.trim().is_empty() {
        expanded_persona
    } else {
        format!("{expanded_persona}\n\n{expanded_scene_brief}")
    };
    let plan_a_writer_est_tokens =
        estimate_chat_prompt_tokens(&plan_a_system_prompt, &writer_messages);
    let plan_a_context_score = FactScore::evaluate(
        &plan_a_system_prompt,
        &case.required_facts,
        &case.forbidden_leaks,
    );

    let trace_report = TurnTraceReport {
        total_source_entries: planned.trace.total_source_entries,
        filtered_background_only_count: planned.trace.filtered_background_only_count,
        filtered_system_only_count: planned.trace.filtered_system_only_count,
        blocked_guarded_predicates: planned.trace.blocked_guarded_predicates,
        ambiguous_quarantined_refs: planned.trace.ambiguous_quarantined_refs,
        rejected_false_positives: planned.trace.rejected_false_positives,
        candidate_unit_count: planned.trace.candidate_unit_count,
        ppr_promoted_units: planned.trace.ppr_promoted_units,
        verbatim_spans_fetched: planned.trace.verbatim_spans_fetched,
        brief_tokens: planned.trace.brief_tokens,
        effective_token_ceiling: planned.trace.effective_token_ceiling,
        degraded_to_compact_count: planned.trace.degraded_to_compact_count,
        degraded_to_pointer_count: planned.trace.degraded_to_pointer_count,
        reconstructor_prompt_tokens: planned.trace.reconstructor_prompt_tokens,
        reconstructor_completion_tokens: planned.trace.reconstructor_completion_tokens,
        local_stage_ms: planned.trace.local_stage_ms,
        llm_stage_ms: planned.trace.llm_stage_ms,
        diagnostics: planned
            .trace
            .diagnostics
            .into_iter()
            .map(|diag| sanitize_eval_error(&diag))
            .collect(),
    };

    let mut plan_a = PlanAEvalResult {
        compile: compile_metrics,
        plan_total_ms,
        trace: trace_report,
        scene_brief: expanded_scene_brief,
        included_unit_ids: planned.brief.included_unit_ids,
        dropped_unit_ids: planned.brief.dropped_unit_ids,
        writer_prompt_estimated_tokens: plan_a_writer_est_tokens,
        writer_prompt_api_tokens: 0,
        writer_completion_api_tokens: 0,
        writer_latency_ms: 0,
        total_turn_tokens: 0,
        answer: None,
        answer_score: None,
        context_score: plan_a_context_score,
        error: None,
    };

    if !cli.dry_run
        && let Some(client) = provider_llm
    {
        let start = Instant::now();
        match client
            .complete_chat_messages(
                &plan_a_system_prompt,
                &writer_messages,
                writer_max_tokens,
                WRITER_TEMPERATURE,
            )
            .await
        {
            Ok(resp) => {
                plan_a.writer_latency_ms = start.elapsed().as_millis() as u64;
                plan_a.writer_prompt_api_tokens = resp.prompt_tokens;
                plan_a.writer_completion_api_tokens = resp.completion_tokens;
                plan_a.answer_score = Some(FactScore::evaluate(
                    &resp.text,
                    &case.required_facts,
                    &case.forbidden_leaks,
                ));
                plan_a.answer = Some(resp.text);
            }
            Err(err) => {
                plan_a.writer_latency_ms = start.elapsed().as_millis() as u64;
                plan_a.error = Some(sanitize_eval_error(&err.to_string()));
            }
        }
    }

    let baseline_writer_tokens = effective_tokens(
        baseline.writer_prompt_api_tokens,
        baseline.writer_prompt_estimated_tokens,
    );
    let plan_a_writer_tokens = effective_tokens(
        plan_a.writer_prompt_api_tokens,
        plan_a.writer_prompt_estimated_tokens,
    );
    let reconstructor_tokens =
        plan_a.trace.reconstructor_prompt_tokens + plan_a.trace.reconstructor_completion_tokens;
    plan_a.total_turn_tokens = plan_a_writer_tokens + reconstructor_tokens;

    let worldinfo_reduction_pct = if baseline.worldinfo_estimated_tokens > 0 {
        (1.0 - (plan_a.trace.brief_tokens as f64 / baseline.worldinfo_estimated_tokens as f64))
            * 100.0
    } else {
        0.0
    };
    let writer_prompt_reduction_pct = if baseline_writer_tokens > 0 {
        (1.0 - (plan_a_writer_tokens as f64 / baseline_writer_tokens as f64)) * 100.0
    } else {
        0.0
    };

    println!(
        "  [Token Transparency] Base(card+preset+chat) est={} tok | Baseline WI est tok={} vs Plan A <scene_brief> est tok={} (Pure WI Reduct={:.1}%) | Full Prompt API tok: Baseline={} (est={}) vs Plan A={} (est={})",
        base_prompt_estimated_tokens,
        baseline.worldinfo_estimated_tokens,
        plan_a.trace.brief_tokens,
        worldinfo_reduction_pct,
        baseline.writer_prompt_api_tokens,
        baseline.writer_prompt_estimated_tokens,
        plan_a.writer_prompt_api_tokens,
        plan_a.writer_prompt_estimated_tokens,
    );

    Ok(CaseEvalReport {
        id: case.id.to_string(),
        title: case.title.to_string(),
        suite: case.suite.to_string(),
        description: case.description.to_string(),
        needs_verbatim_detail: case.needs_verbatim_detail,
        total_source_entries,
        raw_corpus_tokens,
        base_prompt_estimated_tokens,
        required_fact_count: case.required_facts.len(),
        forbidden_leak_count: case.forbidden_leaks.len(),
        baseline,
        plan_a,
        worldinfo_reduction_pct,
        writer_prompt_reduction_pct,
    })
}

fn effective_tokens(api_tokens: usize, estimated_tokens: usize) -> usize {
    if api_tokens > 0 {
        api_tokens
    } else {
        estimated_tokens
    }
}

fn clip_preview(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}\n... [truncated {remaining} chars]", remaining = count - max_chars)
}

fn print_summary_table(reports: &[CaseEvalReport], dry_run: bool) {
    println!();
    println!("{}", "=".repeat(150));
    println!(
        "SUMMARY TABLE ({})",
        if dry_run {
            "DRY-RUN: Writer tokens are fast-estimated; facts/leaks scored on assembled context"
        } else {
            "LIVE A/B: Writer tokens use API usage when reported; facts/leaks scored on verbatim Writer answers"
        }
    );
    println!("{}", "=".repeat(152));
    println!(
        "{:<44} | {:>9} | {:>9} | {:>10} | {:>7} | {:>11} | {:>11} | {:>10} | {:>10}",
        "Case ID",
        "Base Tok",
        "PlanA Tok",
        "PlanA Tot",
        "Reduct%",
        "Base F/L",
        "PlanA F/L",
        "Base ms",
        "PlanA ms",
    );
    println!("{}", "-".repeat(152));

    let mut sum_base_tok = 0usize;
    let mut sum_plana_tok = 0usize;
    let mut sum_plana_tot = 0usize;
    let mut sum_req_facts = 0usize;
    let mut sum_base_hits = 0usize;
    let mut sum_base_leaks = 0usize;
    let mut sum_plana_hits = 0usize;
    let mut sum_plana_leaks = 0usize;
    let mut sum_base_ms = 0u64;
    let mut sum_plana_ms = 0u64;

    for r in reports {
        let base_tok = effective_tokens(
            r.baseline.writer_prompt_api_tokens,
            r.baseline.writer_prompt_estimated_tokens,
        );
        let plana_tok = effective_tokens(
            r.plan_a.writer_prompt_api_tokens,
            r.plan_a.writer_prompt_estimated_tokens,
        );
        let plana_tot = r.plan_a.total_turn_tokens;

        let base_score = r
            .baseline
            .answer_score
            .as_ref()
            .unwrap_or(&r.baseline.context_score);
        let plana_score = r
            .plan_a
            .answer_score
            .as_ref()
            .unwrap_or(&r.plan_a.context_score);

        let base_fl = format!(
            "{}/{} L:{}",
            base_score.facts_hit.len(),
            r.required_fact_count,
            base_score.forbidden_leaks_found.len()
        );
        let plana_fl = format!(
            "{}/{} L:{}",
            plana_score.facts_hit.len(),
            r.required_fact_count,
            plana_score.forbidden_leaks_found.len()
        );

        let base_ms = r.baseline.writer_latency_ms;
        let plana_ms = r.plan_a.plan_total_ms + r.plan_a.writer_latency_ms;

        sum_base_tok += base_tok;
        sum_plana_tok += plana_tok;
        sum_plana_tot += plana_tot;
        sum_req_facts += r.required_fact_count;
        sum_base_hits += base_score.facts_hit.len();
        sum_base_leaks += base_score.forbidden_leaks_found.len();
        sum_plana_hits += plana_score.facts_hit.len();
        sum_plana_leaks += plana_score.forbidden_leaks_found.len();
        sum_base_ms += base_ms;
        sum_plana_ms += plana_ms;

        println!(
            "{:<44} | {:>9} | {:>9} | {:>10} | {:>6.1}% | {:>11} | {:>11} | {:>10} | {:>10}",
            r.id,
            base_tok,
            plana_tok,
            plana_tot,
            r.writer_prompt_reduction_pct,
            base_fl,
            plana_fl,
            base_ms,
            plana_ms,
        );
    }

    let total_reduction = if sum_base_tok > 0 {
        (1.0 - (sum_plana_tok as f64 / sum_base_tok as f64)) * 100.0
    } else {
        0.0
    };
    println!("{}", "-".repeat(152));
    println!(
        "{:<44} | {:>9} | {:>9} | {:>10} | {:>6.1}% | {:>11} | {:>11} | {:>10} | {:>10}",
        "TOTAL",
        sum_base_tok,
        sum_plana_tok,
        sum_plana_tot,
        total_reduction,
        format!("{sum_base_hits}/{sum_req_facts} L:{sum_base_leaks}"),
        format!("{sum_plana_hits}/{sum_req_facts} L:{sum_plana_leaks}"),
        sum_base_ms,
        sum_plana_ms,
    );
    println!("{}", "=".repeat(152));
}

fn print_case_details(r: &CaseEvalReport) {
    println!();
    println!("{}", "#".repeat(100));
    println!("CASE [{}] — {} ({})", r.id, r.title, r.suite);
    println!("Description: {}", r.description);
    println!(
        "Corpus: {} entries, ~{} raw tokens | Needs Verbatim: {}",
        r.total_source_entries, r.raw_corpus_tokens, r.needs_verbatim_detail
    );
    println!("{}", "-".repeat(100));

    println!(
        "[Offline Compile] {} ms | IR ~{} tok ({:.1}% compression) | cached={} local={} llm={} non_fg_filtered={} | units={} triples={} | compile_llm_tok={}+{}",
        r.plan_a.compile.compile_ms,
        r.plan_a.compile.compiled_ir_tokens,
        r.plan_a.compile.ir_compression_pct,
        r.plan_a.compile.entries_skipped_cached,
        r.plan_a.compile.entries_compiled_local,
        r.plan_a.compile.entries_compiled_llm,
        r.plan_a.compile.entries_filtered_non_foreground,
        r.plan_a.compile.units_produced,
        r.plan_a.compile.triples_produced,
        r.plan_a.compile.llm_prompt_tokens,
        r.plan_a.compile.llm_completion_tokens,
    );
    if !r.plan_a.compile.diagnostics.is_empty() {
        println!(
            "  compile diagnostics: {:?}",
            r.plan_a.compile.diagnostics
        );
    }

    let t = &r.plan_a.trace;
    println!(
        "[Online Plan] total={} ms (local={} ms, llm={} ms) | candidates={} | brief={}/{} tok (lod1={} lod2={}) | reconstructor_tok={}+{}",
        r.plan_a.plan_total_ms,
        t.local_stage_ms,
        t.llm_stage_ms,
        t.candidate_unit_count,
        t.brief_tokens,
        t.effective_token_ceiling,
        t.degraded_to_compact_count,
        t.degraded_to_pointer_count,
        t.reconstructor_prompt_tokens,
        t.reconstructor_completion_tokens,
    );
    println!(
        "  stripped_bg_only={} | stripped_sys_only={} | blocked_guarded={:?}",
        t.filtered_background_only_count,
        t.filtered_system_only_count,
        t.blocked_guarded_predicates,
    );
    println!("  ambiguous_quarantined: {:?}", t.ambiguous_quarantined_refs);
    println!("  rejected_false_positives: {:?}", t.rejected_false_positives);
    println!("  ppr_promoted_units: {:?}", t.ppr_promoted_units);
    println!("  verbatim_spans_fetched: {:?}", t.verbatim_spans_fetched);
    if !t.diagnostics.is_empty() {
        println!("  planner diagnostics: {:?}", t.diagnostics);
    }

    println!();
    println!("--- Plan A <scene_brief> Preview ({} est tok) ---", t.brief_tokens);
    println!("{}", clip_preview(&r.plan_a.scene_brief, SCENE_BRIEF_PREVIEW_CHARS));

    println!();
    println!(
        "--- Context Overhead Breakdown: Base System+Chat ~{} tok | Baseline WI est tok={} vs Plan A <scene_brief> est tok={} (Pure WI Reduction={:.1}%) ---",
        r.base_prompt_estimated_tokens,
        r.baseline.worldinfo_estimated_tokens,
        t.brief_tokens,
        r.worldinfo_reduction_pct,
    );
    println!(
        "--- Legacy Baseline Summary: activated={} (const={}, direct={}, recursive={}) | Baseline WI est tok={} | Full Prompt est={} api={} | {} ms ---",
        r.baseline.activated_entry_count,
        r.baseline.constant_hits,
        r.baseline.keyword_direct_hits,
        r.baseline.keyword_recursive_hits,
        r.baseline.worldinfo_estimated_tokens,
        r.baseline.writer_prompt_estimated_tokens,
        r.baseline.writer_prompt_api_tokens,
        r.baseline.writer_latency_ms,
    );
    if let Some(ref err) = r.baseline.error {
        println!("  [BASELINE ERROR] {}", sanitize_eval_error(err));
    }
    if let Some(ref score) = r.baseline.answer_score {
        println!(
            "  Baseline Answer Score: hits={:?} | missed={:?} | leaks={:?}",
            score.facts_hit, score.facts_missed, score.forbidden_leaks_found
        );
    } else {
        let score_label = if r.baseline.error.is_some() {
            "Baseline Context Score (fallback)"
        } else {
            "Baseline Context Score (dry-run)"
        };
        println!(
            "  {score_label}: hits={:?} | missed={:?} | leaks={:?}",
            r.baseline.context_score.facts_hit,
            r.baseline.context_score.facts_missed,
            r.baseline.context_score.forbidden_leaks_found
        );
    }
    if let Some(ref answer) = r.baseline.answer {
        println!("[Baseline Verbatim Answer]\n{answer}");
    }

    println!();
    println!(
        "--- Plan A Writer Summary: <scene_brief> est tok={} | Full Prompt est={} api={} | Reconstructor+Writer Total={} | Full Reduction={:.1}% (Pure WI={:.1}%) | {} ms ---",
        t.brief_tokens,
        r.plan_a.writer_prompt_estimated_tokens,
        r.plan_a.writer_prompt_api_tokens,
        r.plan_a.total_turn_tokens,
        r.writer_prompt_reduction_pct,
        r.worldinfo_reduction_pct,
        r.plan_a.writer_latency_ms,
    );
    if let Some(ref err) = r.plan_a.error {
        println!("  [PLAN A ERROR] {}", sanitize_eval_error(err));
    }
    if let Some(ref score) = r.plan_a.answer_score {
        println!(
            "  Plan A Answer Score: hits={:?} | missed={:?} | leaks={:?}",
            score.facts_hit, score.facts_missed, score.forbidden_leaks_found
        );
    } else {
        println!(
            "  Plan A Context Score (dry-run): hits={:?} | missed={:?} | leaks={:?}",
            r.plan_a.context_score.facts_hit,
            r.plan_a.context_score.facts_missed,
            r.plan_a.context_score.forbidden_leaks_found
        );
    }
    if let Some(ref answer) = r.plan_a.answer {
        println!("[Plan A Verbatim Answer]\n{answer}");
    }
}

async fn run_global_worldbook_sweep(
    assets: &RealArknightsTavernAssets,
    workspace: &LoadedTavernWorkspace,
    compiled: &CompiledCorpusSnapshot,
    world_compiler_service: &WorldCompilerService,
    cli: &CliArgs,
    provider_llm: Option<&ChatCompletionCompilerLlmClient>,
) -> Result<GlobalSweepReport, String> {
    let scoped_books: Vec<(WorldBookScope, String)> = workspace
        .shared_books
        .iter()
        .map(|(scope, name, _)| (*scope, name.clone()))
        .collect();
    let pinned_turn_contract_ids =
        collect_pinned_turn_contract_unit_ids(&workspace.shared_books, &compiled.compiled_units);

    let units_by_entry: HashSet<(String, i64)> = compiled
        .compiled_units
        .iter()
        .map(|u| (u.book_name.clone(), u.uid))
        .collect();
    let foreground_keys: HashSet<(String, i64)> = compiled
        .compiled_entries
        .iter()
        .filter(|rec| {
            rec.audience == EntryAudience::Foreground
                && units_by_entry.contains(&(rec.book_name.clone(), rec.uid))
        })
        .map(|rec| (rec.book_name.clone(), rec.uid))
        .collect();

    let (token_budget, available_context_tokens) = match cli.budget {
        Some(explicit) => (explicit, None),
        None => (0, Some(DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS)),
    };
    let llm_trait_opt: Option<&dyn WorldCompilerLlmClient> =
        provider_llm.map(|client| client as &dyn WorldCompilerLlmClient);

    let filter_needle = cli.case_filter.as_deref().map(str::to_lowercase);
    let mut rng = SplitMix64::new(cli.sample_seed);
    let mut global_books_swept = 0usize;
    let mut probes = Vec::<GlobalBookProbeResult>::new();

    for (scope, book_name, entries) in &workspace.shared_books {
        if *scope != WorldBookScope::Global {
            continue;
        }
        let sampled = sample_global_book_entries(
            book_name,
            entries,
            &foreground_keys,
            &mut rng,
            GLOBAL_SWEEP_SAMPLES_PER_BOOK,
        );
        if let Some(ref needle) = filter_needle
            && !book_name.to_lowercase().contains(needle)
        {
            continue;
        }
        if sampled.is_empty() {
            continue;
        }
        global_books_swept += 1;

        for entry in sampled {
            let probe_user_input =
                build_global_sweep_probe_input(&assets.persona_name, book_name, entry);
            println!(
                "\n>>> [Global Sweep] book='{}' uid=#{} ({}) | query={}",
                book_name,
                entry.uid,
                clip_inline_chars(entry.comment.trim(), 24),
                probe_user_input,
            );

            let plan_start = Instant::now();
            let planned = world_compiler_service
                .plan_world_context(
                    &PlannedWorldContextRequest {
                        scoped_books: scoped_books.clone(),
                        chat_history: vec![],
                        user_input: probe_user_input.clone(),
                        active_anchors: vec![],
                        token_budget,
                        available_context_tokens,
                        use_llm_reconstructor: !cli.no_llm_plan,
                        enable_atomic_closure: true,
                    },
                    llm_trait_opt,
                )
                .await
                .map_err(|err| {
                    format!(
                        "plan_world_context failed during global sweep for '{}#{}': {}",
                        book_name,
                        entry.uid,
                        sanitize_eval_error(&err.to_string())
                    )
                })?;
            let plan_ms = plan_start.elapsed().as_millis() as u64;

            let entry_prefix = format!("{book_name}#{}#", entry.uid);
            let book_prefix = format!("{book_name}#");
            let target_entry_recalled = planned
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with(&entry_prefix));
            let target_book_recalled = planned
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with(&book_prefix));
            let turn_contracts_pinned = planned
                .brief
                .included_unit_ids
                .iter()
                .filter(|id| pinned_turn_contract_ids.contains(*id))
                .count();

            let diagnostics: Vec<String> = planned
                .trace
                .diagnostics
                .into_iter()
                .map(|d| sanitize_eval_error(&d))
                .collect();

            println!(
                "    result: entry_hit={} book_hit={} | brief={} tok | pin_tc={} | {} ms | units={:?}",
                target_entry_recalled,
                target_book_recalled,
                planned.trace.brief_tokens,
                turn_contracts_pinned,
                plan_ms,
                planned.brief.included_unit_ids,
            );

            probes.push(GlobalBookProbeResult {
                book_name: book_name.clone(),
                sampled_uid: entry.uid,
                sampled_comment: entry.comment.trim().to_string(),
                sampled_keys: entry.keys.clone(),
                probe_user_input,
                target_entry_recalled,
                target_book_recalled,
                included_unit_ids: planned.brief.included_unit_ids,
                brief_tokens: planned.trace.brief_tokens,
                plan_ms,
                turn_contracts_pinned,
                diagnostics,
            });
        }
    }

    let probes_run = probes.len();
    let target_entry_recall_hits = probes.iter().filter(|p| p.target_entry_recalled).count();
    let target_book_recall_hits = probes.iter().filter(|p| p.target_book_recalled).count();
    let target_entry_recall_pct = if probes_run > 0 {
        (target_entry_recall_hits as f64 / probes_run as f64) * 100.0
    } else {
        0.0
    };
    let target_book_recall_pct = if probes_run > 0 {
        (target_book_recall_hits as f64 / probes_run as f64) * 100.0
    } else {
        0.0
    };

    Ok(GlobalSweepReport {
        sample_seed: cli.sample_seed,
        total_mounted_books: workspace.summary.loaded_book_count,
        total_mounted_enabled_entries: workspace.summary.manifest.total_loaded_entries,
        global_books_swept,
        probes_run,
        target_entry_recall_hits,
        target_book_recall_hits,
        target_entry_recall_pct,
        target_book_recall_pct,
        compile: compiled.metrics.clone(),
        probes,
    })
}

fn print_global_sweep_summary(sweep: &GlobalSweepReport) {
    println!();
    println!("{}", "=".repeat(144));
    println!(
        "GLOBAL WORLDBOOK RANDOM-ENTRY RECALL SWEEP (seed={} | mounted={} books / {} enabled entries | swept={} global books / {} probes)",
        sweep.sample_seed,
        sweep.total_mounted_books,
        sweep.total_mounted_enabled_entries,
        sweep.global_books_swept,
        sweep.probes_run,
    );
    println!("{}", "=".repeat(144));
    println!(
        "{:<30} | {:>5} | {:<18} | {:>8} | {:>7} | {:>8} | {:>5} | {:>7} | Probe Preview",
        "Global Book",
        "UID",
        "Comment",
        "EntryHit",
        "BookHit",
        "BriefTok",
        "PinTC",
        "Plan ms",
    );
    println!("{}", "-".repeat(144));

    let mut sum_brief_tok = 0usize;
    let mut sum_plan_ms = 0u64;
    for probe in &sweep.probes {
        sum_brief_tok += probe.brief_tokens;
        sum_plan_ms += probe.plan_ms;
        println!(
            "{:<30} | {:>5} | {:<18} | {:>8} | {:>7} | {:>8} | {:>5} | {:>7} | {}",
            clip_inline_chars(&probe.book_name, 26),
            probe.sampled_uid,
            clip_inline_chars(
                if probe.sampled_comment.is_empty() {
                    "(untitled)"
                } else {
                    &probe.sampled_comment
                },
                16
            ),
            if probe.target_entry_recalled { "YES" } else { "NO" },
            if probe.target_book_recalled { "YES" } else { "NO" },
            probe.brief_tokens,
            probe.turn_contracts_pinned,
            probe.plan_ms,
            clip_inline_chars(&probe.probe_user_input, 42),
        );
    }

    let avg_brief_tok = sum_brief_tok.checked_div(sweep.probes_run).unwrap_or(0);
    let avg_plan_ms = sum_plan_ms.checked_div(sweep.probes_run as u64).unwrap_or(0);
    println!("{}", "-".repeat(144));
    println!(
        "{:<30} | {:>5} | {:<18} | {:>8} | {:>7} | {:>8} | {:>5} | {:>7} | Entry={:.1}% Book={:.1}%",
        "TOTAL / RECALL",
        sweep.probes_run,
        format!("{} books", sweep.global_books_swept),
        format!("{}/{}", sweep.target_entry_recall_hits, sweep.probes_run),
        format!("{}/{}", sweep.target_book_recall_hits, sweep.probes_run),
        format!("avg {avg_brief_tok}"),
        "-",
        format!("avg {avg_plan_ms}"),
        sweep.target_entry_recall_pct,
        sweep.target_book_recall_pct,
    );
    println!("{}", "=".repeat(144));
}

async fn run_multi_turn_tavern_sessions(
    assets: &RealArknightsTavernAssets,
    workspace: &LoadedTavernWorkspace,
    compiled: &CompiledCorpusSnapshot,
    world_compiler_service: &WorldCompilerService,
    cli: &CliArgs,
    provider_llm: Option<&ChatCompletionCompilerLlmClient>,
) -> Result<Vec<MultiTurnSessionReport>, String> {
    let all_sessions = build_real_arknights_multi_turn_sessions(&assets.persona_name);
    let selected_sessions: Vec<MultiTurnSessionSpec> = match cli.case_filter.as_deref() {
        Some(filter) => {
            let needle = filter.to_lowercase();
            all_sessions
                .into_iter()
                .filter(|s| {
                    s.session_id.to_lowercase().contains(&needle)
                        || s.title.to_lowercase().contains(&needle)
                })
                .collect()
        }
        None => all_sessions,
    };

    let scoped_books: Vec<(WorldBookScope, String)> = workspace
        .shared_books
        .iter()
        .map(|(scope, name, _)| (*scope, name.clone()))
        .collect();
    let pinned_turn_contract_ids =
        collect_pinned_turn_contract_unit_ids(&workspace.shared_books, &compiled.compiled_units);
    let (token_budget, available_context_tokens) = match cli.budget {
        Some(explicit) => (explicit, None),
        None => (0, Some(DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS)),
    };
    let llm_trait_opt: Option<&dyn WorldCompilerLlmClient> =
        provider_llm.map(|client| client as &dyn WorldCompilerLlmClient);

    let mut session_reports = Vec::<MultiTurnSessionReport>::with_capacity(selected_sessions.len());

    for session in selected_sessions {
        println!();
        println!("{}", "#".repeat(108));
        println!("MULTI-TURN SESSION [{}] — {}", session.session_id, session.title);
        println!("{}", "#".repeat(108));

        let mut session_history = Vec::<(String, String)>::new();
        let mut turn_reports = Vec::<MultiTurnTurnReport>::with_capacity(session.turns.len());

        let mut expected_books_total = 0usize;
        let mut expected_books_hit_sum = 0usize;
        let mut forbidden_book_leaks_total = 0usize;
        let mut required_facts_total = 0usize;
        let mut required_facts_hit_sum = 0usize;
        let mut forbidden_leaks_total = 0usize;

        for (idx, turn) in session.turns.into_iter().enumerate() {
            let turn_index = idx + 1;
            let history_messages_in = session_history.len();
            println!(
                "\n>>> [{}/T{}] {} (history_msgs={})",
                session.session_id, turn_index, turn.turn_id, history_messages_in
            );

            let plan_start = Instant::now();
            let planned = world_compiler_service
                .plan_world_context(
                    &PlannedWorldContextRequest {
                        scoped_books: scoped_books.clone(),
                        chat_history: session_history.clone(),
                        user_input: turn.user_input.clone(),
                        active_anchors: vec![],
                        token_budget,
                        available_context_tokens,
                        use_llm_reconstructor: !cli.no_llm_plan,
                        enable_atomic_closure: true,
                    },
                    llm_trait_opt,
                )
                .await
                .map_err(|err| {
                    format!(
                        "plan_world_context failed in session '{}' turn '{}': {}",
                        session.session_id,
                        turn.turn_id,
                        sanitize_eval_error(&err.to_string())
                    )
                })?;
            let plan_total_ms = plan_start.elapsed().as_millis() as u64;

            let expanded_scene_brief = expand_macros_for_eval(
                &planned.brief.text,
                &assets.character_name,
                &assets.persona_name,
            );
            let turn_system_prompt = if expanded_scene_brief.trim().is_empty() {
                workspace.system_prompt_base.clone()
            } else {
                format!("{}\n\n{}", workspace.system_prompt_base, expanded_scene_brief)
            };

            let mut turn_messages = Vec::with_capacity(session_history.len() + 1);
            turn_messages.extend(session_history.iter().cloned());
            turn_messages.push(("user".to_string(), turn.user_input.clone()));

            let writer_prompt_estimated_tokens =
                estimate_chat_prompt_tokens(&turn_system_prompt, &turn_messages);
            let turn_contracts_pinned = planned
                .brief
                .included_unit_ids
                .iter()
                .filter(|id| pinned_turn_contract_ids.contains(*id))
                .count();

            let (expected_books_hit, expected_books_missed, forbidden_books_leaked) =
                evaluate_unit_prefixes(
                    &planned.brief.included_unit_ids,
                    &turn.expected_book_prefixes,
                    &turn.forbidden_book_prefixes,
                );

            let context_score = FactScore::evaluate(
                &turn_system_prompt,
                &turn.required_facts,
                &turn.forbidden_leaks,
            );

            let mut writer_prompt_api_tokens = 0usize;
            let mut writer_completion_api_tokens = 0usize;
            let mut writer_latency_ms = 0u64;
            let mut answer: Option<String> = None;
            let mut answer_score: Option<FactScore> = None;
            let mut error: Option<String> = None;
            let mut used_fallback_reply = false;

            let assistant_reply_for_history = if !cli.dry_run
                && let Some(client) = provider_llm
            {
                let start = Instant::now();
                match client
                    .complete_chat_messages(
                        &turn_system_prompt,
                        &turn_messages,
                        WRITER_MAX_TOKENS_TAVERN,
                        WRITER_TEMPERATURE,
                    )
                    .await
                {
                    Ok(resp) => {
                        writer_latency_ms = start.elapsed().as_millis() as u64;
                        writer_prompt_api_tokens = resp.prompt_tokens;
                        writer_completion_api_tokens = resp.completion_tokens;
                        answer_score = Some(FactScore::evaluate(
                            &resp.text,
                            &turn.required_facts,
                            &turn.forbidden_leaks,
                        ));
                        answer = Some(resp.text.clone());
                        resp.text
                    }
                    Err(err) => {
                        writer_latency_ms = start.elapsed().as_millis() as u64;
                        error = Some(sanitize_eval_error(&err.to_string()));
                        used_fallback_reply = true;
                        turn.dry_run_fallback_reply.clone()
                    }
                }
            } else {
                used_fallback_reply = true;
                turn.dry_run_fallback_reply.clone()
            };

            let writer_effective =
                effective_tokens(writer_prompt_api_tokens, writer_prompt_estimated_tokens);
            let total_turn_tokens = writer_effective
                + planned.trace.reconstructor_prompt_tokens
                + planned.trace.reconstructor_completion_tokens;

            let active_score = answer_score.as_ref().unwrap_or(&context_score);
            expected_books_total += turn.expected_book_prefixes.len();
            expected_books_hit_sum += expected_books_hit.len();
            forbidden_book_leaks_total += forbidden_books_leaked.len();
            required_facts_total += turn.required_facts.len();
            required_facts_hit_sum += active_score.facts_hit.len();
            forbidden_leaks_total += active_score.forbidden_leaks_found.len();

            let diagnostics: Vec<String> = planned
                .trace
                .diagnostics
                .into_iter()
                .map(|d| sanitize_eval_error(&d))
                .collect();

            let turn_report = MultiTurnTurnReport {
                turn_index,
                turn_id: turn.turn_id.to_string(),
                user_input: turn.user_input.clone(),
                history_messages_in,
                plan_total_ms,
                brief_tokens: planned.trace.brief_tokens,
                effective_token_ceiling: planned.trace.effective_token_ceiling,
                reconstructor_prompt_tokens: planned.trace.reconstructor_prompt_tokens,
                reconstructor_completion_tokens: planned.trace.reconstructor_completion_tokens,
                turn_contracts_pinned,
                included_unit_ids: planned.brief.included_unit_ids,
                dropped_unit_ids: planned.brief.dropped_unit_ids,
                expected_book_prefixes: turn
                    .expected_book_prefixes
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                expected_books_hit,
                expected_books_missed,
                forbidden_book_prefixes: turn
                    .forbidden_book_prefixes
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                forbidden_books_leaked,
                scene_brief: expanded_scene_brief,
                writer_prompt_estimated_tokens,
                writer_prompt_api_tokens,
                writer_completion_api_tokens,
                writer_latency_ms,
                total_turn_tokens,
                used_fallback_reply,
                answer,
                answer_score,
                context_score,
                diagnostics,
                error,
            };

            print_multi_turn_turn_details(&turn_report);
            turn_reports.push(turn_report);

            // Carry actual turn exchange forward into the next turn's chat_history.
            session_history.push(("user".to_string(), turn.user_input));
            session_history.push(("assistant".to_string(), assistant_reply_for_history));
        }

        session_reports.push(MultiTurnSessionReport {
            session_id: session.session_id.to_string(),
            title: session.title.to_string(),
            turns_run: turn_reports.len(),
            expected_books_total,
            expected_books_hit: expected_books_hit_sum,
            forbidden_book_leaks_total,
            required_facts_total,
            required_facts_hit: required_facts_hit_sum,
            forbidden_leaks_total,
            turns: turn_reports,
        });
    }

    Ok(session_reports)
}

fn print_multi_turn_turn_details(t: &MultiTurnTurnReport) {
    println!(
        "  [Plan] {} ms | brief={}/{} tok | pin_tc={} | recon_tok={}+{} | included_units={:?}",
        t.plan_total_ms,
        t.brief_tokens,
        t.effective_token_ceiling,
        t.turn_contracts_pinned,
        t.reconstructor_prompt_tokens,
        t.reconstructor_completion_tokens,
        t.included_unit_ids,
    );
    println!(
        "  [Book Gates] expected_hit={:?} missed={:?} | forbidden_leaked={:?}",
        t.expected_books_hit, t.expected_books_missed, t.forbidden_books_leaked
    );
    if !t.diagnostics.is_empty() {
        println!("  [Diagnostics] {:?}", t.diagnostics);
    }
    println!(
        "  --- <scene_brief> Preview ({} est tok) ---\n{}",
        t.brief_tokens,
        clip_preview(&t.scene_brief, 900)
    );
    if let Some(ref err) = t.error {
        println!("  [WRITER ERROR] {}", sanitize_eval_error(err));
    }
    if let Some(ref score) = t.answer_score {
        println!(
            "  [Writer Live] api_tok={}+{} | {} ms | hits={:?} missed={:?} leaks={:?}",
            t.writer_prompt_api_tokens,
            t.writer_completion_api_tokens,
            t.writer_latency_ms,
            score.facts_hit,
            score.facts_missed,
            score.forbidden_leaks_found,
        );
    } else {
        println!(
            "  [Context Score ({})] est_tok={} | hits={:?} missed={:?} leaks={:?}",
            if t.error.is_some() {
                "fallback-after-error"
            } else {
                "dry-run"
            },
            t.writer_prompt_estimated_tokens,
            t.context_score.facts_hit,
            t.context_score.facts_missed,
            t.context_score.forbidden_leaks_found,
        );
    }
    if let Some(ref answer) = t.answer {
        println!("  [Writer Verbatim Answer]\n{}", clip_preview(answer, 1200));
    }
}

fn print_multi_turn_summary(sessions: &[MultiTurnSessionReport], dry_run: bool) {
    let total_turns: usize = sessions.iter().map(|s| s.turns_run).sum();
    println!();
    println!("{}", "=".repeat(146));
    println!(
        "STATEFUL MULTI-TURN REAL-TAVERN SUMMARY ({} sessions, {} turns | mode={})",
        sessions.len(),
        total_turns,
        if dry_run {
            "DRY-RUN (Facts/Leaks=context_score; fallback assistant replies carried in chat_history)"
        } else {
            "LIVE (Facts/Leaks=answer_score when Fallback=no, else context_score; live Writer replies carried)"
        }
    );
    println!("{}", "=".repeat(146));
    println!(
        "{:<42} | {:>4} | {:>8} | {:>5} | {:>7} | {:>7} | {:>8} | {:>9} | {:>7} | {:>5} | {:>8}",
        "Session / Turn",
        "Hist",
        "BriefTok",
        "PinTC",
        "Plan ms",
        "Writ ms",
        "ExpBooks",
        "ForbBooks",
        "Facts",
        "Leaks",
        "Fallback",
    );
    println!("{}", "-".repeat(146));

    let mut sum_exp_hit = 0usize;
    let mut sum_exp_tot = 0usize;
    let mut sum_forb_books = 0usize;
    let mut sum_facts_hit = 0usize;
    let mut sum_facts_tot = 0usize;
    let mut sum_leaks = 0usize;
    let mut sum_fallbacks = 0usize;
    let mut sum_plan_ms = 0u64;
    let mut sum_writer_ms = 0u64;

    for session in sessions {
        for t in &session.turns {
            let score = t.answer_score.as_ref().unwrap_or(&t.context_score);
            let req_total = score.facts_hit.len() + score.facts_missed.len();
            let exp_total = t.expected_book_prefixes.len();

            sum_exp_hit += t.expected_books_hit.len();
            sum_exp_tot += exp_total;
            sum_forb_books += t.forbidden_books_leaked.len();
            sum_facts_hit += score.facts_hit.len();
            sum_facts_tot += req_total;
            sum_leaks += score.forbidden_leaks_found.len();
            sum_fallbacks += usize::from(t.used_fallback_reply);
            sum_plan_ms += t.plan_total_ms;
            sum_writer_ms += t.writer_latency_ms;

            println!(
                "{:<42} | {:>4} | {:>8} | {:>5} | {:>7} | {:>7} | {:>8} | {:>9} | {:>7} | {:>5} | {:>8}",
                clip_inline_chars(&format!("{}: {}", session.session_id, t.turn_id), 42),
                t.history_messages_in,
                t.brief_tokens,
                t.turn_contracts_pinned,
                t.plan_total_ms,
                t.writer_latency_ms,
                format!("{}/{exp_total}", t.expected_books_hit.len()),
                t.forbidden_books_leaked.len(),
                format!("{}/{req_total}", score.facts_hit.len()),
                score.forbidden_leaks_found.len(),
                if t.used_fallback_reply { "yes" } else { "no" },
            );
        }
    }

    println!("{}", "-".repeat(146));
    println!(
        "{:<42} | {:>4} | {:>8} | {:>5} | {:>7} | {:>7} | {:>8} | {:>9} | {:>7} | {:>5} | {:>8}",
        "TOTAL",
        "-",
        "-",
        "-",
        sum_plan_ms,
        sum_writer_ms,
        format!("{sum_exp_hit}/{sum_exp_tot}"),
        sum_forb_books,
        format!("{sum_facts_hit}/{sum_facts_tot}"),
        sum_leaks,
        sum_fallbacks,
    );
    println!("{}", "=".repeat(146));
}

fn sanitize_eval_error(raw: &str) -> String {
    // Strip raw multiline upstream bodies by keeping only the first non-empty line,
    // then delegate secret redaction, whitespace collapsing, and UTF-8 capping to
    // the shared `sanitize_text_for_log` single source of truth.
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    sanitize_text_for_log(first_line)
}

fn validate_report_filename(report_path: &Path) -> Result<String, String> {
    let raw_str = report_path.as_os_str().to_string_lossy();
    if raw_str.ends_with('/') || raw_str.ends_with('\\') {
        return Err(format!(
            "Refusing --json-report '{}': path must point to a .json file, not a directory",
            report_path.display()
        ));
    }

    let file_name = report_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "Refusing --json-report '{}': target must end with a valid UTF-8 .json file name",
                report_path.display()
            )
        })?;

    let lower = file_name.to_ascii_lowercase();
    const FORBIDDEN_SUBSTRINGS: [&str; 5] = [".db", ".sqlite", "-wal", "-shm", "-journal"];
    if FORBIDDEN_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return Err(format!(
            "Refusing --json-report '{}': file name must not contain database or SQLite sidecar patterns (.db, .sqlite, -wal, -shm, -journal)",
            report_path.display()
        ));
    }

    if !lower.ends_with(".json") || lower == ".json" {
        return Err(format!(
            "Refusing --json-report '{}': output file must have a .json extension",
            report_path.display()
        ));
    }

    Ok(file_name.to_string())
}

fn resolve_path_with_canonical_ancestor(path: &Path, require_dir_ancestor: bool) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map_err(|err| format!("Failed to resolve current working directory: {err}"))?
            .join(path)
    };

    let mut missing_tail = Vec::<OsString>::new();
    let mut cur = abs.as_path();
    let canonical_base = loop {
        match fs::symlink_metadata(cur) {
            Ok(meta) => {
                let resolved = fs::canonicalize(cur).map_err(|err| {
                    if meta.file_type().is_symlink() {
                        format!(
                            "Refusing path '{}': symlink '{}' cannot be resolved ({err})",
                            path.display(),
                            cur.display()
                        )
                    } else {
                        format!(
                            "Failed to canonicalize existing path '{}': {err}",
                            cur.display()
                        )
                    }
                })?;
                if require_dir_ancestor {
                    let resolved_meta = fs::metadata(&resolved).map_err(|err| {
                        format!(
                            "Failed to inspect ancestor '{}': {err}",
                            resolved.display()
                        )
                    })?;
                    if !resolved_meta.is_dir() {
                        return Err(format!(
                            "Refusing --json-report: ancestor '{}' is not a directory",
                            resolved.display()
                        ));
                    }
                }
                break resolved;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let Some(last) = cur.components().next_back() else {
                    return Err(format!(
                        "Unable to resolve existing ancestor for path '{}'",
                        path.display()
                    ));
                };
                match last {
                    Component::Normal(name) => missing_tail.push(name.to_os_string()),
                    Component::CurDir => {}
                    Component::ParentDir => {
                        return Err(format!(
                            "Refusing path '{}': '..' traversal under a non-existent directory is not allowed",
                            path.display()
                        ));
                    }
                    Component::RootDir | Component::Prefix(_) => {
                        return Err(format!(
                            "Unable to resolve existing root for path '{}'",
                            path.display()
                        ));
                    }
                }
                let Some(parent) = cur.parent() else {
                    return Err(format!(
                        "Unable to resolve existing ancestor for path '{}'",
                        path.display()
                    ));
                };
                cur = parent;
            }
            Err(err) => {
                return Err(format!(
                    "Failed to inspect path '{}': {err}",
                    cur.display()
                ));
            }
        }
    };

    let mut resolved = canonical_base;
    for component in missing_tail.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn collect_protected_roots(protected_data_root: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::<PathBuf>::new();
    if let Some(root) = protected_data_root {
        candidates.push(root.to_path_buf());
    }
    if let Some(app_root) = default_app_root() {
        if let Some(runtime_root) = read_runtime_json_data_root(&app_root) {
            candidates.push(runtime_root);
        }
        candidates.push(app_root);
    }

    let mut resolved_roots = Vec::<PathBuf>::new();
    for root in candidates {
        let resolved = resolve_path_with_canonical_ancestor(&root, false).unwrap_or(root);
        if !resolved_roots.contains(&resolved) {
            resolved_roots.push(resolved);
        }
    }
    resolved_roots
}

fn path_is_within(candidate: &Path, root: &Path) -> bool {
    if candidate.starts_with(root) {
        return true;
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let cand_parts: Vec<String> = candidate
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        let root_parts: Vec<String> = root
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        root_parts.len() <= cand_parts.len() && cand_parts[..root_parts.len()] == root_parts[..]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

fn validate_target_metadata(target: &Path, allow_overwrite: bool) -> Result<(), String> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Refusing to write --json-report to a symlink: '{}'",
                    target.display()
                ));
            }
            if meta.is_dir() {
                return Err(format!(
                    "Refusing to write --json-report to a directory: '{}'",
                    target.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "Refusing to write --json-report to a non-regular file: '{}'",
                    target.display()
                ));
            }
            #[cfg(unix)]
            if meta.nlink() > 1 {
                return Err(format!(
                    "Refusing to write --json-report to a hardlinked file (nlink={}): '{}'",
                    meta.nlink(),
                    target.display()
                ));
            }
            if !allow_overwrite {
                return Err(format!(
                    "Refusing to overwrite existing --json-report file '{}' (pass --overwrite-report to replace it)",
                    target.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "Failed to inspect --json-report target '{}': {err}",
            target.display()
        )),
    }
}

fn report_parent_dir(report_path: &Path) -> Result<PathBuf, String> {
    match report_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Ok(parent.to_path_buf()),
        _ => env::current_dir()
            .map_err(|err| format!("Failed to resolve current working directory: {err}")),
    }
}

fn validate_json_report_path(
    report_path: &Path,
    protected_data_root: Option<&Path>,
    allow_overwrite: bool,
) -> Result<PathBuf, String> {
    let file_name = validate_report_filename(report_path)?;
    validate_target_metadata(report_path, allow_overwrite)?;

    let raw_parent = report_parent_dir(report_path)?;
    let resolved_parent = resolve_path_with_canonical_ancestor(&raw_parent, true)?;
    let resolved_target = resolved_parent.join(&file_name);

    for protected_root in collect_protected_roots(protected_data_root) {
        if path_is_within(&resolved_parent, &protected_root)
            || path_is_within(&resolved_target, &protected_root)
        {
            return Err(format!(
                "Refusing to write --json-report '{}' inside protected TauriTavern data/app root '{}'",
                report_path.display(),
                protected_root.display()
            ));
        }
    }

    validate_target_metadata(&resolved_target, allow_overwrite)?;
    Ok(resolved_target)
}

fn write_json_report_safely(
    report_path: &Path,
    protected_data_root: Option<&Path>,
    allow_overwrite: bool,
    json_bytes: &[u8],
) -> Result<(), String> {
    // Validate strictly before creating any parent directory on disk.
    validate_json_report_path(report_path, protected_data_root, allow_overwrite)?;

    let raw_parent = report_parent_dir(report_path)?;
    fs::create_dir_all(&raw_parent).map_err(|err| {
        format!(
            "Failed to create parent directory for --json-report '{}': {err}",
            report_path.display()
        )
    })?;

    // Re-canonicalize the now-existing parent directory and re-check protected roots to close
    // symlink-swap gaps before opening the output file.
    let canonical_parent = fs::canonicalize(&raw_parent).map_err(|err| {
        format!(
            "Failed to canonicalize parent directory for --json-report '{}': {err}",
            report_path.display()
        )
    })?;
    let file_name = validate_report_filename(report_path)?;
    let safe_target = canonical_parent.join(&file_name);

    for protected_root in collect_protected_roots(protected_data_root) {
        if path_is_within(&canonical_parent, &protected_root)
            || path_is_within(&safe_target, &protected_root)
        {
            return Err(format!(
                "Refusing to write --json-report '{}' inside protected TauriTavern data/app root '{}'",
                report_path.display(),
                protected_root.display()
            ));
        }
    }

    validate_target_metadata(&safe_target, allow_overwrite)?;

    if !allow_overwrite {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            options.custom_flags(libc::O_NOFOLLOW);
        }

        let mut file = options.open(&safe_target).map_err(|err| {
            format!(
                "Failed to open --json-report '{}' safely: {err}",
                report_path.display()
            )
        })?;

        let opened_meta = file.metadata().map_err(|err| {
            format!(
                "Failed to inspect opened --json-report '{}': {err}",
                report_path.display()
            )
        })?;
        if !opened_meta.is_file() {
            return Err(format!(
                "Refusing to write --json-report '{}': opened target is not a regular file",
                report_path.display()
            ));
        }

        file.write_all(json_bytes).map_err(|err| {
            format!(
                "Failed to write --json-report '{}': {err}",
                report_path.display()
            )
        })?;
        file.flush().map_err(|err| {
            format!(
                "Failed to flush --json-report '{}': {err}",
                report_path.display()
            )
        })?;
        return Ok(());
    }

    // Overwrite path: never truncate an existing target inode in-place. Write to an exclusively
    // created sibling temp file and atomically replace only the directory entry via rename.
    const MAX_TMP_ATTEMPTS: usize = 64;
    let pid = std::process::id();
    let mut created_tmp: Option<(PathBuf, fs::File)> = None;
    for attempt in 0..MAX_TMP_ATTEMPTS {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = canonical_parent.join(format!(
            ".world_compiler_eval_{pid}_{nanos}_{attempt}.tmp.json"
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            options.custom_flags(libc::O_NOFOLLOW);
        }
        match options.open(&candidate) {
            Ok(file) => {
                created_tmp = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "Failed to create temporary file for --json-report '{}': {err}",
                    report_path.display()
                ));
            }
        }
    }

    let (tmp_path, mut tmp_file) = created_tmp.ok_or_else(|| {
        format!(
            "Failed to allocate unique temporary file for --json-report '{}' after {MAX_TMP_ATTEMPTS} attempts",
            report_path.display()
        )
    })?;

    let write_result: Result<(), String> = (|| {
        let opened_meta = tmp_file.metadata().map_err(|err| {
            format!(
                "Failed to inspect temporary file for --json-report '{}': {err}",
                report_path.display()
            )
        })?;
        if !opened_meta.is_file() {
            return Err(format!(
                "Refusing to write --json-report '{}': temporary target is not a regular file",
                report_path.display()
            ));
        }

        tmp_file.write_all(json_bytes).map_err(|err| {
            format!(
                "Failed to write temporary --json-report '{}': {err}",
                report_path.display()
            )
        })?;
        tmp_file.flush().map_err(|err| {
            format!(
                "Failed to flush temporary --json-report '{}': {err}",
                report_path.display()
            )
        })?;
        tmp_file.sync_all().map_err(|err| {
            format!(
                "Failed to sync temporary --json-report '{}': {err}",
                report_path.display()
            )
        })?;
        Ok(())
    })();

    drop(tmp_file);

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = validate_target_metadata(&safe_target, true) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, &safe_target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to atomically replace --json-report '{}': {err}",
            report_path.display()
        ));
    }

    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("world_compiler_eval error: {}", sanitize_eval_error(&err));
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let cli = CliArgs::parse()?;

    let host_paths = if cli.needs_isolated_db() {
        Some(resolve_host_data_paths(cli.data_root.as_deref())?)
    } else {
        resolve_host_data_paths(cli.data_root.as_deref()).ok()
    };
    let protected_data_root = host_paths
        .as_ref()
        .map(|paths| paths.data_root.as_path())
        .or(cli.data_root.as_deref());

    // Fail fast on unsafe/invalid --json-report paths before touching live snapshots or calling LLM APIs.
    if let Some(ref report_path) = cli.json_report {
        validate_json_report_path(report_path, protected_data_root, cli.overwrite_report)?;
        if let Some(explicit_root) = cli.data_root.as_deref()
            && protected_data_root != Some(explicit_root)
        {
            validate_json_report_path(report_path, Some(explicit_root), cli.overwrite_report)?;
        }
    }

    let (provider_runtime, all_cases, tavern_context) = if cli.real_db {
        let host_paths = host_paths
            .as_ref()
            .expect("host_paths resolved when --real-db is enabled");
        let runtime = IsolatedProviderRuntime::initialize(
            host_paths,
            &cli.model,
            cli.source.clone(),
            cli.needs_live_llm(),
        )
        .await?;
        println!(
            "Real-DB isolated runtime initialized from temporary snapshot of '{}' (source={}, model={}, proxy={}, grants={}, live_llm={})",
            host_paths.data_root.display(),
            runtime.resolved_source_label,
            cli.model,
            runtime.proxy_enabled,
            runtime.grants_loaded,
            cli.needs_live_llm(),
        );
        let cases = build_real_db_eval_cases(runtime.world_info_repo.as_ref()).await?;
        if cases.is_empty() {
            return Err(
                "No --real-db eval cases could be loaded (none of the 5 target primary books were found in the isolated library.db snapshot)"
                    .to_string(),
            );
        }
        (Some(runtime), cases, None)
    } else if cli.real_arknights_tavern {
        let host_paths = host_paths
            .as_ref()
            .expect("host_paths resolved when --real-arknights-tavern is enabled");
        let runtime = IsolatedProviderRuntime::initialize(
            host_paths,
            &cli.model,
            cli.source.clone(),
            cli.needs_live_llm(),
        )
        .await?;
        println!(
            "Real-Arknights-Tavern isolated runtime initialized from temporary snapshot of '{}' (source={}, model={}, proxy={}, grants={}, live_llm={})",
            host_paths.data_root.display(),
            runtime.resolved_source_label,
            cli.model,
            runtime.proxy_enabled,
            runtime.grants_loaded,
            cli.needs_live_llm(),
        );
        let assets = load_real_arknights_tavern_assets(&runtime.snap_db_path)?;
        let workspace =
            load_real_arknights_tavern_workspace(runtime.world_info_repo.as_ref(), &assets).await?;
        let manifest = &workspace.summary.manifest;
        println!(
            "Real Arknights Tavern assets loaded:\n  \
             character_card: '{}' (avatar='{}', linked_book='{}' [{} enabled entries], desc={} chars)\n  \
             user_persona: '{}' (avatar='{}', desc={} chars, lorebook={})\n  \
             active_preset: '{}' (blocks_loaded={}, chars_loaded={})\n  \
             globalSelect: {}/{} loaded ({} all-disabled, {} total books, {} total enabled entries, ~{} raw tok, base_system_prompt ~{} est tok)",
            manifest.character_card_name,
            manifest.character_avatar,
            manifest.linked_world_book,
            manifest.linked_world_book_entries,
            assets.character_description.chars().count(),
            manifest.persona_name,
            manifest.persona_avatar,
            manifest.persona_description_chars,
            manifest.persona_lorebook.as_deref().unwrap_or("(none)"),
            manifest.active_preset_name,
            manifest.preset_blocks_loaded,
            manifest.preset_chars_loaded,
            manifest.global_books_loaded.len(),
            manifest.global_select_configured.len(),
            manifest.global_books_all_disabled.len(),
            workspace.summary.loaded_book_count,
            manifest.total_loaded_entries,
            workspace.summary.total_raw_tokens,
            workspace.summary.base_system_prompt_tokens,
        );
        if !manifest.global_books_all_disabled.is_empty() {
            println!(
                "  global_books_all_disabled: {:?}",
                manifest.global_books_all_disabled
            );
        }
        let cases = workspace.cases.clone();
        (Some(runtime), cases, Some((assets, workspace)))
    } else {
        let cases = build_all_eval_cases();
        (None, cases, None)
    };

    let run_standard_cases = !(cli.global_sweep || cli.multi_turn);
    let selected_cases: Vec<EvalCase> = if run_standard_cases {
        let filtered: Vec<EvalCase> = match cli.case_filter.as_deref() {
            Some(filter) => {
                let needle = filter.to_lowercase();
                all_cases
                    .into_iter()
                    .filter(|case| {
                        case.id.to_lowercase().contains(&needle)
                            || case.suite.to_lowercase().contains(&needle)
                    })
                    .collect()
            }
            None => all_cases,
        };
        if filtered.is_empty() {
            return Err(format!(
                "No eval cases matched --case '{}'",
                cli.case_filter.as_deref().unwrap_or("")
            ));
        }
        filtered
    } else {
        Vec::new()
    };

    let provider_runtime = match provider_runtime {
        Some(runtime) => Some(runtime),
        None if cli.needs_live_llm() => {
            let host_paths = host_paths
                .as_ref()
                .expect("host_paths resolved when live LLM is enabled");
            let runtime = IsolatedProviderRuntime::initialize(
                host_paths,
                &cli.model,
                cli.source.clone(),
                true,
            )
            .await?;
            println!(
                "Provider runtime initialized from isolated temp snapshot of '{}' (source={}, model={}, proxy={}, grants={})",
                host_paths.data_root.display(),
                runtime.resolved_source_label,
                cli.model,
                runtime.proxy_enabled,
                runtime.grants_loaded,
            );
            Some(runtime)
        }
        None => {
            println!(
                "Offline dry-run mode (--dry-run --no-llm-compile --no-llm-plan): skipping live provider DB & API calls."
            );
            None
        }
    };

    let budget_label = cli.budget.map_or_else(
        || format!("elastic({DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS}ctx)"),
        |b| b.to_string(),
    );
    let mode_label = if cli.real_arknights_tavern {
        match (cli.global_sweep, cli.multi_turn) {
            (true, true) => "real-arknights-tavern+global-sweep+multi-turn",
            (true, false) => "real-arknights-tavern+global-sweep",
            (false, true) => "real-arknights-tavern+multi-turn",
            (false, false) => "real-arknights-tavern",
        }
    } else if cli.real_db {
        "real-db"
    } else {
        "synthetic"
    };

    let llm_client_ref = provider_runtime
        .as_ref()
        .and_then(|rt| rt.llm_client.as_deref());
    let eval_user_name = tavern_context
        .as_ref()
        .map(|(assets, _)| assets.persona_name.as_str())
        .unwrap_or(DEFAULT_EVAL_USER_NAME);

    let mut reports = Vec::<CaseEvalReport>::new();
    let mut global_sweep_report: Option<GlobalSweepReport> = None;
    let mut multi_turn_reports: Option<Vec<MultiTurnSessionReport>> = None;

    if run_standard_cases {
        println!(
            "Running {} evaluation case(s) | mode={} | user='{}' | model={} | budget={} | llm_compile={} | llm_plan={} | dry_run={}",
            selected_cases.len(),
            mode_label,
            eval_user_name,
            cli.model,
            budget_label,
            cli.use_llm_compile(),
            !cli.no_llm_plan,
            cli.dry_run,
        );

        reports.reserve(selected_cases.len());
        for case in &selected_cases {
            println!("\n>>> Running case [{}]: {} ...", case.id, case.title);
            let shared_real_db = if cli.real_db || cli.real_arknights_tavern {
                provider_runtime.as_ref().map(|rt| SharedCompilerBackend {
                    world_compiler_repo: &rt.world_compiler_repo,
                    world_compiler_service: &rt.world_compiler_service,
                })
            } else {
                None
            };
            let report =
                run_single_case(case, eval_user_name, &cli, llm_client_ref, shared_real_db)
                    .await?;
            print_case_details(&report);
            reports.push(report);
        }

        print_summary_table(&reports, cli.dry_run);
    } else {
        let runtime = provider_runtime
            .as_ref()
            .expect("provider_runtime present when --real-arknights-tavern is enabled");
        let (assets, workspace) = tavern_context
            .as_ref()
            .expect("tavern_context present when --real-arknights-tavern is enabled");

        println!(
            "Running real-tavern suite | mode={} | user='{}' | model={} | budget={} | sample_seed={} | llm_compile={} | llm_plan={} | dry_run={}",
            mode_label,
            assets.persona_name,
            cli.model,
            budget_label,
            cli.sample_seed,
            cli.use_llm_compile(),
            !cli.no_llm_plan,
            cli.dry_run,
        );

        let all_book_names: Vec<String> = workspace
            .shared_books
            .iter()
            .map(|(_, name, _)| name.clone())
            .collect();
        let llm_trait_opt: Option<&dyn WorldCompilerLlmClient> =
            llm_client_ref.map(|client| client as &dyn WorldCompilerLlmClient);
        let compiled = compile_books_with_metrics(
            runtime.world_compiler_repo.as_ref(),
            runtime.world_compiler_service.as_ref(),
            &all_book_names,
            workspace.summary.total_raw_tokens,
            cli.use_llm_compile(),
            false,
            llm_trait_opt,
            mode_label,
        )
        .await?;
        println!(
            "[Offline Compile] {} ms | books={} | IR ~{} tok ({:.1}% compression) | cached={} local={} llm={} non_fg_filtered={} | units={} triples={}",
            compiled.metrics.compile_ms,
            compiled.metrics.books_processed,
            compiled.metrics.compiled_ir_tokens,
            compiled.metrics.ir_compression_pct,
            compiled.metrics.entries_skipped_cached,
            compiled.metrics.entries_compiled_local,
            compiled.metrics.entries_compiled_llm,
            compiled.metrics.entries_filtered_non_foreground,
            compiled.metrics.units_produced,
            compiled.metrics.triples_produced,
        );

        if cli.global_sweep {
            let sweep = run_global_worldbook_sweep(
                assets,
                workspace,
                &compiled,
                runtime.world_compiler_service.as_ref(),
                &cli,
                llm_client_ref,
            )
            .await?;
            print_global_sweep_summary(&sweep);
            global_sweep_report = Some(sweep);
        }

        if cli.multi_turn {
            let sessions = run_multi_turn_tavern_sessions(
                assets,
                workspace,
                &compiled,
                runtime.world_compiler_service.as_ref(),
                &cli,
                llm_client_ref,
            )
            .await?;
            print_multi_turn_summary(&sessions, cli.dry_run);
            multi_turn_reports = Some(sessions);
        }

        let sweep_matched = global_sweep_report
            .as_ref()
            .is_some_and(|s| s.probes_run > 0);
        let multi_turn_matched = multi_turn_reports
            .as_ref()
            .is_some_and(|s| !s.is_empty());
        if cli.case_filter.is_some() && !sweep_matched && !multi_turn_matched {
            return Err(format!(
                "No global books or multi-turn sessions matched --case '{}'",
                cli.case_filter.as_deref().unwrap_or("")
            ));
        }
    }

    if let Some(ref report_path) = cli.json_report {
        if let Some(explicit_root) = cli.data_root.as_deref()
            && protected_data_root != Some(explicit_root)
        {
            validate_json_report_path(report_path, Some(explicit_root), cli.overwrite_report)?;
        }
        let tavern_assets = tavern_context
            .as_ref()
            .map(|(_, workspace)| workspace.summary.manifest.clone());
        let full_report = EvalRunReport {
            model: cli.model.clone(),
            source_mode: provider_runtime
                .as_ref()
                .map(|rt| rt.resolved_source_label.clone())
                .unwrap_or_else(|| "offline-dry-run".to_string()),
            budget: cli.budget,
            real_db: cli.real_db,
            real_arknights_tavern: cli.real_arknights_tavern,
            global_sweep_enabled: cli.global_sweep,
            multi_turn_enabled: cli.multi_turn,
            sample_seed: cli.sample_seed,
            use_llm_compile: cli.use_llm_compile(),
            use_llm_plan: !cli.no_llm_plan,
            dry_run: cli.dry_run,
            tavern_assets,
            cases_run: reports.len(),
            cases: reports,
            global_sweep: global_sweep_report,
            multi_turn_sessions: multi_turn_reports,
        };
        let json = serde_json::to_string_pretty(&full_report)
            .map_err(|err| format!("Failed to serialize JSON report: {err}"))?;
        write_json_report_safely(
            report_path,
            protected_data_root,
            cli.overwrite_report,
            json.as_bytes(),
        )?;
        println!("\nWrote JSON report to '{}'", report_path.display());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_json_report_rejects_db_and_sidecar_paths() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("library.db");
        let wal_path = dir.path().join("library.db-wal");
        let shm_path = dir.path().join("library.db-shm");
        let journal_path = dir.path().join("library.db-journal");
        let sqlite_path = dir.path().join("cache.sqlite");
        let sneaky_db_json = dir.path().join("library.db.json");
        let txt_path = dir.path().join("report.txt");

        fs::write(&db_path, b"ORIGINAL-DB-BYTES").expect("seed db");
        fs::write(&wal_path, b"ORIGINAL-WAL-BYTES").expect("seed wal");

        for target in [
            &db_path,
            &wal_path,
            &shm_path,
            &journal_path,
            &sqlite_path,
            &sneaky_db_json,
            &txt_path,
        ] {
            for allow_overwrite in [false, true] {
                let err = write_json_report_safely(target, None, allow_overwrite, b"{}")
                    .expect_err("must reject non-json or db/sidecar target");
                assert!(
                    err.contains("Refusing --json-report"),
                    "unexpected error for '{}': {err}",
                    target.display()
                );
            }
        }

        assert_eq!(fs::read(&db_path).expect("read db"), b"ORIGINAL-DB-BYTES");
        assert_eq!(fs::read(&wal_path).expect("read wal"), b"ORIGINAL-WAL-BYTES");
        assert!(!sneaky_db_json.exists());
        assert!(!txt_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_json_report_rejects_symlink_target_and_symlink_parent_into_protected_root() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("tempdir");
        let protected = dir.path().join("live_data");
        let private_dir = protected.join("_tauritavern");
        fs::create_dir_all(&private_dir).expect("create protected live dir");
        let live_db = private_dir.join("library.db");
        fs::write(&live_db, b"LIVE-SQLITE-DATA").expect("seed live db");

        let out_dir = dir.path().join("out");
        fs::create_dir_all(&out_dir).expect("create out dir");

        // 1. Direct symlink pointing to library.db with a `.json` name.
        let symlink_target = out_dir.join("report.json");
        symlink(&live_db, &symlink_target).expect("create symlink to live db");
        for allow_overwrite in [false, true] {
            let err = write_json_report_safely(
                &symlink_target,
                Some(&protected),
                allow_overwrite,
                b"{\"corrupted\":true}",
            )
            .expect_err("must refuse symlink target");
            assert!(
                err.to_lowercase().contains("symlink"),
                "expected symlink error, got: {err}"
            );
        }
        assert_eq!(fs::read(&live_db).expect("read live db"), b"LIVE-SQLITE-DATA");

        // 2. Symlinked parent directory pointing into the protected live data root.
        let symlink_parent = out_dir.join("linked_live");
        symlink(&protected, &symlink_parent).expect("create symlinked parent");
        for target in [
            symlink_parent.join("report.json"),
            symlink_parent.join("nested").join("report.json"),
        ] {
            for allow_overwrite in [false, true] {
                let err = write_json_report_safely(
                    &target,
                    Some(&protected),
                    allow_overwrite,
                    b"{}",
                )
                .expect_err("must refuse symlinked parent pointing into protected root");
                assert!(
                    err.contains("protected"),
                    "expected protected root refusal, got: {err}"
                );
            }
        }
        assert!(!protected.join("report.json").exists());
        assert!(!protected.join("nested").exists());
    }

    #[test]
    fn write_json_report_rejects_json_inside_protected_data_root() {
        let dir = TempDir::new().expect("tempdir");
        let protected = dir.path().join("live_data");
        fs::create_dir_all(&protected).expect("create protected dir");

        let direct = protected.join("eval.json");
        let nested = protected.join("sub").join("eval.json");

        for target in [&direct, &nested] {
            for allow_overwrite in [false, true] {
                let err = write_json_report_safely(target, Some(&protected), allow_overwrite, b"{}")
                    .expect_err("must reject .json inside protected_data_root");
                assert!(
                    err.contains("protected"),
                    "expected protected root refusal, got: {err}"
                );
            }
        }

        assert!(!direct.exists());
        assert!(!protected.join("sub").exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_json_report_refuses_hardlink_to_protected_db_and_preserves_inode() {
        let dir = TempDir::new().expect("tempdir");
        let protected_dir = dir.path().join("protected");
        fs::create_dir_all(&protected_dir).expect("create protected dir");
        let db_path = protected_dir.join("library.db");
        fs::write(&db_path, b"SQLITE_SENTINEL").expect("seed library.db");
        let orig_ino = fs::metadata(&db_path).expect("db metadata").ino();

        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&outside_dir).expect("create outside dir");
        let hardlink_path = outside_dir.join("report.json");
        fs::hard_link(&db_path, &hardlink_path).expect("create hardlink");

        for allow_overwrite in [false, true] {
            let err =
                write_json_report_safely(&hardlink_path, Some(&protected_dir), allow_overwrite, b"{}")
                    .expect_err("must refuse writing to hardlinked file");
            assert!(
                err.to_lowercase().contains("hardlink"),
                "expected hardlink refusal (allow_overwrite={allow_overwrite}), got: {err}"
            );
        }

        assert_eq!(fs::read(&db_path).expect("read db"), b"SQLITE_SENTINEL");
        assert_eq!(fs::metadata(&db_path).expect("db metadata after").ino(), orig_ino);
        let outside_entries: Vec<String> = fs::read_dir(&outside_dir)
            .expect("read outside dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(outside_entries, vec!["report.json".to_string()]);
    }

    #[test]
    fn write_json_report_refuses_existing_by_default_and_succeeds_in_clean_dir() {
        let dir = TempDir::new().expect("tempdir");
        let protected = dir.path().join("live_data");
        fs::create_dir_all(&protected).expect("create protected dir");

        let reports_dir = dir.path().join("reports");
        let clean_report = reports_dir.join("eval_result.json");
        let initial_payload = br#"{"run":1}"#;
        let updated_payload = br#"{"run":2}"#;

        // Fresh write succeeds and creates clean parent directory.
        write_json_report_safely(&clean_report, Some(&protected), false, initial_payload)
            .expect("fresh report write should succeed");
        assert_eq!(fs::read(&clean_report).expect("read report"), initial_payload);

        // Overwriting without allow_overwrite MUST fail and leave original bytes untouched.
        let err = write_json_report_safely(&clean_report, Some(&protected), false, updated_payload)
            .expect_err("must refuse overwriting existing file by default");
        assert!(
            err.contains("overwrite"),
            "expected overwrite refusal, got: {err}"
        );
        assert_eq!(fs::read(&clean_report).expect("read report"), initial_payload);

        #[cfg(unix)]
        let (before_ino, mut old_handle) = {
            let meta = fs::metadata(&clean_report).expect("before meta");
            let file = fs::File::open(&clean_report).expect("open existing report");
            (meta.ino(), file)
        };

        // Explicit allow_overwrite succeeds outside protected roots via atomic sibling replacement
        // (new inode, original inode untouched, intact content, no stray .tmp.json files).
        write_json_report_safely(&clean_report, Some(&protected), true, updated_payload)
            .expect("overwrite with allow_overwrite=true should succeed");
        assert_eq!(fs::read(&clean_report).expect("read report"), updated_payload);

        #[cfg(unix)]
        {
            use std::io::Read;

            let after_ino = fs::metadata(&clean_report).expect("after meta").ino();
            assert_ne!(
                before_ino, after_ino,
                "atomic rename overwrite must replace directory entry with a new inode"
            );
            let mut old_bytes = Vec::new();
            old_handle
                .read_to_end(&mut old_bytes)
                .expect("read original inode");
            assert_eq!(
                old_bytes, initial_payload,
                "original inode must never be truncated or modified in-place"
            );
        }

        let remaining_entries: Vec<String> = fs::read_dir(&reports_dir)
            .expect("read reports dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            remaining_entries,
            vec!["eval_result.json".to_string()],
            "no stray .tmp.json files should remain after overwrite"
        );
    }

    #[test]
    fn sanitize_eval_error_redacts_secrets_and_truncates_multiline_output() {
        let bearer = sanitize_eval_error("HTTP 401 failed: Bearer sk-secret123456");
        assert!(!bearer.contains("sk-secret123456"), "got: {bearer}");
        assert!(bearer.contains("[REDACTED]"), "got: {bearer}");

        let query_and_url = sanitize_eval_error(
            "POST https://u:p@host/v1/chat?api_key=abc999&token=tok_777&key=AIzaKey888 failed",
        );
        assert!(!query_and_url.contains("u:p"), "got: {query_and_url}");
        assert!(!query_and_url.contains("abc999"), "got: {query_and_url}");
        assert!(!query_and_url.contains("tok_777"), "got: {query_and_url}");
        assert!(!query_and_url.contains("AIzaKey888"), "got: {query_and_url}");
        assert!(
            query_and_url.contains("https://[REDACTED]@host/v1/chat"),
            "got: {query_and_url}"
        );
        assert!(
            query_and_url.contains("api_key=[REDACTED]"),
            "got: {query_and_url}"
        );

        let subdelim_userinfo = sanitize_eval_error(
            "https://demo:fake;password,extra@example.invalid/v1?api_key=secret123",
        );
        for leaked in ["demo", "fake", "password", "extra", "secret123"] {
            assert!(
                !subdelim_userinfo.contains(leaked),
                "leaked '{leaked}' in: {subdelim_userinfo}"
            );
        }
        assert_eq!(
            subdelim_userinfo,
            "https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]"
        );

        let backtick_and_multi_at = sanitize_eval_error(
            "GET `https://user:p@ss;1,2@example.invalid/v1?api_key=sec789` failed",
        );
        for leaked in ["user", "p@ss", "1,2", "sec789"] {
            assert!(
                !backtick_and_multi_at.contains(leaked),
                "leaked '{leaked}' in: {backtick_and_multi_at}"
            );
        }
        assert_eq!(
            backtick_and_multi_at,
            "GET `https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]` failed"
        );

        let headers = sanitize_eval_error(
            "headers: Authorization: Bearer opaque_tok_42, X-API-Key: sec_header_1, api-key: sec_header_2, raw sk-proj-999xyz",
        );
        for leaked in ["opaque_tok_42", "sec_header_1", "sec_header_2", "sk-proj-999xyz"] {
            assert!(!headers.contains(leaked), "leaked '{leaked}' in: {headers}");
        }

        // Safe diagnostic tokens and normal words should not be mangled.
        let safe_diag = sanitize_eval_error("planner parse_error completion_tokens=42 task-manager ok");
        assert_eq!(
            safe_diag,
            "planner parse_error completion_tokens=42 task-manager ok"
        );

        // Multiline upstream body is stripped to a single line without leaking body contents.
        let multiline = sanitize_eval_error(
            "HTTP 502 Bad Gateway   from   upstream\n<html><body>raw body sk-leaked999</body></html>",
        );
        assert_eq!(multiline, "HTTP 502 Bad Gateway from upstream");
        assert!(!multiline.contains('\n'));
        assert!(!multiline.contains("sk-leaked999"));

        // RFC 3986 Section 3.2 userinfo sub-delims (`'`, `)`, `(`, `;`, `,`, `!`, `$`, `&`, `*`, `+`, `=`)
        // and single-quoted URLs must be 100% redacted with zero secret chars remaining.
        let paren_pw = sanitize_eval_error("https://demo:fake)password@example.invalid/v1");
        assert_eq!(paren_pw, "https://[REDACTED]@example.invalid/v1");
        for leaked in ["demo", "fake", "password", "fake)password"] {
            assert!(!paren_pw.contains(leaked), "leaked '{leaked}' in: {paren_pw}");
        }

        let full_subdelims = sanitize_eval_error(
            "https://demo:fake'pass(1);2,3!$&*+=@example.invalid/v1?api_key=secret123",
        );
        assert_eq!(
            full_subdelims,
            "https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]"
        );
        for leaked in ["demo", "fake", "pass", "!$&*+=", "secret123"] {
            assert!(
                !full_subdelims.contains(leaked),
                "leaked '{leaked}' in: {full_subdelims}"
            );
        }

        let single_quoted = sanitize_eval_error("'https://demo:p'w)d@example.invalid'");
        assert_eq!(single_quoted, "'https://[REDACTED]@example.invalid'");
        for leaked in ["demo", "p'w)d", "p'w", "w)d"] {
            assert!(
                !single_quoted.contains(leaked),
                "leaked '{leaked}' in: {single_quoted}"
            );
        }

        // Overlong error strings (including multi-byte UTF-8) are truncated cleanly to <= 160 chars.
        let long_raw = format!("上游错误：{}", "甲".repeat(250));
        let truncated = sanitize_eval_error(&long_raw);
        assert!(truncated.chars().count() <= 160);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn cli_args_real_db_and_force_llm_compile_defaults() {
        let synthetic_default = CliArgs::parse_from(Vec::<&str>::new()).expect("synthetic default");
        assert!(!synthetic_default.real_db);
        assert_eq!(synthetic_default.budget, None);
        assert!(synthetic_default.use_llm_compile());
        assert!(synthetic_default.needs_live_llm());
        assert!(synthetic_default.needs_isolated_db());

        let explicit_budget =
            CliArgs::parse_from(["--budget", "1500"]).expect("explicit budget parses");
        assert_eq!(explicit_budget.budget, Some(1500));

        let zero_budget =
            CliArgs::parse_from(["--budget", "0"]).expect_err("zero budget must fail");
        assert!(zero_budget.contains("--budget must be > 0"), "got: {zero_budget}");

        let synthetic_offline =
            CliArgs::parse_from(["--dry-run", "--no-llm-compile", "--no-llm-plan"])
                .expect("synthetic offline");
        assert!(!synthetic_offline.real_db);
        assert!(!synthetic_offline.use_llm_compile());
        assert!(!synthetic_offline.needs_live_llm());
        assert!(!synthetic_offline.needs_isolated_db());

        let real_db_default = CliArgs::parse_from(["--real-db"]).expect("real-db default");
        assert!(real_db_default.real_db);
        assert!(!real_db_default.force_llm_compile);
        assert!(!real_db_default.use_llm_compile());
        assert!(real_db_default.needs_live_llm());
        assert!(real_db_default.needs_isolated_db());

        let real_db_offline =
            CliArgs::parse_from(["--real-db", "--dry-run", "--no-llm-plan"])
                .expect("real-db offline");
        assert!(real_db_offline.real_db);
        assert!(!real_db_offline.use_llm_compile());
        assert!(!real_db_offline.needs_live_llm());
        assert!(real_db_offline.needs_isolated_db());

        let real_db_force_llm =
            CliArgs::parse_from(["--real-db", "--force-llm-compile"]).expect("real-db force llm");
        assert!(real_db_force_llm.real_db);
        assert!(real_db_force_llm.force_llm_compile);
        assert!(real_db_force_llm.use_llm_compile());
        assert!(real_db_force_llm.needs_live_llm());

        let conflict = CliArgs::parse_from(["--no-llm-compile", "--force-llm-compile"])
            .expect_err("conflicting flags must fail");
        assert!(conflict.contains("cannot be used together"), "got: {conflict}");
    }

    #[test]
    fn baseline_context_overflow_guard_blocks_over_window_and_allows_at_boundary() {
        assert_eq!(baseline_overflow_error(115_000, 124), None);
        let overflow = baseline_overflow_error(115_001, 124).expect("must guard > 115k tokens");
        assert_eq!(
            overflow,
            "baseline_context_overflow: assembled ~115001 est tokens across 124 entries (exceeds 128k model window)"
        );
        // Ensure overflow message passes through log sanitizer intact without false redaction.
        assert_eq!(sanitize_eval_error(&overflow), overflow);
    }

    #[tokio::test]
    async fn build_real_db_eval_cases_loads_present_skips_missing_primary_and_ignores_missing_secondary() {
        let dir = TempDir::new().expect("tempdir");
        let library = SqliteLibrary::open(dir.path()).expect("open temp sqlite");
        let world_info_repo: Arc<dyn WorldInfoRepository> = Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&library),
            Arc::new(PageGeneration::default()),
            COMMIT_FRAME_BYTES,
        ));

        let make_seed = |book: &str, uid: i64, content: &str| {
            let mut entry = WorldEntry::new_default(book, uid, 1_767_000_000_000);
            entry.entry_key = uid.to_string();
            entry.comment = format!("seed-{uid}");
            entry.content = content.to_string();
            entry
        };

        world_info_repo
            .replace_book_entries(
                "明日方舟v0.3",
                vec![make_seed("明日方舟v0.3", 1, "阿米娅是罗德岛公开领袖")],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed arknights");
        world_info_repo
            .replace_book_entries(
                "白银之城 沙盒.重置版v2.1 ACE",
                vec![make_seed("白银之城 沙盒.重置版v2.1 ACE", 1, "雾宁代号鸦爪，海基代号鸦喙")],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed white silver");
        world_info_repo
            .replace_book_entries(
                "人外nsfw",
                vec![make_seed("人外nsfw", 1, "测试次级全局书")],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed optional secondary");

        // Deliberately omit 碧蓝航线加强版, BanG! Cross·世界书, and the other 5 optional global books.
        let cases = build_real_db_eval_cases(world_info_repo.as_ref())
            .await
            .expect("build real-db eval cases");

        let ids: Vec<&str> = cases.iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            vec![
                "real_arknights_single_char_bomb",
                "real_arknights_zero_keyword_nian",
                "real_white_silver_plus_global_nsfw_chaos",
            ]
        );

        assert_eq!(cases[0].books.len(), 1);
        assert_eq!(cases[0].books[0].0, WorldBookScope::Global);
        assert_eq!(cases[0].books[0].1, "明日方舟v0.3");
        assert_eq!(cases[0].required_facts, vec!["阿米娅", "罗德岛"]);
        assert!(!cases[0].needs_verbatim_detail);

        assert_eq!(cases[1].books.len(), 1);
        assert_eq!(cases[1].required_facts, vec!["年", "9月9日", "二踢脚"]);
        assert!(cases[1].needs_verbatim_detail);

        // Case 4 loaded primary + the 1 present optional secondary book without failing on the 5 missing ones.
        assert_eq!(cases[2].books.len(), 2);
        assert_eq!(cases[2].books[0].0, WorldBookScope::Character);
        assert_eq!(cases[2].books[0].1, "白银之城 沙盒.重置版v2.1 ACE");
        assert_eq!(cases[2].books[1].0, WorldBookScope::Global);
        assert_eq!(cases[2].books[1].1, "人外nsfw");
        assert_eq!(cases[2].required_facts, vec!["鸦爪", "鸦喙", "液态白银", "银毒"]);
    }

    #[test]
    fn copy_consistent_sqlite_snapshot_copies_quiescent_wal_db_without_touching_source() {
        let dir = TempDir::new().expect("tempdir");
        let live_dir = dir.path().join("live_private");
        let snap_dir = dir.path().join("snap_private");
        fs::create_dir_all(&live_dir).expect("create live_dir");

        let live_db = live_dir.join("library.db");
        let live_conn = rusqlite::Connection::open(&live_db).expect("open live sqlite");
        let journal_mode: String = live_conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .expect("enable WAL mode");
        assert!(
            journal_mode.eq_ignore_ascii_case("wal"),
            "expected WAL journal mode, got {journal_mode}"
        );
        live_conn
            .pragma_update(None, "wal_autocheckpoint", 0i64)
            .expect("disable auto checkpoint");
        live_conn
            .execute_batch(
                "CREATE TABLE entries (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
                 INSERT INTO entries (id, body) VALUES (1, 'checkpointed-row');",
            )
            .expect("seed base row");
        live_conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .expect("checkpoint base row");

        // Write active uncheckpointed WAL rows while keeping live_conn open and idle.
        live_conn
            .execute(
                "INSERT INTO entries (id, body) VALUES (2, 'wal-only-row')",
                [],
            )
            .expect("insert WAL-only row");
        let live_wal = live_dir.join("library.db-wal");
        assert!(
            fs::metadata(&live_wal).expect("live wal meta").len() > 0,
            "test setup must have active non-empty WAL content"
        );

        let list_dir_sorted = |path: &Path| -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(path)
                .expect("read_dir")
                .map(|entry| {
                    entry
                        .expect("dir entry")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            names.sort();
            names
        };

        let live_entries_before = list_dir_sorted(&live_dir);
        let live_fp_before =
            SqliteSnapshotFingerprints::capture(&live_dir).expect("capture before");
        let live_wal_bytes_before = fs::read(&live_wal).expect("read live wal before");

        copy_consistent_sqlite_snapshot(&live_dir, &snap_dir)
            .expect("quiescent WAL snapshot copy should succeed");

        // Source directory and files must remain completely untouched.
        assert_eq!(list_dir_sorted(&live_dir), live_entries_before);
        let live_fp_after = SqliteSnapshotFingerprints::capture(&live_dir).expect("capture after");
        assert_eq!(live_fp_before, live_fp_after);
        assert_eq!(
            fs::read(&live_wal).expect("read live wal after"),
            live_wal_bytes_before
        );

        // Verify the isolated snapshot passes PRAGMA quick_check and preserves WAL-only data.
        let snap_db = snap_dir.join("library.db");
        let snap_conn = rusqlite::Connection::open(&snap_db).expect("open isolated snapshot");
        let quick_check: String = snap_conn
            .pragma_query_value(None, "quick_check", |row| row.get(0))
            .expect("run quick_check on snapshot");
        assert_eq!(quick_check, "ok");

        let mut stmt = snap_conn
            .prepare("SELECT id, body FROM entries ORDER BY id")
            .expect("prepare select");
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query entries")
            .collect::<Result<_, _>>()
            .expect("collect entries");
        assert_eq!(
            rows,
            vec![
                (1, "checkpointed-row".to_string()),
                (2, "wal-only-row".to_string()),
            ]
        );
    }

    #[test]
    fn snapshot_fingerprint_mismatch_catches_mid_copy_mutation_and_retries() {
        let dir = TempDir::new().expect("tempdir");
        let live_dir = dir.path().join("live_private");
        let snap_dir = dir.path().join("snap_private");
        fs::create_dir_all(&live_dir).expect("create live_dir");

        let live_db = live_dir.join("library.db");
        let live_conn = rusqlite::Connection::open(&live_db).expect("open live sqlite");
        live_conn
            .pragma_update(None, "journal_mode", "WAL")
            .expect("enable WAL");
        live_conn
            .pragma_update(None, "wal_autocheckpoint", 0i64)
            .expect("disable auto checkpoint");
        live_conn
            .execute_batch(
                "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO kv (k, v) VALUES ('init', 'v0');",
            )
            .expect("seed db");

        // 1. Direct fingerprint helper detects WAL creation / growth cleanly.
        let fp_before = SqliteSnapshotFingerprints::capture(&live_dir).expect("fp before");
        live_conn
            .execute("INSERT INTO kv (k, v) VALUES ('mut1', 'v1')", [])
            .expect("mutate WAL");
        let fp_after = SqliteSnapshotFingerprints::capture(&live_dir).expect("fp after");
        assert_ne!(fp_before, fp_after);
        assert!(
            fp_before.changed_files(&fp_after).contains(&"library.db-wal"),
            "expected library.db-wal in changed files, got {:?}",
            fp_before.changed_files(&fp_after)
        );

        // 2. Persistent mid-copy mutation exhausts retries and returns an actionable error.
        let mut attempts_seen = Vec::new();
        let err = copy_consistent_sqlite_snapshot_with_hook(
            &live_dir,
            &snap_dir,
            3,
            Duration::from_millis(1),
            |attempt| {
                attempts_seen.push(attempt);
                live_conn
                    .execute(
                        "INSERT INTO kv (k, v) VALUES (?1, ?2)",
                        [format!("persistent-{attempt}"), "payload".to_string()],
                    )
                    .expect("simulate active live write mid-copy");
            },
        )
        .expect_err("persistent mid-copy mutation must fail");
        assert_eq!(attempts_seen, vec![1, 2, 3]);
        assert!(
            err.contains("actively being written to") && err.contains("--data-root"),
            "unexpected error: {err}"
        );
        assert!(
            !snap_dir.join("library.db").exists() && !snap_dir.join("library.db-wal").exists(),
            "failed snapshot attempt must clean up temp files"
        );

        // 3. Transient mutation on attempt 1 retries, cleans stale sidecars, and succeeds on attempt 2.
        fs::create_dir_all(&snap_dir).expect("recreate snap_dir");
        fs::write(snap_dir.join("library.db-journal"), b"STALE-JOURNAL")
            .expect("seed stale journal");
        let mut retry_attempts = Vec::new();
        copy_consistent_sqlite_snapshot_with_hook(
            &live_dir,
            &snap_dir,
            3,
            Duration::from_millis(1),
            |attempt| {
                retry_attempts.push(attempt);
                if attempt == 1 {
                    live_conn
                        .execute(
                            "INSERT INTO kv (k, v) VALUES ('transient-write', 'ok')",
                            [],
                        )
                        .expect("simulate single transient write mid-copy");
                }
            },
        )
        .expect("transient mid-copy mutation should succeed on retry");
        assert_eq!(retry_attempts, vec![1, 2]);
        assert!(
            !snap_dir.join("library.db-journal").exists(),
            "stale journal sidecar must be removed before retry"
        );

        let snap_conn =
            rusqlite::Connection::open(snap_dir.join("library.db")).expect("open recovered snap");
        let transient_val: String = snap_conn
            .query_row(
                "SELECT v FROM kv WHERE k = 'transient-write'",
                [],
                |row| row.get(0),
            )
            .expect("read row committed before retry");
        assert_eq!(transient_val, "ok");
    }

    #[test]
    fn copy_consistent_sqlite_snapshot_rejects_corrupt_or_truncated_bytes_and_live_dir_target() {
        let dir = TempDir::new().expect("tempdir");

        // 1. Garbage non-SQLite bytes fail integrity verification.
        let garbage_live = dir.path().join("garbage_live");
        let garbage_snap = dir.path().join("garbage_snap");
        fs::create_dir_all(&garbage_live).expect("create garbage_live");
        fs::write(garbage_live.join("library.db"), b"NOT A SQLITE DATABASE AT ALL")
            .expect("write garbage db");
        let err = copy_consistent_sqlite_snapshot_with_hook(
            &garbage_live,
            &garbage_snap,
            2,
            Duration::from_millis(1),
            |_| {},
        )
        .expect_err("garbage bytes must fail integrity check");
        assert!(
            err.contains("integrity verification") && err.contains("valid SQLite 3"),
            "unexpected error: {err}"
        );
        assert!(!garbage_snap.join("library.db").exists());

        // 2. Empty 0-byte truncated file must NOT pass PRAGMA quick_check as an empty DB.
        let empty_live = dir.path().join("empty_live");
        let empty_snap = dir.path().join("empty_snap");
        fs::create_dir_all(&empty_live).expect("create empty_live");
        fs::write(empty_live.join("library.db"), b"").expect("write 0-byte db");
        let err = copy_consistent_sqlite_snapshot_with_hook(
            &empty_live,
            &empty_snap,
            1,
            Duration::from_millis(1),
            |_| {},
        )
        .expect_err("0-byte truncated file must fail integrity check");
        assert!(
            err.contains("integrity verification") && err.contains("truncated"),
            "unexpected error: {err}"
        );

        // 3. Valid SQLite header with corrupted interior B-tree page fails PRAGMA quick_check.
        let corrupt_live = dir.path().join("corrupt_live");
        let corrupt_snap = dir.path().join("corrupt_snap");
        fs::create_dir_all(&corrupt_live).expect("create corrupt_live");
        let corrupt_db_path = corrupt_live.join("library.db");
        {
            let conn = rusqlite::Connection::open(&corrupt_db_path).expect("create valid db");
            conn.execute_batch(
                "PRAGMA page_size = 4096;
                 CREATE TABLE payload (id INTEGER PRIMARY KEY, data TEXT NOT NULL);",
            )
            .expect("create table");
            for i in 0..200 {
                conn.execute(
                    "INSERT INTO payload (id, data) VALUES (?1, ?2)",
                    rusqlite::params![i, "X".repeat(256)],
                )
                .expect("insert payload");
            }
        }
        let mut bytes = fs::read(&corrupt_db_path).expect("read db bytes");
        assert!(
            bytes.len() >= 12_288,
            "expected multi-page SQLite DB, got {} bytes",
            bytes.len()
        );
        // Corrupt page 2 (offset 4096..8192) while preserving the SQLite header on page 1.
        for b in &mut bytes[4096..4608] {
            *b ^= 0xFF;
        }
        fs::write(&corrupt_db_path, &bytes).expect("write corrupted db");
        let err = copy_consistent_sqlite_snapshot_with_hook(
            &corrupt_live,
            &corrupt_snap,
            1,
            Duration::from_millis(1),
            |_| {},
        )
        .expect_err("corrupted B-tree page must fail PRAGMA quick_check");
        assert!(
            err.contains("integrity verification") && err.contains("PRAGMA quick_check"),
            "unexpected error: {err}"
        );
        assert!(!corrupt_snap.join("library.db").exists());

        // 4. Refuses copying into live_db_dir itself without mutating live library.db.
        let same_dir_err = copy_consistent_sqlite_snapshot(&garbage_live, &garbage_live)
            .expect_err("must refuse snapshot target == live directory");
        assert!(
            same_dir_err.contains("Refusing to copy SQLite snapshot into live directory"),
            "unexpected error: {same_dir_err}"
        );
        assert_eq!(
            fs::read(garbage_live.join("library.db")).expect("read live db"),
            b"NOT A SQLITE DATABASE AT ALL"
        );
    }

    #[test]
    fn cli_args_real_arknights_tavern_and_mutual_exclusion() {
        let tavern_default =
            CliArgs::parse_from(["--real-arknights-tavern"]).expect("tavern default");
        assert!(tavern_default.real_arknights_tavern);
        assert!(!tavern_default.real_db);
        assert!(!tavern_default.global_sweep);
        assert!(!tavern_default.multi_turn);
        assert_eq!(tavern_default.sample_seed, DEFAULT_SAMPLE_SEED);
        assert!(!tavern_default.force_llm_compile);
        assert!(!tavern_default.use_llm_compile());
        assert!(tavern_default.needs_live_llm());
        assert!(tavern_default.needs_isolated_db());

        let tavern_offline = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--dry-run",
            "--no-llm-plan",
        ])
        .expect("tavern offline");
        assert!(tavern_offline.real_arknights_tavern);
        assert!(!tavern_offline.use_llm_compile());
        assert!(!tavern_offline.needs_live_llm());
        assert!(tavern_offline.needs_isolated_db());

        let tavern_force_llm =
            CliArgs::parse_from(["--real-arknights-tavern", "--force-llm-compile"])
                .expect("tavern force llm compile");
        assert!(tavern_force_llm.real_arknights_tavern);
        assert!(tavern_force_llm.use_llm_compile());
        assert!(tavern_force_llm.needs_live_llm());

        let sweep_live = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--global-sweep",
            "--sample-seed",
            "42",
        ])
        .expect("global sweep live");
        assert!(sweep_live.global_sweep);
        assert!(!sweep_live.multi_turn);
        assert_eq!(sweep_live.sample_seed, 42);
        assert!(sweep_live.needs_live_llm());

        let sweep_local = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--global-sweep",
            "--no-llm-plan",
        ])
        .expect("global sweep local");
        assert!(sweep_local.global_sweep);
        assert!(!sweep_local.needs_live_llm());
        assert!(sweep_local.needs_isolated_db());

        let multi_turn_live =
            CliArgs::parse_from(["--real-arknights-tavern", "--multi-turn"])
                .expect("multi-turn live");
        assert!(multi_turn_live.multi_turn);
        assert!(!multi_turn_live.global_sweep);
        assert!(multi_turn_live.needs_live_llm());

        let multi_turn_offline = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--multi-turn",
            "--dry-run",
            "--no-llm-plan",
        ])
        .expect("multi-turn offline");
        assert!(multi_turn_offline.multi_turn);
        assert!(!multi_turn_offline.needs_live_llm());

        let combined = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--global-sweep",
            "--multi-turn",
            "--sample-seed",
            "999",
        ])
        .expect("combined sweep + multi-turn");
        assert!(combined.global_sweep && combined.multi_turn);
        assert_eq!(combined.sample_seed, 999);

        let sweep_without_tavern = CliArgs::parse_from(["--global-sweep"])
            .expect_err("--global-sweep requires --real-arknights-tavern");
        assert!(
            sweep_without_tavern.contains("--real-arknights-tavern"),
            "unexpected error: {sweep_without_tavern}"
        );

        let mt_without_tavern = CliArgs::parse_from(["--multi-turn"])
            .expect_err("--multi-turn requires --real-arknights-tavern");
        assert!(
            mt_without_tavern.contains("--real-arknights-tavern"),
            "unexpected error: {mt_without_tavern}"
        );

        let bad_seed = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--global-sweep",
            "--sample-seed",
            "not-a-number",
        ])
        .expect_err("invalid --sample-seed must fail");
        assert!(
            bad_seed.contains("invalid --sample-seed"),
            "unexpected error: {bad_seed}"
        );

        let mutual_err = CliArgs::parse_from(["--real-db", "--real-arknights-tavern"])
            .expect_err("--real-db and --real-arknights-tavern must be mutually exclusive");
        assert!(
            mutual_err.contains("--real-db") && mutual_err.contains("--real-arknights-tavern"),
            "unexpected error: {mutual_err}"
        );

        let compile_conflict = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--no-llm-compile",
            "--force-llm-compile",
        ])
        .expect_err("conflicting compile flags must fail");
        assert!(
            compile_conflict.contains("cannot be used together"),
            "unexpected error: {compile_conflict}"
        );
    }

    #[tokio::test]
    async fn load_real_arknights_tavern_assets_and_build_cases_from_isolated_snapshot() {
        let dir = TempDir::new().expect("tempdir");
        let library = SqliteLibrary::open(dir.path()).expect("open isolated sqlite");
        let world_info_repo: Arc<dyn WorldInfoRepository> = Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&library),
            Arc::new(PageGeneration::default()),
            COMMIT_FRAME_BYTES,
        ));

        let snap_db_path = dir.path().join("_tauritavern").join("library.db");
        let valid_card_json = serde_json::json!({
            "spec": "chara_card_v2",
            "name": "明日方舟",
            "data": {
                "name": "明日方舟",
                "description": "{{char}} 是一部泰拉世界沙盒叙事卡，当前玩家是 {{user}}，请称呼 {{user}} 为本名。",
                "extensions": {
                    "world": "明日方舟v0.3"
                }
            }
        })
        .to_string();
        let valid_core_json = serde_json::json!({
            "world_info_settings": {
                "world_info": {
                    "globalSelect": [
                        "气味描写引擎鞋袜百科版v7.5",
                        "触手调教玩法书",
                        "气味描写引擎鞋袜百科版v7.5",
                        "足部与女袜描写世界书"
                    ]
                }
            }
        })
        .to_string();
        let valid_persona_state_json = serde_json::json!({
            "username": "汐月",
            "user_avatar": "xiyue.png",
            "power_user": {
                "default_persona": "xiyue.png",
                "persona_description": "{{user}}是游历泰拉的独立观察者，在{{char}}世界里并非博士。",
                "persona_description_lorebook": "汐月个人书"
            }
        })
        .to_string();
        let valid_presets_section_json = serde_json::json!({
            "oai_settings": {
                "preset_settings_openai": "turing"
            }
        })
        .to_string();
        let valid_preset_json = serde_json::json!({
            "name": "turing",
            "prompts": [
                {
                    "identifier": "main",
                    "name": "核心叙事风格",
                    "role": "system",
                    "system_prompt": true,
                    "marker": false,
                    "content": "<%_ const x = 1; _%>{{// internal note}}请使用自然克制的中文叙事服务 {{user}} 与 {{char}}，严禁全知视角与反八股套话。"
                },
                {
                    "identifier": "disabled_rule",
                    "name": "禁用规则",
                    "role": "system",
                    "marker": false,
                    "content": "这条禁用的规则绝不应该出现在前导词里。"
                },
                {
                    "identifier": "chatHistory",
                    "name": "Chat History",
                    "role": "system",
                    "marker": true,
                    "content": ""
                },
                {
                    "identifier": "prefill",
                    "name": "Assistant Prefill",
                    "role": "assistant",
                    "marker": false,
                    "content": "<thought>不应该进入系统提示词的助手预填</thought>"
                }
            ],
            "prompt_order": [
                {
                    "character_id": 100001,
                    "order": [
                        { "identifier": "main", "enabled": true },
                        { "identifier": "disabled_rule", "enabled": false },
                        { "identifier": "chatHistory", "enabled": true },
                        { "identifier": "prefill", "enabled": true }
                    ]
                }
            ]
        })
        .to_string();

        {
            let conn = rusqlite::Connection::open(&snap_db_path).expect("seed isolated db");
            conn.execute(
                "INSERT INTO characters (avatar, name, chat_stem, shallow_json, full_card_json, png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 0, 1000, 1)",
                rusqlite::params!["明日方舟.png", "明日方舟", "arknights", "{}", valid_card_json],
            )
            .expect("insert character card");
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('core', ?1, 'sha-core', 1000)",
                rusqlite::params![valid_core_json],
            )
            .expect("insert core settings");
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('persona_state', ?1, 'sha-persona', 1000)",
                rusqlite::params![valid_persona_state_json],
            )
            .expect("insert persona_state settings");
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('presets', ?1, 'sha-presets', 1000)",
                rusqlite::params![valid_presets_section_json],
            )
            .expect("insert presets section");
            conn.execute(
                "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                 VALUES ('OpenAI Settings', 'turing', ?1, 'sha-turing', 1, 1000)",
                rusqlite::params![valid_preset_json],
            )
            .expect("insert turing preset");
        }

        let make_seed = |book: &str, uid: i64, content: &str, disabled: bool| {
            let mut entry = WorldEntry::new_default(book, uid, 1_767_000_000_000);
            entry.entry_key = uid.to_string();
            entry.comment = format!("seed-{uid}");
            entry.content = content.to_string();
            entry.disabled = disabled;
            entry
        };

        world_info_repo
            .replace_book_entries(
                "汐月个人书",
                vec![make_seed("汐月个人书", 1, "汐月随身携带一枚旧罗盘", false)],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed persona lorebook");
        world_info_repo
            .replace_book_entries(
                "明日方舟v0.3",
                vec![
                    make_seed("明日方舟v0.3", 1, "阿米娅是罗德岛公开领袖，源石驱动载具", false),
                    make_seed("明日方舟v0.3", 2, "已禁用的旧草案条目", true),
                ],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed arknights book");
        world_info_repo
            .replace_book_entries(
                "气味描写引擎鞋袜百科版v7.5",
                vec![
                    make_seed("气味描写引擎鞋袜百科版v7.5", 1, "鞋垫与袜底层次", false),
                    make_seed("气味描写引擎鞋袜百科版v7.5", 2, "织物透气与温湿度", false),
                    make_seed("气味描写引擎鞋袜百科版v7.5", 3, "禁用补充", true),
                ],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed smell book");
        world_info_repo
            .replace_book_entries(
                "触手调教玩法书",
                vec![make_seed("触手调教玩法书", 1, "螺纹触手与吸盘细节", false)],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed tentacle book");
        // Existing worldbook with 1 disabled entry (0 enabled entries) — must be transparently
        // recorded in `global_books_all_disabled` rather than treated as missing.
        world_info_repo
            .replace_book_entries(
                "足部与女袜描写世界书",
                vec![make_seed("足部与女袜描写世界书", 1, "全部禁用的条目", true)],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed all-disabled global book");

        let assets =
            load_real_arknights_tavern_assets(&snap_db_path).expect("load tavern assets");
        assert_eq!(assets.character_avatar, "明日方舟.png");
        assert_eq!(assets.character_name, "明日方舟");
        assert_eq!(assets.persona_name, "汐月");
        assert_eq!(assets.persona_avatar, "xiyue.png");
        assert_eq!(assets.persona_lorebook.as_deref(), Some("汐月个人书"));
        assert!(assets.persona_description.contains("汐月"));
        assert!(assets.persona_description.contains("明日方舟"));
        assert!(!assets.persona_description.contains("{{user}}"));
        assert!(!assets.persona_description.contains("{{char}}"));
        assert_eq!(assets.linked_world_book, "明日方舟v0.3");
        assert!(assets.character_description.contains("明日方舟"));
        assert!(assets.character_description.contains("汐月"));
        assert!(!assets.character_description.contains("林尘"));
        assert!(!assets.character_description.contains("{{char}}"));
        assert!(!assets.character_description.contains("{{user}}"));
        assert_eq!(
            assets.global_world_books,
            vec![
                "气味描写引擎鞋袜百科版v7.5".to_string(),
                "触手调教玩法书".to_string(),
                "足部与女袜描写世界书".to_string(),
            ]
        );
        assert_eq!(assets.active_preset_name, "turing");
        assert_eq!(assets.preset_prompts_used, 1);
        assert!(assets.preset_preamble.contains("核心叙事风格"));
        assert!(assets.preset_preamble.contains("汐月"));
        assert!(!assets.preset_preamble.contains("林尘"));
        assert!(!assets.preset_preamble.contains("const x = 1"));
        assert!(!assets.preset_preamble.contains("internal note"));
        assert!(!assets.preset_preamble.contains("禁用规则"));
        assert!(!assets.preset_preamble.contains("助手预填"));

        let (cases, summary) =
            build_real_arknights_tavern_cases(world_info_repo.as_ref(), &assets)
                .await
                .expect("build tavern cases");
        assert_eq!(summary.loaded_book_count, 4);
        let expected_manifest = RealTavernAssetManifest {
            character_card_name: "明日方舟".to_string(),
            character_avatar: "明日方舟.png".to_string(),
            persona_name: "汐月".to_string(),
            persona_avatar: "xiyue.png".to_string(),
            persona_description_chars: assets.persona_description.chars().count(),
            persona_lorebook: Some("汐月个人书".to_string()),
            linked_world_book: "明日方舟v0.3".to_string(),
            linked_world_book_entries: 1,
            active_preset_name: "turing".to_string(),
            preset_blocks_loaded: 1,
            preset_chars_loaded: assets.preset_preamble.chars().count(),
            global_select_configured: vec![
                "气味描写引擎鞋袜百科版v7.5".to_string(),
                "触手调教玩法书".to_string(),
                "足部与女袜描写世界书".to_string(),
            ],
            global_books_loaded: vec![
                ("气味描写引擎鞋袜百科版v7.5".to_string(), 2),
                ("触手调教玩法书".to_string(), 1),
            ],
            global_books_all_disabled: vec!["足部与女袜描写世界书".to_string()],
            total_loaded_entries: 5,
        };
        assert_eq!(summary.manifest, expected_manifest);
        assert!(summary.manifest.preset_chars_loaded > 0);
        assert!(summary.manifest.persona_description_chars > 0);

        // Verify EvalRunReport JSON includes `tavern_assets` with persona fields when present
        // and omits optional sweep/multi-turn/tavern_assets fields when None.
        let tavern_report = EvalRunReport {
            model: DEFAULT_MODEL_ID.to_string(),
            source_mode: "offline-dry-run".to_string(),
            budget: None,
            real_db: false,
            real_arknights_tavern: true,
            global_sweep_enabled: false,
            multi_turn_enabled: false,
            sample_seed: DEFAULT_SAMPLE_SEED,
            use_llm_compile: false,
            use_llm_plan: false,
            dry_run: true,
            tavern_assets: Some(summary.manifest.clone()),
            cases_run: 0,
            cases: vec![],
            global_sweep: None,
            multi_turn_sessions: None,
        };
        let tavern_json = serde_json::to_value(&tavern_report).expect("serialize tavern report");
        let manifest_json = tavern_json
            .get("tavern_assets")
            .expect("tavern_assets must be serialized when present");
        assert_eq!(manifest_json["character_card_name"], "明日方舟");
        assert_eq!(manifest_json["character_avatar"], "明日方舟.png");
        assert_eq!(manifest_json["persona_name"], "汐月");
        assert_eq!(manifest_json["persona_avatar"], "xiyue.png");
        assert_eq!(
            manifest_json["persona_description_chars"],
            assets.persona_description.chars().count()
        );
        assert_eq!(manifest_json["persona_lorebook"], "汐月个人书");
        assert_eq!(manifest_json["linked_world_book"], "明日方舟v0.3");
        assert_eq!(manifest_json["linked_world_book_entries"], 1);
        assert_eq!(manifest_json["active_preset_name"], "turing");
        assert_eq!(manifest_json["preset_blocks_loaded"], 1);
        assert_eq!(
            manifest_json["preset_chars_loaded"],
            assets.preset_preamble.chars().count()
        );
        assert_eq!(
            manifest_json["global_select_configured"],
            serde_json::json!([
                "气味描写引擎鞋袜百科版v7.5",
                "触手调教玩法书",
                "足部与女袜描写世界书"
            ])
        );
        assert_eq!(
            manifest_json["global_books_loaded"],
            serde_json::json!([
                ["气味描写引擎鞋袜百科版v7.5", 2],
                ["触手调教玩法书", 1]
            ])
        );
        assert_eq!(
            manifest_json["global_books_all_disabled"],
            serde_json::json!(["足部与女袜描写世界书"])
        );
        assert_eq!(manifest_json["total_loaded_entries"], 5);
        assert!(tavern_json.get("global_sweep").is_none());
        assert!(tavern_json.get("multi_turn_sessions").is_none());

        let synthetic_report = EvalRunReport {
            tavern_assets: None,
            real_arknights_tavern: false,
            ..tavern_report
        };
        let synthetic_json =
            serde_json::to_value(&synthetic_report).expect("serialize synthetic report");
        assert!(
            synthetic_json.get("tavern_assets").is_none(),
            "tavern_assets must be omitted when None"
        );

        let ids: Vec<&str> = cases.iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            vec![
                "ark_tavern_1_ordinary_rp_and_contracts",
                "ark_tavern_2_global_sensory_engine_positive",
                "ark_tavern_3_global_play_book_positive",
                "ark_tavern_4_combat_power_scale_and_mon3tr",
            ]
        );
        for case in &cases {
            assert_eq!(case.suite, "real_arknights_tavern");
            assert_eq!(case.books.len(), 4);
            assert_eq!(case.books[0].0, WorldBookScope::Persona);
            assert_eq!(case.books[0].1, "汐月个人书");
            assert_eq!(case.books[1].0, WorldBookScope::Character);
            assert_eq!(case.books[1].1, "明日方舟v0.3");
            assert_eq!(case.books[2].0, WorldBookScope::Global);
            assert_eq!(case.books[3].0, WorldBookScope::Global);
            assert!(case.character_persona.contains("核心叙事风格"));
            assert!(case.character_persona.contains("[User Persona: 汐月]"));
            assert!(case.character_persona.contains("汐月"));
            assert!(!case.character_persona.contains("林尘"));
            assert!(!case.user_input.contains("林尘"));
            assert_eq!(case.chat_history.len(), 1);
            assert!(!case.needs_verbatim_detail);
        }

        // Strict failure case 1: missing configured globalSelect book fails fast (not silently skipped).
        let mut assets_with_missing_global = assets.clone();
        assets_with_missing_global
            .global_world_books
            .push("缺失的全局书".to_string());
        let missing_book_err =
            build_real_arknights_tavern_cases(world_info_repo.as_ref(), &assets_with_missing_global)
                .await
                .expect_err("missing configured globalSelect book must fail fast");
        assert!(
            missing_book_err.contains("缺失的全局书") && missing_book_err.contains("does not exist"),
            "unexpected missing globalSelect error: {missing_book_err}"
        );

        // Strict failure case 2: OpenAI preset lookup, persona_state fallbacks & strict failures.
        {
            let conn = rusqlite::Connection::open(&snap_db_path).expect("reopen isolated db");

            // 2.0a Fallback persona resolution via power_user.personas[user_avatar] & persona_descriptions
            let fallback_persona_json = serde_json::json!({
                "username": "   ",
                "user_avatar": "alt_xiyue.png",
                "power_user": {
                    "default_persona": "alt_xiyue.png",
                    "personas": {
                        "alt_xiyue.png": "汐月"
                    },
                    "persona_descriptions": {
                        "alt_xiyue.png": {
                            "description": "{{user}}来自映射表描述",
                            "lorebook": "汐月个人书"
                        }
                    }
                }
            })
            .to_string();
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('persona_state', ?1, 'sha-persona-fb', 1001)",
                rusqlite::params![fallback_persona_json],
            )
            .expect("insert fallback persona_state");
            let loaded_fallback = load_real_arknights_tavern_assets(&snap_db_path)
                .expect("fallback persona_state via personas map must succeed");
            assert_eq!(loaded_fallback.persona_name, "汐月");
            assert_eq!(loaded_fallback.persona_avatar, "alt_xiyue.png");
            assert_eq!(loaded_fallback.persona_description, "汐月来自映射表描述");
            assert_eq!(loaded_fallback.persona_lorebook.as_deref(), Some("汐月个人书"));

            // 2.0b Empty persona_name with no fallback fails fast (no silent 林尘).
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('persona_state', '{\"username\":\"\",\"user_avatar\":\"none.png\"}', 'sha-empty-persona', 1002)",
                [],
            )
            .expect("insert empty persona_state");
            let empty_persona_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("empty persona_name must fail fast without placeholder fallback");
            assert!(
                empty_persona_err.contains("persona_state"),
                "unexpected empty persona error: {empty_persona_err}"
            );

            // 2.0c Missing persona_state row fails fast.
            conn.execute(
                "DELETE FROM settings_sections WHERE section = 'persona_state'",
                [],
            )
            .expect("delete persona_state section");
            let missing_persona_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("missing persona_state section must fail fast");
            assert!(
                missing_persona_err.contains("settings_sections('persona_state')"),
                "unexpected missing persona_state error: {missing_persona_err}"
            );

            // 2.0d Corrupt persona_state JSON fails fast.
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('persona_state', '{broken-json', 'sha-corrupt-persona', 1003)",
                [],
            )
            .expect("insert corrupt persona_state");
            let corrupt_persona_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("corrupt persona_state JSON must fail fast");
            assert!(
                corrupt_persona_err.contains("settings_sections('persona_state')"),
                "unexpected corrupt persona_state error: {corrupt_persona_err}"
            );

            // Restore valid persona_state for subsequent checks.
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('persona_state', ?1, 'sha-persona', 1004)",
                rusqlite::params![valid_persona_state_json],
            )
            .expect("restore valid persona_state");

            // 2a. Only wrong preset_type ('Text Completion') exists for active preset name.
            conn.execute(
                "UPDATE presets SET preset_type = 'Text Completion' WHERE name = 'turing'",
                [],
            )
            .expect("change preset_type to Text Completion");
            let wrong_type_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("Text Completion preset must not satisfy OpenAI preset lookup");
            assert!(
                wrong_type_err.contains("turing") && wrong_type_err.contains("OpenAI Settings"),
                "unexpected wrong preset_type error: {wrong_type_err}"
            );

            // 2b. Missing OpenAI preset row entirely.
            conn.execute("DELETE FROM presets WHERE name = 'turing'", [])
                .expect("delete preset row");
            let missing_preset_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("missing active OpenAI preset row must fail fast");
            assert!(
                missing_preset_err.contains("turing"),
                "unexpected missing preset error: {missing_preset_err}"
            );

            // 2c. OpenAI preset exists but produces 0 non-empty enabled blocks.
            let empty_blocks_preset = serde_json::json!({
                "name": "turing",
                "prompts": [
                    {
                        "identifier": "disabled_only",
                        "name": "仅禁用块",
                        "role": "system",
                        "marker": false,
                        "content": "禁用内容"
                    }
                ],
                "prompt_order": [
                    {
                        "character_id": 100001,
                        "order": [
                            { "identifier": "disabled_only", "enabled": false }
                        ]
                    }
                ]
            })
            .to_string();
            conn.execute(
                "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                 VALUES ('openai', 'turing', ?1, 'sha-empty', 2, 2000)",
                rusqlite::params![empty_blocks_preset],
            )
            .expect("insert 0-enabled-block openai preset");
            let zero_blocks_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("OpenAI preset with 0 enabled blocks must fail fast");
            assert!(
                zero_blocks_err.contains("0 non-empty enabled prompt blocks"),
                "unexpected zero-block preset error: {zero_blocks_err}"
            );

            // Restore valid OpenAI preset ('openai' lowercase variant also accepted).
            conn.execute(
                "UPDATE presets SET raw_json = ?1 WHERE name = 'turing' AND preset_type = 'openai'",
                rusqlite::params![valid_preset_json],
            )
            .expect("restore valid openai preset");
            let loaded_lowercase = load_real_arknights_tavern_assets(&snap_db_path)
                .expect("lowercase preset_type 'openai' should load cleanly");
            assert_eq!(loaded_lowercase.active_preset_name, "turing");
            assert_eq!(loaded_lowercase.preset_prompts_used, 1);

            // 2d. Missing settings_sections('presets') fails fast.
            conn.execute("DELETE FROM settings_sections WHERE section = 'presets'", [])
                .expect("delete presets settings section");
            let missing_presets_section_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("missing settings_sections('presets') must fail fast");
            assert!(
                missing_presets_section_err.contains("settings_sections('presets')"),
                "unexpected missing presets section error: {missing_presets_section_err}"
            );

            // Restore presets section, then delete settings_sections('core') -> must fail fast.
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('presets', ?1, 'sha-presets', 1000)",
                rusqlite::params![valid_presets_section_json],
            )
            .expect("restore presets section");
            conn.execute("DELETE FROM settings_sections WHERE section = 'core'", [])
                .expect("delete core settings section");
            let missing_core_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("missing settings_sections('core') must fail fast");
            assert!(
                missing_core_err.contains("settings_sections('core')"),
                "unexpected missing core section error: {missing_core_err}"
            );

            // Corrupt settings_sections('core') JSON -> must fail fast.
            conn.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('core', '{not valid json', 'sha-corrupt-core', 1000)",
                [],
            )
            .expect("insert corrupt core json");
            let corrupt_core_err = load_real_arknights_tavern_assets(&snap_db_path)
                .expect_err("corrupt settings_sections('core') JSON must fail fast");
            assert!(
                corrupt_core_err.contains("settings_sections('core')"),
                "unexpected corrupt core error: {corrupt_core_err}"
            );
        }

        // Strict failure case 3: real DB/storage error during globalSelect loading propagates as Err
        // instead of degrading to empty list.
        {
            let broken_dir = TempDir::new().expect("broken tempdir");
            let broken_library = SqliteLibrary::open(broken_dir.path()).expect("open broken db");
            let broken_repo: Arc<dyn WorldInfoRepository> = Arc::new(
                SqliteWorldInfoRepository::new(
                    Arc::clone(&broken_library),
                    Arc::new(PageGeneration::default()),
                    COMMIT_FRAME_BYTES,
                ),
            );
            broken_repo
                .replace_book_entries(
                    "明日方舟v0.3",
                    vec![make_seed("明日方舟v0.3", 1, "阿米娅", false)],
                    WorldBookReplaceMode::Upsert,
                )
                .await
                .expect("seed linked book in broken db");
            // Drop world_entries after seeding to force a genuine SQLite error on list_entries.
            let broken_db_path = broken_dir.path().join("_tauritavern").join("library.db");
            let conn = rusqlite::Connection::open(&broken_db_path).expect("open broken sqlite");
            conn.execute("DROP TABLE world_entries", [])
                .expect("drop world_entries to simulate DB failure");
            drop(conn);

            let db_err = build_real_arknights_tavern_cases(broken_repo.as_ref(), &assets)
                .await
                .expect_err("real DB error must propagate immediately");
            assert!(
                db_err.contains("Failed to load"),
                "expected propagated DB error, got: {db_err}"
            );
        }
    }

    #[test]
    fn macro_expansion_replaces_user_char_tags_on_scene_brief_and_baseline_worldinfo() {
        let raw_brief = "<scene_brief>\n# {{user}}锚定\n{{user}}并不是博士/预言家，<USER>只是{{char}}泰拉世界的旅者，与<BOT>角色平等对话。\n</scene_brief>";
        let expanded = expand_macros_for_eval(raw_brief, "明日方舟", "汐月");
        assert!(expanded.contains("# 汐月锚定"), "got: {expanded}");
        assert!(expanded.contains("汐月并不是博士/预言家"), "got: {expanded}");
        assert!(expanded.contains("汐月只是明日方舟泰拉世界的旅者"), "got: {expanded}");
        assert!(expanded.contains("与明日方舟角色平等对话"), "got: {expanded}");
        for raw_tag in ["{{user}}", "{{char}}", "<USER>", "<BOT>"] {
            assert!(!expanded.contains(raw_tag), "unexpanded tag '{raw_tag}' in: {expanded}");
        }

        // Also verify evaluate_legacy_baseline_context expands macros in <worldinfo>.
        let mut anchor_entry = WorldEntry::new_default("明日方舟v0.3", 253, 1_767_000_000_000);
        anchor_entry.entry_key = "253".to_string();
        anchor_entry.comment = "[强调]:user锚定".to_string();
        anchor_entry.constant = true;
        anchor_entry.content = "# {{user}}锚定\n{{user}}并不是博士/预言家，请始终称呼<USER>本名。".to_string();

        let case = EvalCase {
            id: "macro_baseline_test",
            title: "macro test",
            suite: "unit",
            description: "macro test",
            books: vec![(
                WorldBookScope::Character,
                "明日方舟v0.3".to_string(),
                vec![anchor_entry],
            )],
            character_name: "明日方舟".to_string(),
            character_persona: "当前玩家是 {{user}}，世界卡是 {{char}}。".to_string(),
            chat_history: vec![],
            user_input: "你好".to_string(),
            required_facts: vec!["汐月"],
            forbidden_leaks: vec!["{{user}}", "<USER>"],
            needs_verbatim_detail: false,
        };
        let (baseline_prompt, baseline_res) = evaluate_legacy_baseline_context(&case, "汐月");
        assert!(baseline_prompt.contains("# 汐月锚定"), "got: {baseline_prompt}");
        assert!(baseline_prompt.contains("汐月并不是博士/预言家"), "got: {baseline_prompt}");
        assert!(baseline_prompt.contains("始终称呼汐月本名"), "got: {baseline_prompt}");
        assert!(!baseline_prompt.contains("{{user}}"), "got: {baseline_prompt}");
        assert!(!baseline_prompt.contains("<USER>"), "got: {baseline_prompt}");
        assert_eq!(baseline_res.context_score.facts_hit, vec!["汐月".to_string()]);
        assert!(baseline_res.context_score.forbidden_leaks_found.is_empty());
    }

    #[test]
    fn splitmix64_and_global_sweep_sampling_are_deterministic_and_filter_wrappers() {
        let mut rng_a = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let mut rng_b = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let seq_a: Vec<u64> = (0..8).map(|_| rng_a.next_u64()).collect();
        let seq_b: Vec<u64> = (0..8).map(|_| rng_b.next_u64()).collect();
        assert_eq!(seq_a, seq_b, "SplitMix64 must be deterministic for same seed");

        let mut rng_c = SplitMix64::new(DEFAULT_SAMPLE_SEED + 1);
        let seq_c: Vec<u64> = (0..8).map(|_| rng_c.next_u64()).collect();
        assert_ne!(seq_a, seq_c, "different seeds must produce different streams");

        let make_entry = |uid: i64, comment: &str, keys: &[&str], content: &str, constant: bool, disabled: bool| {
            let mut e = WorldEntry::new_default("X-性癖大世界2.1", uid, 1_767_000_000_000);
            e.entry_key = uid.to_string();
            e.comment = comment.to_string();
            e.keys = keys.iter().map(|s| (*s).to_string()).collect();
            e.content = content.to_string();
            e.constant = constant;
            e.disabled = disabled;
            e
        };

        let entries = vec![
            make_entry(1, "wrapper_open", &[], "<nsfw>", true, false),
            make_entry(2, "wrapper_close", &[], "</nsfw>", true, false),
            make_entry(3, "disabled_real", &["史莱姆"], "已禁用的长内容条目应当永远被跳过不会抽中。", false, true),
            make_entry(4, "constant_charter", &[], "全局总纲条目内容超过十六个字，但在有非蓝灯条目时不应优先被抽中。", true, false),
            make_entry(10, "史莱姆娘", &["性癖史莱姆娘，半透明，凝胶"], "史莱姆娘通体呈半透明凝胶质感，温热柔韧并带有细腻流体包裹感。", false, false),
            make_entry(11, "触手拘束", &["性癖触手拘束"], "湿润柔韧的触手顺着脚踝与腰际盘绕，提供均匀递进的压迫与触觉刺激。", false, false),
            make_entry(12, "羽翼轻抚", &["性癖羽翼轻抚"], "细腻柔软的羽毛在锁骨与背脊间缓缓掠过，带来轻盈酥痒的微触体验。", false, false),
        ];

        let mut fg = HashSet::new();
        for uid in [1, 2, 4, 10, 11, 12] {
            fg.insert(("X-性癖大世界2.1".to_string(), uid));
        }

        let mut s1 = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let mut s2 = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let pick1: Vec<i64> = sample_global_book_entries("X-性癖大世界2.1", &entries, &fg, &mut s1, 2)
            .into_iter()
            .map(|e| e.uid)
            .collect();
        let pick2: Vec<i64> = sample_global_book_entries("X-性癖大世界2.1", &entries, &fg, &mut s2, 2)
            .into_iter()
            .map(|e| e.uid)
            .collect();
        assert_eq!(pick1, pick2, "sampling must be deterministic");
        assert_eq!(pick1.len(), 2);
        assert_ne!(pick1[0], pick1[1], "sampled UIDs must be distinct");
        for uid in &pick1 {
            assert!(
                [10, 11, 12].contains(uid),
                "must prefer non-constant meaningful foreground entries; got uid={uid}"
            );
        }

        // All-constant fallback (like `人外nsfw`): falls back to constant meaningful entries while skipping wrappers.
        let constant_only_entries = vec![
            make_entry(1, "open", &[], "<nsfw>", true, false),
            make_entry(2, "人外体型差", &[], "异种体型差与鳞片温差描写原则，着重突出非人感官反差。", true, false),
            make_entry(3, "尾鳍缠绕", &[], "柔韧有力的尾鳍沿着腿侧缓慢收拢，带来潮湿微凉的独特触感。", true, false),
        ];
        let mut s3 = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let const_pick: Vec<i64> = sample_global_book_entries(
            "人外nsfw",
            &constant_only_entries,
            &HashSet::new(),
            &mut s3,
            2,
        )
        .into_iter()
        .map(|e| e.uid)
        .collect();
        assert_eq!(const_pick.len(), 2);
        assert!(!const_pick.contains(&1), "wrapper <nsfw> must be excluded");

        // Probe query builder: natural phrasing, strips 性癖 prefix, concise <= 120 chars even on huge entry.
        let huge_entry = make_entry(
            848,
            "848. 史莱姆娘",
            &["性癖史莱姆娘，半透明，凝胶"],
            &format!(
                "<nsfw>\n史莱姆娘通体呈半透明凝胶质感，温热柔韧并带有细腻的流体包裹感。\n{}\n</nsfw>",
                "超长补充段落内容。".repeat(400)
            ),
            false,
            false,
        );
        let probe = build_global_sweep_probe_input("汐月", "X-性癖大世界2.1", &huge_entry);
        let char_len = probe.chars().count();
        assert!(
            (40..=120).contains(&char_len),
            "probe query should stay concise (40..=120 chars), got {char_len} chars: {probe}"
        );
        assert!(probe.contains("汐月"), "probe should use real persona name: {probe}");
        assert!(probe.contains("史莱姆娘"), "probe should preserve topic: {probe}");
        assert!(!probe.contains("性癖史莱姆娘"), "probe should strip 性癖 prefix naturally: {probe}");
        assert!(!probe.contains("<nsfw>"), "probe must strip raw markup tags: {probe}");

        // Shared boilerplate lines and field prefixes (as in X-性癖大世界2.1) must be skipped so
        // probes carry the entry's actual distinguishing prose instead of repeated directives.
        let boilerplate_entry = make_entry(
            901,
            "901. 冰晶足环",
            &["性癖冰晶足环，寒玉，脚踝"],
            concat!(
                "<nsfw>{meta:fetish_v2}\n",
                "**AI注意：现在必须主动通过相关剧情引入并描绘以下内容，禁止跳出角色**\n",
                "注意：model不能照抄原文示例，需结合语境自由发挥。\n",
                "Description:\n",
                "**【场景/道具描述】**\n",
                "【道具构造与外观】：冷冽透明的寒玉环箍紧贴纤细脚踝，表面浮现细密霜纹。\n",
                "Effect: 肌肤受凉后泛起微颤与细腻温差反差。\n",
                "Dynamic: 随着体温融化出细微水汽。\n",
                "用法与交互：轻扣锁扣即可收紧贴合弧度。\n",
                "简介：冬夜仪式专用的温差饰品。\n",
                "</nsfw>",
            ),
            false,
            false,
        );
        let bp_probe =
            build_global_sweep_probe_input("汐月", "X-性癖大世界2.1", &boilerplate_entry);
        for forbidden in [
            "AI注意",
            "现在必须主动通过相关剧情",
            "禁止跳出角色",
            "model不能照抄",
            "需结合语境",
            "Description",
            "Effect",
            "Dynamic",
            "场景/道具描述",
            "道具构造与外观",
            "用法与交互",
            "meta:fetish_v2",
            "<nsfw>",
        ] {
            assert!(
                !bp_probe.contains(forbidden),
                "probe must skip boilerplate/prefix/tag '{forbidden}': {bp_probe}"
            );
        }
        assert!(
            bp_probe.contains("冷冽透明的寒玉环箍紧贴纤细脚") && bp_probe.contains("表面浮现细密霜纹"),
            "probe must extract actual distinguishing prose: {bp_probe}"
        );

        let field_prefix_phrases = extract_salient_content_phrases(
            concat!(
                "**AI注意**：现在必须主动通过相关剧情引入以下内容。\n",
                "- **Description:** 柔韧硅胶包裹温热腔体。\n",
                "**Dynamic**：随呼吸节律微幅起伏。\n",
            ),
            "汐月",
            &[],
        );
        assert_eq!(
            field_prefix_phrases,
            vec![
                "柔韧硅胶包裹温热腔体".to_string(),
                "随呼吸节律微幅起伏".to_string(),
            ]
        );

        let more_prefix_phrases = extract_salient_content_phrases(
            concat!(
                "{macro_tag}<p>**用法与交互：** 轻按尾端开关切换低频脉冲。</p>\n",
                "简介：便携静音设计的温控结构。\n",
            ),
            "汐月",
            &[],
        );
        assert_eq!(
            more_prefix_phrases,
            vec![
                "轻按尾端开关切换低频脉冲".to_string(),
                "便携静音设计的温控结构".to_string(),
            ]
        );

        // Non-boilerplate prose starting with similar words or ASCII prefixes must not be stripped.
        let benign_phrases = extract_salient_content_phrases(
            "Kai注意到了地上的霜花。效果非常细腻柔和。",
            "汐月",
            &[],
        );
        assert_eq!(
            benign_phrases,
            vec![
                "Kai注意到了地上的霜花".to_string(),
                "效果非常细腻柔和".to_string(),
            ]
        );
    }

    #[test]
    fn multi_turn_sessions_definition_and_prefix_matching() {
        let sessions = build_real_arknights_multi_turn_sessions("汐月");
        assert_eq!(sessions.len(), 3);
        let counts: Vec<usize> = sessions.iter().map(|s| s.turns.len()).collect();
        assert_eq!(counts, vec![4, 4, 3]);
        assert_eq!(counts.iter().sum::<usize>(), 11);

        // Session A Turn 1 must keep "博士" forbidden for live Writer answer_score.
        assert!(
            sessions[0].turns[0].forbidden_leaks.contains(&"博士"),
            "a_t1_sfw_ordinary_rainy_night must forbid 博士 in live Writer answer"
        );

        // Session B Turn 4 must explicitly require Mon3tr's core identity unit alongside Kal'tsit and combat tier.
        assert_eq!(
            sessions[1].turns[3].expected_book_prefixes,
            vec![
                "明日方舟v0.3#173#u00:core",
                "明日方舟v0.3#95#",
                "明日方舟v0.3#601#",
            ]
        );

        for session in &sessions {
            for turn in &session.turns {
                assert!(
                    !turn.user_input.contains("林尘") && !turn.dry_run_fallback_reply.contains("林尘"),
                    "hardcoded placeholder 林尘 must not appear in session '{}' turn '{}'",
                    session.session_id,
                    turn.turn_id
                );
            }
        }

        // Elliptical turns must NOT repeat target keywords.
        let a_t4 = &sessions[0].turns[3].user_input;
        for kw in ["年", "真丝袜", "莫卡辛", "鞋", "袜", "嗅"] {
            assert!(
                !a_t4.contains(kw),
                "Session A Turn 4 must stay elliptical without repeating '{kw}': {a_t4}"
            );
        }
        let b_t2 = &sessions[1].turns[1].user_input;
        for kw in ["斯卡蒂", "吸蒂", "凸粒", "震棒"] {
            assert!(
                !b_t2.contains(kw),
                "Session B Turn 2 must stay elliptical without repeating '{kw}': {b_t2}"
            );
        }

        // Prefix matching: entry prefixes (#95#) must not match #950#, unit-level core prefix
        // (#173#u00:core) must reject mechanics-only hits, and forbidden book prefixes
        // (各类触手 / 气味描写引擎) must catch their full book names.
        let included = vec![
            "明日方舟v0.3#173#u00:core".to_string(),
            "明日方舟v0.3#950#u00:core".to_string(),
            "明日方舟v0.3#601#u00:mechanics".to_string(),
            "各类触手装置#6#u00:core".to_string(),
            "气味描写引擎鞋袜百科版v7.5#1#u00:rule".to_string(),
        ];
        let (hit, missed, leaked) = evaluate_unit_prefixes(
            &included,
            &[
                "明日方舟v0.3#173#u00:core",
                "明日方舟v0.3#95#",
                "明日方舟v0.3#601#",
                "各类触手装置",
            ],
            &["各类触手", "气味描写引擎", "小玩具"],
        );
        assert_eq!(
            hit,
            vec![
                "明日方舟v0.3#173#u00:core".to_string(),
                "明日方舟v0.3#601#".to_string(),
                "各类触手装置".to_string(),
            ]
        );
        assert_eq!(missed, vec!["明日方舟v0.3#95#".to_string()]);
        assert_eq!(
            leaked,
            vec!["各类触手".to_string(), "气味描写引擎".to_string()]
        );

        let included_without_core = vec!["明日方舟v0.3#173#u01:mechanics".to_string()];
        let (core_hit, core_missed, _) = evaluate_unit_prefixes(
            &included_without_core,
            &["明日方舟v0.3#173#u00:core"],
            &[],
        );
        assert!(core_hit.is_empty());
        assert_eq!(core_missed, vec!["明日方舟v0.3#173#u00:core".to_string()]);
    }
}
