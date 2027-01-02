//! Real-world A/B empirical evaluation CLI comparing Legacy SillyTavern WorldInfo
//! activation vs. World Compiler (Plan A) using TauriTavern's native provider stack.
//!
//! Safety guarantee: NEVER opens or mutates the user's live `library.db`. When live LLM
//! calls or `--real-db` benchmarks are requested, copies `library.db` (plus any
//! `-wal`/`-journal` sidecars) via read-only filesystem reads into an isolated temporary
//! directory before opening SQLite, and never logs or prints API keys, tokens, or secrets.

mod airp_e2e;
mod airp_multiturn;
mod fixtures;

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tt_adapter_http::HttpClientPool;
use tt_adapter_llm_http::{HttpChatCompletionRepository, ProviderWirePayloadBuilder};
use tt_adapter_media::MediaAvatarImageProcessor;
use tt_adapter_media_http::HttpEmbeddingRepository;
use tt_adapter_prompt_template::{QuickJsPromptTemplateEvaluator, QuickJsRegexFallback};
use tt_adapter_storage_core::commit_stage::PageGeneration;
use tt_adapter_storage_core::sqlite::rusqlite::OptionalExtension as _;
use tt_adapter_storage_core::sqlite::{SqliteLibrary, rusqlite};
use tt_adapter_storage_core::{
    FileGrantRepository, SqliteChatRepository, SqliteLlmConnectionRepository,
    SqlitePresetRepository, SqlitePromptCacheRepository, SqliteSecretRepository,
    SqliteSettingsRepository, load_native_settings_from_sqlite,
};
use tt_adapter_storage_userdata::{
    SqliteAgentRepository, SqliteCharacterRepository, SqliteWorldCompilerRepository,
    SqliteWorldInfoRepository,
};
use tt_adapter_tokenization::MiktikTokenizerRepository;
use tt_adapter_vector::{CandleLocalEmbeddingRepository, RedbVectorStore};
use tt_application::errors::ApplicationError;
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::chat_state_service::ChatStateService;
use tt_application::services::context_compiler_service::{
    CompileChatContextInput, CompiledContext, ContextCompilerService, WorldInfoCompilerMode,
};
use tt_application::services::embedding_service::{EmbeddingService, EmbeddingSourceContext};
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::llm_connection_service::LlmConnectionService;
use tt_application::services::prompt_template_service::{
    HostVariableScopeCoordinator, PromptTemplateService, TemplateSession,
    TemplateSessionCheckpoint, TemplateSessionInit,
};
use tt_application::services::regex_service::RegexService;
use tt_application::services::tokenization_service::TokenizationService;
use tt_application::services::user_endpoint_access_service::UserEndpointAccessService;
use tt_application::services::world_compiler_service::offline_compiler::{
    compute_unit_vector_hash, unit_vector_collection_id,
};
use tt_application::services::world_compiler_service::{
    ChatCompletionCompilerLlmClient, CompileBooksOptions, CompilerLlmRequest, CompilerLlmResponse,
    PlannedWorldContextRequest, WorldCompilerLlmClient, WorldCompilerService,
    WorldEntryRuntimeEvaluator, sanitize_text_for_log,
};
use tt_application::services::world_info_engine_service::WorldInfoEngineService;
use tt_contracts::prompt_template::TemplateEvalMode;
use tt_contracts::vector::LocalModelDownloadEvent;
use tt_domain::errors::DomainError;
use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
use tt_domain::json_document::JsonDocument;
use tt_domain::macro_engine::{MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::{AgentChatRef, AgentModelContentPart, AgentModelRole};
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_domain::models::preset::PresetDocument;
use tt_domain::models::settings::{
    TauriTavernSettings, WorldCompilerApi, WorldCompilerEmbeddingSource, WorldCompilerSettings,
};
use tt_domain::models::world_info::compiler::ir::{
    CompiledEntryRecord, CompiledUnit, EntryAudience, EntrySemanticRole, UnitKind,
    WORLD_IR_VERSION, compute_scope_hash,
};
use tt_domain::models::world_info::distill::estimate_tokens_fast;
use tt_domain::models::world_info::matcher::{
    GreenLightCandidate, GreenLightConfig, GreenLightHitReason, GreenLightScanContext,
    evaluate_green_light,
};
use tt_domain::models::world_info::{SelectiveLogic, WorldBookScope, WorldEntry};
use tt_ports::repositories::chat_completion_repository::ChatCompletionRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::chat_state_repository::ChatStateRepository;
use tt_ports::repositories::grant_repository::GrantRepository;
use tt_ports::repositories::prompt_cache_repository::PromptCacheRepository;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest,
    LocalModelDownloadEventPublisher, RemoteEmbeddingBatch, RemoteEmbeddingCatalog,
    RemoteEmbeddingProtocol, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorRepository,
};
use tt_ports::repositories::world_compiler_repository::WorldCompilerRepository;
use tt_ports::repositories::world_info_repository::{
    WorldBookReplaceMode, WorldEntryHeader, WorldInfoRepository,
};
use tt_ports::settings::HttpClientPoolRuntime;

use fixtures::{
    EvalCase, FunctionalBlueLightPlaybookFixture, MultiHopChainFixture, MultiTurnFrostKeyFixture,
    NovelAliasZeroHitMatrixFixture, V12AdversarialScenarioBook, V12MegaEntryUnitIsolationFixture,
    V12NegationAndObsoleteFixture, V12SharedGlobalCharacterSwitchFixture,
    V13ConditionalAndContrastFixture, V13ConditionalScenarioBook, ZeroKeywordBlindRescueFixture,
    build_all_eval_cases, build_functional_blue_light_playbook_fixture,
    build_multihop_chain_fixture_with_book_and_hop1_ref, build_multihop_rp_chain_fixture,
    build_multiturn_frost_key_fixture, build_novel_alias_and_zero_hit_matrix_fixture,
    build_unconditional_multihop_chain_fixture_with_book_and_hop1_ref,
    build_v12_mega_entry_unit_isolation_fixture, build_v12_negation_and_obsolete_fixture,
    build_v12_shared_global_character_switch_fixture, build_v13_conditional_and_contrast_fixture,
    build_zero_keyword_blind_rescue_fixture,
};

const REMOTE_EMBED_API_KEY_ENV: &str = "TT_EVAL_REMOTE_EMBED_API_KEY";
const REMOTE_EMBED_BATCH_SIZE: usize = 32;

const DEFAULT_MODEL_ID: &str = "deepseek-flash";
const DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS: usize = 32_000;
const FAIR_BASELINE_REFERENCE_CAP_TOKENS: usize = 4_096;
const BASELINE_MAX_LIVE_PROMPT_EST_TOKENS: usize = 115_000;
pub(crate) const WRITER_MAX_TOKENS: u32 = 900;
const WRITER_MAX_TOKENS_TAVERN: u32 = 1400;
pub(crate) const WRITER_TEMPERATURE: f32 = 0.3;
const ARKNIGHTS_TAVERN_CHAR_NAME: &str = "明日方舟";
pub(crate) const DEFAULT_EVAL_USER_NAME: &str = "指挥官";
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

#[derive(Clone, PartialEq, Eq)]
struct RemoteOpenAiEmbedConfig {
    base_url: String,
    model: String,
}

impl std::fmt::Debug for RemoteOpenAiEmbedConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteOpenAiEmbedConfig")
            .field("base_url", &sanitize_url_for_log(&self.base_url))
            .field("model", &self.model)
            .finish()
    }
}

/// Validates and canonicalizes a `--remote-embed-url` base URL:
/// - Rejects embedded userinfo credentials (`user:pass@`), query strings, and fragments.
/// - Requires `https://`, permitting `http://` ONLY for explicit loopback hosts
///   (`localhost`, `127.0.0.0/8`, or `::1`).
fn validate_remote_embed_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--remote-embed-url cannot be empty".to_string());
    }
    let parsed =
        url::Url::parse(trimmed).map_err(|err| format!("invalid --remote-embed-url: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(
            "--remote-embed-url must use https:// (or http:// only for loopback hosts)".to_string(),
        );
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("userinfo credentials are forbidden in --remote-embed-url".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(
            "query parameters and fragments are forbidden in --remote-embed-url".to_string(),
        );
    }
    let Some(host) = parsed.host() else {
        return Err("--remote-embed-url must specify a valid host".to_string());
    };
    if parsed.scheme() == "http" {
        let is_loopback = match host {
            url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
            url::Host::Ipv4(ip) => ip.is_loopback(),
            url::Host::Ipv6(ip) => ip.is_loopback(),
        };
        if !is_loopback {
            return Err("non-loopback --remote-embed-url must use https://".to_string());
        }
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// Formats a URL strictly as `scheme://host[:port]/path` without userinfo, query, or fragment.
/// Returns `"[invalid-url]"` if the input cannot be parsed or lacks a host.
fn sanitize_url_for_log(raw: &str) -> String {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return "[invalid-url]".to_string();
    };
    let Some(host) = parsed.host_str() else {
        return "[invalid-url]".to_string();
    };
    let path = parsed.path();
    let normalized_path = if path.is_empty() { "/" } else { path };
    match parsed.port() {
        Some(port) => format!("{}://{}:{}{}", parsed.scheme(), host, port, normalized_path),
        None => format!("{}://{}{}", parsed.scheme(), host, normalized_path),
    }
}

#[derive(Debug, Clone)]
struct CliArgs {
    data_root: Option<PathBuf>,
    model: String,
    model_explicit: bool,
    source: Option<String>,
    case_filter: Option<String>,
    budget: Option<usize>,
    fair_baseline_budget: Option<usize>,
    real_db: bool,
    real_arknights_tavern: bool,
    global_sweep: bool,
    multi_turn: bool,
    semantics_audit: bool,
    multihop_live: bool,
    airp_multiturn: bool,
    airp_e2e: bool,
    real_local_embeddings: bool,
    remote_embed_url: Option<String>,
    remote_embed_model: Option<String>,
    sample_seed: u64,
    force_llm_compile: bool,
    no_llm_compile: bool,
    no_llm_plan: bool,
    dry_run: bool,
    strict: bool,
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
        Self::parse_from_with_env(raw_args, |name| env::var(name).ok())
    }

    fn parse_from_with_env<I, S, F>(raw_args: I, env_lookup: F) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
        F: Fn(&str) -> Option<String>,
    {
        let mut args = raw_args.into_iter().map(Into::into);
        let mut parsed = Self {
            data_root: None,
            model: DEFAULT_MODEL_ID.to_string(),
            model_explicit: false,
            source: None,
            case_filter: None,
            budget: None,
            fair_baseline_budget: None,
            real_db: false,
            real_arknights_tavern: false,
            global_sweep: false,
            multi_turn: false,
            semantics_audit: false,
            multihop_live: false,
            airp_multiturn: false,
            airp_e2e: false,
            real_local_embeddings: false,
            remote_embed_url: None,
            remote_embed_model: None,
            sample_seed: DEFAULT_SAMPLE_SEED,
            force_llm_compile: false,
            no_llm_compile: false,
            no_llm_plan: false,
            dry_run: false,
            strict: false,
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
                    parsed.model_explicit = true;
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
                "--fair-baseline-budget" => {
                    let val = args.next().ok_or_else(|| {
                        "--fair-baseline-budget requires a positive integer".to_string()
                    })?;
                    let cap = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --fair-baseline-budget value '{val}'"))?;
                    if cap == 0 {
                        return Err("--fair-baseline-budget must be > 0".to_string());
                    }
                    parsed.fair_baseline_budget = Some(cap);
                }
                "--real-db" => parsed.real_db = true,
                "--real-arknights-tavern" => parsed.real_arknights_tavern = true,
                "--global-sweep" => parsed.global_sweep = true,
                "--multi-turn" => parsed.multi_turn = true,
                "--semantics-audit" => parsed.semantics_audit = true,
                "--multihop-live" => parsed.multihop_live = true,
                "--airp-multiturn" => parsed.airp_multiturn = true,
                "--airp-e2e" => parsed.airp_e2e = true,
                "--real-local-embeddings" => parsed.real_local_embeddings = true,
                "--remote-embed-url" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--remote-embed-url requires a URL argument".to_string())?;
                    parsed.remote_embed_url = Some(validate_remote_embed_base_url(&val)?);
                }
                "--remote-embed-model" => {
                    let val = args.next().ok_or_else(|| {
                        "--remote-embed-model requires a model name argument".to_string()
                    })?;
                    let trimmed = val.trim();
                    if trimmed.is_empty() {
                        return Err("--remote-embed-model cannot be empty".to_string());
                    }
                    parsed.remote_embed_model = Some(trimmed.to_string());
                }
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
                "--strict" => parsed.strict = true,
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

        if parsed.remote_embed_url.is_some() != parsed.remote_embed_model.is_some() {
            return Err(
                "--remote-embed-url and --remote-embed-model must both be provided together"
                    .to_string(),
            );
        }

        if parsed.remote_embed_url.is_some() {
            let key_present = env_lookup(REMOTE_EMBED_API_KEY_ENV)
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false);
            if !key_present {
                return Err(format!(
                    "--remote-embed-url / --remote-embed-model require environment variable {REMOTE_EMBED_API_KEY_ENV} to be set (never pass API keys as CLI args)"
                ));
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

        if (parsed.airp_multiturn || parsed.airp_e2e) && parsed.force_llm_compile {
            return Err(
                "--airp-multiturn / --airp-e2e do not support --force-llm-compile (AI RP multi-turn fixtures always use deterministic local offline IR compilation)"
                    .to_string(),
            );
        }

        Ok(parsed)
    }

    fn remote_embed_config(&self) -> Option<RemoteOpenAiEmbedConfig> {
        match (&self.remote_embed_url, &self.remote_embed_model) {
            (Some(base_url), Some(model)) => Some(RemoteOpenAiEmbedConfig {
                base_url: base_url.clone(),
                model: model.clone(),
            }),
            _ => None,
        }
    }

    fn has_standalone_suite(&self) -> bool {
        self.semantics_audit || self.multihop_live || self.airp_multiturn || self.airp_e2e
    }

    fn is_standalone_suites_only(&self) -> bool {
        self.is_semantics_audit_only()
            || (self.has_standalone_suite()
                && !self.real_db
                && !self.real_arknights_tavern
                && !self.global_sweep
                && !self.multi_turn)
    }

    fn is_semantics_audit_only(&self) -> bool {
        self.semantics_audit
            && !self.multihop_live
            && !self.airp_multiturn
            && !self.airp_e2e
            && !self.global_sweep
            && !self.multi_turn
            && self.case_filter.is_none()
    }

    fn is_multihop_live_only(&self) -> bool {
        self.multihop_live
            && !self.airp_multiturn
            && !self.airp_e2e
            && !self.real_db
            && !self.real_arknights_tavern
            && !self.global_sweep
            && !self.multi_turn
            && self.case_filter.is_none()
    }

    fn is_airp_multiturn_only(&self) -> bool {
        self.airp_multiturn
            && !self.airp_e2e
            && !self.real_db
            && !self.real_arknights_tavern
            && !self.global_sweep
            && !self.multi_turn
            && !self.semantics_audit
            && !self.multihop_live
    }

    fn is_airp_e2e_only(&self) -> bool {
        self.airp_e2e
            && !self.airp_multiturn
            && !self.real_db
            && !self.real_arknights_tavern
            && !self.global_sweep
            && !self.multi_turn
            && !self.semantics_audit
            && !self.multihop_live
    }

    fn use_llm_compile(&self) -> bool {
        if self.no_llm_compile
            || self.is_semantics_audit_only()
            || self.is_multihop_live_only()
            || self.is_airp_multiturn_only()
            || self.is_airp_e2e_only()
            || self.is_standalone_suites_only()
        {
            false
        } else if self.real_db || self.real_arknights_tavern {
            self.force_llm_compile
        } else {
            true
        }
    }

    fn needs_live_llm(&self) -> bool {
        if self.is_semantics_audit_only() {
            return false;
        }
        if self.is_standalone_suites_only() {
            let need_multihop = self.multihop_live && (!self.dry_run || !self.no_llm_plan);
            let need_airp_mt = self.airp_multiturn
                && ((!self.dry_run && !self.no_llm_plan) || self.use_llm_compile());
            let need_airp_e2e = self.airp_e2e && !self.dry_run;
            return need_multihop || need_airp_mt || need_airp_e2e;
        }
        let needs_writer = !self.dry_run && (!self.global_sweep || self.multi_turn);
        needs_writer || self.use_llm_compile() || !self.no_llm_plan
    }

    fn needs_isolated_db(&self) -> bool {
        if self.is_semantics_audit_only() {
            return false;
        }
        self.real_db || self.real_arknights_tavern || self.needs_live_llm()
    }
}

fn print_usage() {
    println!(
        "world_compiler_eval — Legacy ST vs. World Compiler (Plan A) Empirical A/B Harness\n\n\
         USAGE:\n\
         \tcargo run -p tauritavern --example world_compiler_eval -- [OPTIONS]\n\n\
         OPTIONS:\n\
         \t--data-root <path>            TauriTavern data root containing _tauritavern/library.db\n\
         \t--model <id>                  Model ID (default: {DEFAULT_MODEL_ID})\n\
         \t--source <source>             Optional chat_completion_source override (default: oai_settings)\n\
         \t--case <substring>            Run only cases/books/sessions whose id/name contains substring\n\
         \t--budget <tokens>             Explicit Plan A <scene_brief> token budget (default: elastic safety ceiling at {DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS} context tokens)\n\
         \t--fair-baseline-budget <tok>  Optional hard token cap applied to Legacy Baseline <worldinfo> (default: uncapped world_info_budget_cap=0, while always simulating 4,096-token capped survival/truncation alongside)\n\
         \t--real-db                     Load real worldbooks from isolated temp copy of library.db (5 real benchmark cases; defaults to local-only IR compile)\n\
         \t--real-arknights-tavern       Full real Arknights tavern RP eval (明日方舟.png + real persona_state + active preset + linked worldbook + ALL active globalSelect books; mutually exclusive with --real-db; defaults to local-only IR compile)\n\
         \t--global-sweep                (with --real-arknights-tavern) Deterministic random-entry recall sweep across EVERY enabled global worldbook\n\
         \t--multi-turn                  (with --real-arknights-tavern) Run 3 stateful multi-turn real-tavern RP sessions (11 total turns)\n\
         \t--semantics-audit             Run self-contained 23/23 native-semantic + unit-vector + adaptive-agent + v12 polarity/negation/obsolete/conditional gate + 15-unit mega-entry isolation + multi-scope character-switch cache + v13 runtime condition evaluator (S10a-c) & comma-free contrast (S10d) + non-blocking bg vector sync + budget + cache audit via real SqliteLibrary + isolated RedbVectorStore + WorldCompilerService + ContextCompilerService + live QuickJS TemplateSession\n\
         \t--multihop-live               Run Fair 17-Scenario Blind Real-World Live Benchmark (S1..S7 + S8a Negated Trigger, S8b Obsolete Rule, S9a 15-Unit Mega-Entry Silver Dagger Isolation, S9b 15-Unit Mega-Entry Crimson Sword Precision, S10a Full Moon Unsatisfied, S10b Full Moon Satisfied, S10c Distant Glance Not Triggered, S10d Comma-Free Contrast Recall) with ALL 3 modes (Legacy, CompilerLocal, CompilerLlm) executing through ContextCompilerService::compile_chat_context + Structured LLM-as-Judge\n\
         \t--airp-multiturn              Run independent Multi-Turn AI RP Acceptance Suite (S1–S8 incl. S5A/S5B: AI prop intro, anti-flickering pronouns, topic pivot, rule rejection, explicit NPC + semantic/alias prop recall, >600 tok blue-light lore catalog read, prose/style verbatim examples & banned words, long-chat regen/edit isolation + English <reading_guide>); supports --dry-run (mock agent), --no-llm-plan (local-only), or live OpenAI-compatible API mode\n\
         \t--airp-e2e                    Run End-to-End 14-Turn Double-Blind AI RP Comparison (Legacy vs CompilerLlm through production ContextCompilerService with independent Writer rollouts, 5-dim Structured Judge, and position-swapped Pairwise Blind Judge)\n\
         \t--real-local-embeddings       Use real CandleLocalEmbeddingRepository weights instead of deterministic SemanticFeatureLocalEmbeddingRepo\n\
         \t--remote-embed-url <url>      OpenAI-compatible embedding base URL (e.g. https://api.example.com/v1); requires --remote-embed-model and env TT_EVAL_REMOTE_EMBED_API_KEY\n\
         \t--remote-embed-model <model>  Remote OpenAI-compatible embedding model ID (e.g. Qwen3-Embedding-8B); takes precedence over --real-local-embeddings\n\
         \t--sample-seed <u64>           Deterministic PRNG seed for --global-sweep (default: {DEFAULT_SAMPLE_SEED})\n\
         \t--force-llm-compile           Enable LLM offline IR compilation in --real-db / --real-arknights-tavern mode (conflicts with --no-llm-compile and --airp-multiturn)\n\
         \t--no-llm-compile              Use local-only offline IR compilation\n\
         \t--no-llm-plan                 Use local-only deterministic planner\n\
         \t--dry-run                     Run compile + plan without calling Writer LLM API\n\
         \t--strict                      Exit non-zero if --airp-multiturn has any failing scenario (default: exploration mode exits 0)\n\
         \t--json-report <path>          Write full machine-readable JSON report (refuses existing files by default)\n\
         \t--overwrite-report            Allow --json-report to overwrite an existing .json file outside live data roots\n\
         \t-h, --help                    Show this help message"
    );
}

#[derive(Debug, Clone)]
struct ResolvedHostDataPaths {
    data_root: PathBuf,
    grant_candidate_app_roots: Vec<PathBuf>,
}

fn default_app_data_base_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
    }
    #[cfg(target_os = "windows")]
    {
        env::var_os("APPDATA").map(PathBuf::from)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
    }
}

fn default_app_root() -> Option<PathBuf> {
    let base = default_app_data_base_dir()?;
    let primary = base.join("com.lumentavern.client");
    if primary.exists() {
        return Some(primary);
    }
    // Smooth fallback to the legacy com.tauritavern.client directory when
    // com.lumentavern.client has not been created/migrated yet.
    let legacy = base.join("com.tauritavern.client");
    if legacy.exists() {
        return Some(legacy);
    }
    Some(primary)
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

fn resolve_host_data_paths(
    explicit_data_root: Option<&Path>,
) -> Result<ResolvedHostDataPaths, String> {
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
        .map_err(|err| {
            format!(
                "Failed to inspect snapshot file '{}': {err}",
                path.display()
            )
        })?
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

/// Metadata for a verified read-only copy of the host vector database snapshot.
#[derive(Debug, Clone)]
struct CopiedVectorSnapshotInfo {
    source_file_name: &'static str,
    dest_path: PathBuf,
    bytes: u64,
    needs_legacy_worldinfo_migration: bool,
}

/// Copies an existing host vector DB (`vectors-v2.redb`, falling back to legacy
/// `worldinfo-v1.redb` or `vectors.redb`) from `live_vectors_dir` into `snap_vectors_dir`
/// using strictly read-only OS file reads plus a pre/post `(len, modified)` consistency check
/// with bounded retry so the eval harness never opens, locks, mutates, or reads a torn live DB.
///
/// Legacy v1 files keep their original filename inside `snap_vectors_dir` and set
/// `needs_legacy_worldinfo_migration = true` so `prepare_isolated_vector_store` migrates them
/// into the unified `vectors-v2.redb` under the production `"worldinfo"` namespace.
fn copy_vector_db_snapshot_readonly(
    live_vectors_dir: &Path,
    snap_vectors_dir: &Path,
) -> Result<Option<CopiedVectorSnapshotInfo>, String> {
    const MAX_ATTEMPTS: usize = 3;

    let mut chosen: Option<(&'static str, PathBuf, bool)> = None;
    for (candidate_name, is_legacy) in [
        ("vectors-v2.redb", false),
        ("worldinfo-v1.redb", true),
        ("vectors.redb", true),
    ] {
        let src_path = live_vectors_dir.join(candidate_name);
        if src_path.is_file() {
            chosen = Some((candidate_name, src_path, is_legacy));
            break;
        }
    }
    let Some((source_file_name, src_path, needs_legacy_worldinfo_migration)) = chosen else {
        return Ok(None);
    };
    let dest_path = snap_vectors_dir.join(source_file_name);

    let mut last_error = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let pre_meta = fs::metadata(&src_path).map_err(|err| {
            format!(
                "Failed to stat live vector DB '{}': {err}",
                src_path.display()
            )
        })?;
        let pre_fp = (pre_meta.len(), pre_meta.modified().ok());

        let _ = fs::remove_file(&dest_path);
        fs::copy(&src_path, &dest_path).map_err(|err| {
            format!(
                "Failed to copy read-only vector DB snapshot '{}' -> '{}': {err}",
                src_path.display(),
                dest_path.display()
            )
        })?;

        let post_meta = fs::metadata(&src_path).map_err(|err| {
            let _ = fs::remove_file(&dest_path);
            format!(
                "Failed to re-stat live vector DB '{}': {err}",
                src_path.display()
            )
        })?;
        let post_fp = (post_meta.len(), post_meta.modified().ok());
        let dest_len = fs::metadata(&dest_path)
            .map(|m| m.len())
            .unwrap_or_default();

        if pre_fp == post_fp && dest_len == pre_fp.0 {
            ensure_snapshot_file_writable(&dest_path)?;
            return Ok(Some(CopiedVectorSnapshotInfo {
                source_file_name,
                dest_path,
                bytes: dest_len,
                needs_legacy_worldinfo_migration,
            }));
        }

        let _ = fs::remove_file(&dest_path);
        last_error = format!(
            "Live vector DB '{}' changed concurrently during read-only snapshot attempt {attempt}/{MAX_ATTEMPTS} (pre_len={}, post_len={}, dest_len={dest_len})",
            src_path.display(),
            pre_fp.0,
            post_fp.0,
        );
        if attempt < MAX_ATTEMPTS {
            thread::sleep(Duration::from_millis(50));
        }
    }

    Err(last_error)
}

/// Opens the isolated `vectors-v2.redb` store inside `snap_vectors_dir`, migrating any copied
/// legacy `worldinfo-v1.redb` / `vectors.redb` snapshot into the production `"worldinfo"`
/// namespace using `RedbVectorStore::migrate_legacy_redb_file` (never touching live host files).
async fn prepare_isolated_vector_store(
    snap_vectors_dir: &Path,
    copied_snapshot: Option<&CopiedVectorSnapshotInfo>,
) -> Result<(Arc<RedbVectorStore>, usize), String> {
    let store = Arc::new(RedbVectorStore::with_cache_size(
        snap_vectors_dir.join("vectors-v2.redb"),
        4 * 1024 * 1024,
    ));
    let migrated = if let Some(info) = copied_snapshot
        && info.needs_legacy_worldinfo_migration
    {
        store
            .migrate_legacy_redb_file(&info.dest_path, "worldinfo")
            .await
            .map_err(|err| {
                format!(
                    "Failed to migrate isolated legacy vector snapshot '{}': {err}",
                    info.source_file_name
                )
            })?
    } else {
        0
    };
    Ok((store, migrated))
}

/// Isolated provider & real-DB runtime backed strictly by a temporary read-only copy
/// of `<data_root>/_tauritavern/library.db`. Dropping this struct deletes the temp copy.
struct IsolatedProviderRuntime {
    _temp_dir: TempDir,
    snap_db_path: PathBuf,
    world_info_repo: Arc<dyn WorldInfoRepository>,
    world_compiler_repo: Arc<dyn WorldCompilerRepository>,
    world_compiler_service: Arc<WorldCompilerService>,
    prompt_template_service: Arc<PromptTemplateService>,
    llm_client: Option<Arc<ChatCompletionCompilerLlmClient>>,
    remote_embed_route: Option<EvalRemoteEmbeddingRoute>,
    copied_vectors_snapshot: Option<CopiedVectorSnapshotInfo>,
    resolved_model_id: String,
    resolved_source_label: String,
    proxy_enabled: bool,
    grants_loaded: usize,
}

fn build_isolated_prompt_template_service(
    scratch_root: &Path,
    world_info_repo: Arc<dyn WorldInfoRepository>,
) -> Result<Arc<PromptTemplateService>, String> {
    let ejs_scratch_dir = scratch_root.join("ejs-scratch");
    let ejs_default_user = ejs_scratch_dir.join("default-user");
    let ejs_characters_dir = ejs_default_user.join("characters");
    fs::create_dir_all(&ejs_characters_dir)
        .map_err(|err| format!("Failed to create isolated EJS scratch dir: {err}"))?;
    let ejs_default_avatar = ejs_default_user.join("default.png");
    fs::write(&ejs_default_avatar, b"png")
        .map_err(|err| format!("Failed to write isolated EJS placeholder avatar: {err}"))?;

    // Separate empty scratch SQLite DB so PromptTemplateService NEVER reads or writes
    // real chats, real character saves, real presets, or real user settings — only
    // `world_info_repo` points to the isolated library.db snapshot for worldbooks.
    let scratch_library = SqliteLibrary::open(&ejs_scratch_dir)
        .map_err(|err| format!("Failed to open isolated EJS scratch sqlite: {err}"))?;
    let agent_repo = Arc::new(SqliteAgentRepository::new(
        Arc::clone(&scratch_library),
        ejs_scratch_dir.join("_tauritavern/agent-workspaces"),
    ));
    let chat_repo = Arc::new(SqliteChatRepository::new(
        Arc::clone(&scratch_library),
        Default::default(),
        Arc::default(),
        COMMIT_FRAME_BYTES,
    ));
    let settings_repo: Arc<dyn SettingsRepository> = Arc::new(SqliteSettingsRepository::new(
        Arc::clone(&scratch_library),
        ejs_default_user.clone(),
        JsonDocument::default(),
        TauriTavernSettings::default(),
        Arc::default(),
        COMMIT_FRAME_BYTES,
    ));
    let character_repo = Arc::new(SqliteCharacterRepository::new(
        Arc::clone(&scratch_library),
        ejs_characters_dir,
        ejs_default_user.join("user/images"),
        ejs_default_avatar,
        Arc::new(MediaAvatarImageProcessor),
    ));
    let chat_state_service = Arc::new(ChatStateService::new(
        agent_repo as Arc<dyn ChatStateRepository>,
        settings_repo,
    ));

    Ok(Arc::new(
        PromptTemplateService::new(
            Arc::new(QuickJsPromptTemplateEvaluator::new()),
            chat_state_service,
            world_info_repo,
            character_repo,
            chat_repo.clone(),
            chat_repo,
        )
        .with_host_scope_coordinator(Arc::new(HostVariableScopeCoordinator::new())),
    ))
}

impl IsolatedProviderRuntime {
    async fn initialize(
        host_paths: &ResolvedHostDataPaths,
        model_id: &str,
        model_explicit: bool,
        source_override: Option<String>,
        enable_live_llm: bool,
        real_local_embeddings: bool,
        remote_embed: Option<&RemoteOpenAiEmbedConfig>,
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
        let snap_vectors_dir = snap_user_dir.join("vectors");
        fs::create_dir_all(&snap_private_dir)
            .map_err(|err| format!("Failed to create snapshot _tauritavern dir: {err}"))?;
        fs::create_dir_all(&snap_vectors_dir)
            .map_err(|err| format!("Failed to create snapshot vectors dir: {err}"))?;

        copy_consistent_sqlite_snapshot(&live_db_dir, &snap_private_dir)?;
        let copied_vectors_snapshot = copy_vector_db_snapshot_readonly(
            &host_paths.data_root.join("default-user").join("vectors"),
            &snap_vectors_dir,
        )?;
        let snap_db_path = snap_private_dir.join("library.db");

        let provider_library = SqliteLibrary::open(temp_dir.path())
            .map_err(|err| format!("Failed to open isolated snapshot library.db: {err}"))?;

        let native_settings =
            load_native_settings_from_sqlite(&provider_library, &TauriTavernSettings::default())
                .unwrap_or_default();
        let configured_compiler_api =
            native_settings
                .world_compiler
                .api
                .clone()
                .and_then(|mut api| {
                    api.normalize().ok()?;
                    (!api.secret_id.trim().is_empty()).then_some(api)
                });

        let world_info_repo: Arc<dyn WorldInfoRepository> =
            Arc::new(SqliteWorldInfoRepository::new(
                Arc::clone(&provider_library),
                Arc::new(PageGeneration::default()),
                COMMIT_FRAME_BYTES,
            ));
        let world_compiler_repo: Arc<dyn WorldCompilerRepository> = Arc::new(
            SqliteWorldCompilerRepository::new(Arc::clone(&provider_library)),
        );
        let vector_secret_repo: Arc<dyn SecretRepository> =
            Arc::new(SqliteSecretRepository::new(Arc::clone(&provider_library)));

        // Resolve a single unified remote embedding route for both explicit `--remote-embed-url`
        // CLI overrides and auto-inherited native `world_compiler.api` remote settings (only when
        // live remote calls are authorized). Never logs or prints secrets.
        let remote_embed_route: Option<EvalRemoteEmbeddingRoute> = if let Some(cfg) = remote_embed {
            Some(EvalRemoteEmbeddingRoute::from_embed_config(cfg)?)
        } else if enable_live_llm
            && !real_local_embeddings
            && native_settings.world_compiler.embedding_source
                == WorldCompilerEmbeddingSource::Remote
            && let Some(api) = configured_compiler_api.as_ref()
            && api.embedding_model.is_some()
            && let Ok(Some(api_key)) = vector_secret_repo
                .read_secret(&api.secret_slot(), Some(&api.secret_id))
                .await
            && !api_key.trim().is_empty()
        {
            Some(EvalRemoteEmbeddingRoute::from_world_compiler_api(
                api, api_key,
            )?)
        } else {
            None
        };

        let (snap_vector_store, _migrated_legacy_vectors) =
            prepare_isolated_vector_store(&snap_vectors_dir, copied_vectors_snapshot.as_ref())
                .await?;
        let (wi_vector_repo, embedding_service, _embed_recorder) =
            if let Some(ref route) = remote_embed_route {
                build_eval_vector_stack_with_store_and_remote_route(
                    snap_vector_store,
                    vector_secret_repo,
                    route,
                )?
            } else {
                build_eval_vector_stack_with_store(
                    snap_vector_store,
                    vector_secret_repo,
                    real_local_embeddings,
                )?
            };
        let base_world_compiler_service =
            WorldCompilerService::new(world_info_repo.clone(), world_compiler_repo.clone())
                .with_vector_recall(wi_vector_repo, embedding_service);
        let world_compiler_service = Arc::new(if let Some(ref route) = remote_embed_route {
            base_world_compiler_service.for_embedding_source(
                WorldCompilerEmbeddingSource::Remote,
                Some(&route.api),
                false,
            )
        } else {
            base_world_compiler_service
        });
        let prompt_template_service =
            build_isolated_prompt_template_service(temp_dir.path(), world_info_repo.clone())?;

        if !enable_live_llm {
            return Ok(Self {
                _temp_dir: temp_dir,
                snap_db_path,
                world_info_repo,
                world_compiler_repo,
                world_compiler_service,
                prompt_template_service,
                llm_client: None,
                remote_embed_route,
                copied_vectors_snapshot,
                resolved_model_id: model_id.to_string(),
                resolved_source_label: "offline-dry-run".to_string(),
                proxy_enabled: false,
                grants_loaded: 0,
            });
        }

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

        let use_configured_compiler_api =
            source_override.is_none() && configured_compiler_api.is_some();
        if let Some(api) = configured_compiler_api.as_ref()
            && use_configured_compiler_api
            && let Ok(endpoint) = url::Url::parse(&api.base_url)
        {
            http_client_pool.allow_user_endpoints(&[endpoint.origin().ascii_serialization()]);
        }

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

        let (llm_client, resolved_source_label, resolved_model_id) =
            if use_configured_compiler_api && let Some(mut api) = configured_compiler_api {
                if model_explicit && !model_id.trim().is_empty() {
                    api.model = model_id.trim().to_string();
                }
                let effective_model = api.model.clone();
                let label = format!(
                    "world_compiler_api({}@{})",
                    api.model,
                    sanitize_url_for_log(&api.base_url)
                );
                let client = Arc::new(ChatCompletionCompilerLlmClient::from_compiler_api(
                    chat_completion_service,
                    settings_repository,
                    &api,
                ));
                (client, label, effective_model)
            } else {
                let client = Arc::new(ChatCompletionCompilerLlmClient::new(
                    chat_completion_service,
                    settings_repository,
                    model_id.to_string(),
                    source_override,
                ));
                (client, resolved_source_label, model_id.to_string())
            };

        Ok(Self {
            _temp_dir: temp_dir,
            snap_db_path,
            world_info_repo,
            world_compiler_repo,
            world_compiler_service,
            prompt_template_service,
            llm_client: Some(llm_client),
            remote_embed_route,
            copied_vectors_snapshot,
            resolved_model_id,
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
    (
        WorldBookScope::Global,
        "足部与鞋袜形色物性·视觉触觉还原引擎v2.5",
    ),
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
        forbidden_leaks: &[
            "<UpdateVariable>",
            "<Analysis>",
            "mvu_update",
            "人外做爱",
            "触手",
        ],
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
        for (tier_system, tier_priority) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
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
        .or_else(|| {
            card_val
                .pointer("/name")
                .and_then(serde_json::Value::as_str)
        })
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

    let persona_val: serde_json::Value = serde_json::from_str(&persona_state_raw)
        .map_err(|err| format!("Failed to parse settings_sections('persona_state') JSON: {err}"))?;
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

    let preset_val: serde_json::Value = serde_json::from_str(&preset_raw).map_err(|err| {
        format!("Failed to parse OpenAI preset '{active_preset_name}' JSON: {err}")
    })?;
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
            shared_books.push((
                WorldBookScope::Persona,
                persona_book.clone(),
                persona_entries,
            ));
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
        let entries =
            load_required_world_book_entries(world_info_repo, book_name, "Configured globalSelect")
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FactScore {
    facts_hit: Vec<String>,
    facts_missed: Vec<String>,
    facts_negated: Vec<String>,
    forbidden_leaks_found: Vec<String>,
}

fn fact_starts_with_negation_cue(fact_lower: &str) -> bool {
    const SELF_NEGATING_PREFIXES: &[&str] = &[
        "不",
        "无",
        "非",
        "没",
        "禁",
        "严禁",
        "切勿",
        "do not ",
        "don't ",
        "does not ",
        "doesn't ",
        "no ",
        "not ",
        "never ",
        "without ",
    ];
    let trimmed = fact_lower.trim_start();
    SELF_NEGATING_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn extract_same_clause_tail(prefix_lower: &str, max_chars: usize) -> &str {
    let start_byte = prefix_lower
        .char_indices()
        .rev()
        .nth(max_chars.saturating_sub(1))
        .map_or(0, |(idx, _)| idx);
    let window = &prefix_lower[start_byte..];

    let mut cut_byte = 0usize;
    let mut iter = window.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        let is_hard_boundary = matches!(
            ch,
            '。' | '！'
                | '？'
                | '；'
                | '\n'
                | '\r'
                | '，'
                | ','
                | '!'
                | '?'
                | ';'
                | ':'
                | '：'
                | '（'
                | '）'
                | '('
                | ')'
        ) || (ch == '.'
            && iter
                .peek()
                .is_none_or(|(_, next)| next.is_whitespace() || !next.is_ascii_alphanumeric()));
        if is_hard_boundary {
            cut_byte = idx + ch.len_utf8();
        }
    }

    &window[cut_byte..]
}

fn gap_has_contrastive_pivot(gap_lower: &str) -> bool {
    const CN_PIVOTS: &[&str] = &[
        "而是",
        "反而是",
        "只有",
        "只需",
        "只需要",
        "仅需",
        "改为",
        "但是",
        "但",
        "却",
        "必须",
    ];
    if CN_PIVOTS.iter().any(|pivot| gap_lower.contains(pivot)) {
        return true;
    }

    const EN_PIVOTS: &[&str] = &["but", "instead", "rather", "only"];
    for &pivot in EN_PIVOTS {
        if find_last_ascii_word_match(gap_lower, pivot).is_some() {
            return true;
        }
    }
    false
}

fn find_last_ascii_word_match(haystack: &str, needle: &str) -> Option<usize> {
    let mut end = haystack.len();
    while let Some(pos) = haystack[..end].rfind(needle) {
        let before_ok = haystack[..pos]
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_ascii_alphanumeric());
        let after_idx = pos + needle.len();
        let after_ok = haystack[after_idx..]
            .chars()
            .next()
            .is_none_or(|ch| !ch.is_ascii_alphanumeric());
        if before_ok && after_ok {
            return Some(pos);
        }
        if pos == 0 {
            break;
        }
        end = pos;
    }
    None
}

fn occurrence_is_negated_by_prefix(prefix_lower: &str) -> bool {
    let clause = extract_same_clause_tail(prefix_lower, 32);
    if clause.trim().is_empty() {
        return false;
    }

    const CN_NEGATION_CUES: &[&str] = &[
        "并不需要",
        "不需要",
        "无需",
        "无须",
        "不必",
        "并不是",
        "绝不是",
        "并非",
        "不是",
        "并没有",
        "没有",
        "不存在",
        "不用",
        "从未",
        "绝非",
        "不能",
        "禁止",
        "严禁",
        "切勿",
        "不消耗",
        "不具备",
        "不拥有",
        "不使用",
        "未使用",
        "不再是",
    ];
    for &cue in CN_NEGATION_CUES {
        if let Some(pos) = clause.rfind(cue) {
            let after_cue = &clause[pos + cue.len()..];
            if after_cue.chars().count() <= 8 && !gap_has_contrastive_pivot(after_cue) {
                return true;
            }
        }
    }

    const EN_NEGATION_CUES: &[&str] = &[
        "does not require",
        "doesn't require",
        "do not require",
        "don't require",
        "does not need",
        "doesn't need",
        "do not need",
        "don't need",
        "no need for",
        "no need to",
        "never requires",
        "never needs",
        "not require",
        "not need",
        "is not",
        "are not",
        "isn't",
        "aren't",
        "without",
    ];
    for &cue in EN_NEGATION_CUES {
        if let Some(pos) = find_last_ascii_word_match(clause, cue) {
            let after_cue = &clause[pos + cue.len()..];
            let trimmed_gap = after_cue.trim();
            let gap_ok = if trimmed_gap.is_ascii() {
                trimmed_gap.chars().count() <= 12
            } else {
                trimmed_gap.chars().count() <= 8
            };
            if gap_ok && !gap_has_contrastive_pivot(after_cue) {
                return true;
            }
        }
    }

    false
}

/// Returns `true` when `fact_lower` occurs in `text_lower`, AND every occurrence is immediately
/// negated by an adjacent Chinese/English negation cue within ~8 chars before the match.
fn fact_is_negated_in_text(text_lower: &str, fact_lower: &str) -> bool {
    if fact_lower.is_empty() || fact_starts_with_negation_cue(fact_lower) {
        return false;
    }

    let mut found_any = false;
    let mut offset = 0usize;
    while let Some(rel) = text_lower[offset..].find(fact_lower) {
        found_any = true;
        let abs = offset + rel;
        if !occurrence_is_negated_by_prefix(&text_lower[..abs]) {
            return false;
        }
        let step = fact_lower.chars().next().map_or(1, char::len_utf8);
        offset = abs + step;
    }

    found_any
}

impl FactScore {
    fn evaluate(text: &str, required_facts: &[&str], forbidden_leaks: &[&str]) -> Self {
        let lower = text.to_lowercase();
        let mut facts_hit = Vec::new();
        let mut facts_missed = Vec::new();
        let mut facts_negated = Vec::new();
        for &fact in required_facts {
            let fact_lower = fact.to_lowercase();
            if lower.contains(&fact_lower) {
                if fact_is_negated_in_text(&lower, &fact_lower) {
                    facts_missed.push(fact.to_string());
                    facts_negated.push(fact.to_string());
                } else {
                    facts_hit.push(fact.to_string());
                }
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
            facts_negated,
            forbidden_leaks_found,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct BaselineEvalResult {
    budget_cap_applied: Option<usize>,
    activated_entry_count: usize,
    truncated_entry_count: usize,
    constant_hits: usize,
    keyword_direct_hits: usize,
    keyword_recursive_hits: usize,
    activated_titles: Vec<String>,
    worldinfo_estimated_tokens: usize,
    writer_prompt_estimated_tokens: usize,
    writer_prompt_api_tokens: usize,
    writer_completion_api_tokens: usize,
    total_turn_tokens: usize,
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
    agent_steps_used: usize,
    agent_tool_calls: usize,
    agent_units_discovered: usize,
    agent_skipped_sufficient: bool,
    agent_skip_reason: Option<String>,
    agent_zero_hit_rescue: bool,
    agent_budget_capped: bool,
    unit_vector_hits_count: usize,
    background_vector_sync_queued: Vec<String>,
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
    baseline_fair_capped_4096_hits: usize,
    baseline_fair_capped_4096_truncated: usize,
    baseline_fair_capped_4096_tokens: usize,
    baseline_fair_capped_4096_context_facts_hit: usize,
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
    requires_secondary_keys: Vec<String>,
    selective_blocked_without_secondary: Option<bool>,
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
    selective_negative_checks_run: usize,
    selective_negative_checks_blocked: usize,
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
    total_turns: usize,
    live_answered_turns: usize,
    fallback_turns: usize,
    live_answer_facts_hit: usize,
    live_answer_facts_total: usize,
    live_answer_facts_negated: usize,
    live_answer_leaks_total: usize,
    context_expected_books_hit: usize,
    context_expected_books_total: usize,
    context_forbidden_books_leaked: usize,
    context_facts_hit: usize,
    context_facts_total: usize,
    context_leaks_total: usize,
    total_turn_tokens: usize,
    turns: Vec<MultiTurnTurnReport>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct MultiTurnAggregateSummary {
    total_turns: usize,
    live_answered_turns: usize,
    fallback_turns: usize,
    live_answer_facts_hit: usize,
    live_answer_facts_total: usize,
    live_answer_facts_negated: usize,
    live_answer_leaks_total: usize,
    context_expected_books_hit: usize,
    context_expected_books_total: usize,
    context_forbidden_books_leaked: usize,
    context_facts_hit: usize,
    context_facts_total: usize,
    context_leaks_total: usize,
    total_turn_tokens: usize,
}

impl MultiTurnAggregateSummary {
    fn from_sessions(sessions: &[MultiTurnSessionReport]) -> Self {
        let mut agg = Self::default();
        for s in sessions {
            agg.total_turns += s.total_turns;
            agg.live_answered_turns += s.live_answered_turns;
            agg.fallback_turns += s.fallback_turns;
            agg.live_answer_facts_hit += s.live_answer_facts_hit;
            agg.live_answer_facts_total += s.live_answer_facts_total;
            agg.live_answer_facts_negated += s.live_answer_facts_negated;
            agg.live_answer_leaks_total += s.live_answer_leaks_total;
            agg.context_expected_books_hit += s.context_expected_books_hit;
            agg.context_expected_books_total += s.context_expected_books_total;
            agg.context_forbidden_books_leaked += s.context_forbidden_books_leaked;
            agg.context_facts_hit += s.context_facts_hit;
            agg.context_facts_total += s.context_facts_total;
            agg.context_leaks_total += s.context_leaks_total;
            agg.total_turn_tokens += s.total_turn_tokens;
        }
        agg
    }
}

#[derive(Debug, Clone, Serialize)]
struct SemanticsAuditCheckResult {
    id: String,
    name: String,
    passed: bool,
    detail: String,
}

#[derive(Debug, Clone, Serialize)]
struct SemanticsAuditReport {
    passed_count: usize,
    total_count: usize,
    all_passed: bool,
    checks: Vec<SemanticsAuditCheckResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WriterJudgeVerdict {
    rule_accurately_applied: bool,
    contradicted_or_negated: bool,
    #[serde(default)]
    applied_facts: Vec<String>,
    #[serde(default)]
    missed_or_wrong_facts: Vec<String>,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Clone, Serialize)]
struct MultiHopModeComparison {
    mode: String,
    recalled_hops: usize,
    total_hops: usize,
    recalled_hop_labels: Vec<String>,
    missed_hop_labels: Vec<String>,
    context_has_dice_rule: bool,
    context_has_bloodline: bool,
    context_has_frenzy: bool,
    unit_vector_hits_count: usize,
    agent_steps_used: usize,
    agent_tool_calls: usize,
    agent_units_discovered: usize,
    agent_skipped_sufficient: bool,
    agent_zero_hit_rescue: bool,
    agent_budget_capped: bool,
    conditional_edges_evaluated: usize,
    conditional_edges_satisfied: usize,
    conditional_edges_unsatisfied: usize,
    conditional_edges_unknown: usize,
    brief_tokens: usize,
    reconstructor_prompt_tokens: usize,
    reconstructor_completion_tokens: usize,
    reconstructor_tokens: usize,
    plan_latency_ms: u64,
    local_stage_ms: u64,
    llm_stage_ms: u64,
    writer_has_dice_rule: Option<bool>,
    writer_has_bloodline: Option<bool>,
    writer_has_frenzy: Option<bool>,
    judge_rule_accurate: Option<bool>,
    judge_contradicted: Option<bool>,
    judge_reason: Option<String>,
    writer_prompt_tokens: usize,
    writer_completion_tokens: usize,
    total_billed_tokens: usize,
    writer_latency_ms: u64,
    total_latency_ms: u64,
    writer_reply_preview: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct MultiHopSimpleTurnResult {
    user_input: String,
    agent_steps_used: usize,
    agent_tool_calls: usize,
    agent_units_discovered: usize,
    agent_skipped_sufficient: bool,
    agent_skip_reason: Option<String>,
    zero_call_skipped: bool,
    finished_in_one_step: bool,
    simple_fact_recalled: bool,
    brief_tokens: usize,
    reconstructor_tokens: usize,
    writer_prompt_tokens: usize,
    writer_completion_tokens: usize,
    total_billed_tokens: usize,
    plan_latency_ms: u64,
    writer_latency_ms: u64,
    total_latency_ms: u64,
    writer_reply_preview: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct LiveScenarioModeMetrics {
    mode: String,
    context_facts_hit: usize,
    context_facts_total: usize,
    context_hit_labels: Vec<String>,
    context_missed_labels: Vec<String>,
    context_forbidden_leaks: Vec<String>,
    context_forbidden_leaks_count: usize,
    context_precision_ok: bool,
    writer_facts_hit: Option<usize>,
    writer_facts_total: usize,
    writer_hit_labels: Vec<String>,
    writer_missed_labels: Vec<String>,
    writer_forbidden_leaks: Vec<String>,
    judge_rule_accurate: Option<bool>,
    judge_contradicted: Option<bool>,
    judge_reason: Option<String>,
    unit_vector_hits_count: usize,
    agent_steps_used: usize,
    agent_tool_calls: usize,
    agent_units_discovered: usize,
    agent_skipped_sufficient: bool,
    agent_skip_reason: Option<String>,
    agent_zero_hit_rescue: bool,
    agent_budget_capped: bool,
    conditional_edges_evaluated: usize,
    conditional_edges_satisfied: usize,
    conditional_edges_unsatisfied: usize,
    conditional_edges_unknown: usize,
    brief_tokens: usize,
    agent_prompt_tokens: usize,
    agent_completion_tokens: usize,
    agent_total_tokens: usize,
    writer_prompt_estimated_tokens: usize,
    writer_prompt_tokens: usize,
    writer_completion_tokens: usize,
    writer_total_tokens: usize,
    total_billed_tokens: usize,
    plan_latency_ms: u64,
    local_stage_ms: u64,
    llm_stage_ms: u64,
    writer_latency_ms: u64,
    total_latency_ms: u64,
    writer_reply_preview: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct LiveScenarioResult {
    id: String,
    title: String,
    user_input: String,
    legacy: LiveScenarioModeMetrics,
    compiler_local: LiveScenarioModeMetrics,
    compiler_llm_agent: LiveScenarioModeMetrics,
}

#[derive(Debug, Clone, Serialize)]
struct MultiHopBracketlessChatPathReport {
    book_name: String,
    bracketless_verified: bool,
    legacy: MultiHopModeComparison,
    compiler_local: MultiHopModeComparison,
    compiler_llm_agent: MultiHopModeComparison,
}

#[derive(Debug, Clone, Serialize)]
struct NovelAliasZeroHitMatrixReport {
    book_name: String,
    bracketless_verified: bool,
    novel_alias_verified: bool,
    novel_alias_chain: MultiHopBracketlessChatPathReport,
    short_action_query: LiveScenarioResult,
    long_atmospheric_reaction: LiveScenarioResult,
    short_action_woke_zero_hit_rescue: bool,
    long_atmospheric_zero_wasted_calls: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct LiveModeJudgeAggregate {
    pub passed: usize,
    pub planned_total: usize,
    pub writer_errors: usize,
    pub judge_errors: usize,
    pub semantic_failures: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct MultiHopJudgeSummary {
    legacy: LiveModeJudgeAggregate,
    compiler_local: LiveModeJudgeAggregate,
    compiler_llm_agent: LiveModeJudgeAggregate,
}

#[derive(Debug, Clone, Serialize)]
struct V12AdversarialLiveSummary {
    s8a_negated_trigger_zero_leaks_local: bool,
    s8a_negated_trigger_zero_leaks_agent: bool,
    s8b_obsolete_rule_zero_leaks_local: bool,
    s8b_obsolete_rule_zero_leaks_agent: bool,
    s9a_mega_isolation_zero_leaks_local: bool,
    s9a_mega_isolation_zero_leaks_agent: bool,
    s9b_mega_precision_exact_local: bool,
    s9b_mega_precision_exact_agent: bool,
}

#[derive(Debug, Clone, Serialize)]
struct V13ConditionalLiveSummary {
    s10a_full_moon_unsatisfied_zero_leaks_local: bool,
    s10a_full_moon_unsatisfied_zero_leaks_agent: bool,
    s10b_full_moon_satisfied_full_chain_local: bool,
    s10b_full_moon_satisfied_full_chain_agent: bool,
    s10c_distant_glance_zero_leaks_local: bool,
    s10c_distant_glance_zero_leaks_agent: bool,
    s10d_comma_free_contrast_full_chain_local: bool,
    s10d_comma_free_contrast_full_chain_agent: bool,
    s10a_agent_cond_evaluated: usize,
    s10a_agent_cond_unsatisfied: usize,
    s10b_agent_cond_evaluated: usize,
    s10b_agent_cond_satisfied: usize,
    s10c_agent_cond_evaluated: usize,
    s10c_agent_cond_unsatisfied: usize,
}

#[derive(Debug, Clone, Serialize)]
struct MultiHopLiveReport {
    model: String,
    source_mode: String,
    dry_run: bool,
    real_local_embeddings: bool,
    embedding_mode: String,
    all_modes_via_context_compiler_service: bool,
    warm_vector_sync_ms: u64,
    warm_unit_vectors_synced: usize,
    warm_unit_vectors_expected: usize,
    judge_summary: MultiHopJudgeSummary,
    scenarios: Vec<LiveScenarioResult>,
    multihop_user_input: String,
    legacy: MultiHopModeComparison,
    compiler_local: MultiHopModeComparison,
    compiler_llm_agent: MultiHopModeComparison,
    simple_turn_agent: MultiHopSimpleTurnResult,
    s6_bracketless_chat_path: MultiHopBracketlessChatPathReport,
    s7_novel_alias_and_zero_hit_matrix: NovelAliasZeroHitMatrixReport,
    v12_adversarial_scenarios: V12AdversarialLiveSummary,
    v13_conditional_scenarios: V13ConditionalLiveSummary,
}

#[derive(Debug, Clone, Serialize)]
struct EvalRunReport {
    model: String,
    source_mode: String,
    budget: Option<usize>,
    fair_baseline_budget: Option<usize>,
    real_db: bool,
    real_arknights_tavern: bool,
    global_sweep_enabled: bool,
    multi_turn_enabled: bool,
    semantics_audit_enabled: bool,
    multihop_live_enabled: bool,
    airp_multiturn_enabled: bool,
    airp_e2e_enabled: bool,
    real_local_embeddings: bool,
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
    multi_turn_summary: Option<MultiTurnAggregateSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multi_turn_sessions: Option<Vec<MultiTurnSessionReport>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    semantics_audit: Option<SemanticsAuditReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multihop_live: Option<MultiHopLiveReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    airp_multiturn: Option<airp_multiturn::AirpMultiTurnReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    airp_e2e: Option<airp_e2e::AirpE2eSuiteReport>,
}

pub(crate) struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub(crate) fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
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
        [
            '#', '*', '`', '>', '【', '】', '[', ']', '(', ')', '（', '）', '"', '\'',
        ],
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

fn required_secondary_keys_for_probe(entry: &WorldEntry) -> Vec<String> {
    if entry.constant || !entry.selective || entry.secondary_keys.is_empty() {
        return Vec::new();
    }
    let non_empty: Vec<String> = entry
        .secondary_keys
        .iter()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Vec::new();
    }
    match entry.selective_logic {
        SelectiveLogic::AndAny => vec![non_empty[0].clone()],
        SelectiveLogic::AndAll => non_empty,
        SelectiveLogic::NotAll | SelectiveLogic::NotAny => Vec::new(),
    }
}

fn remove_substring_case_insensitive(text: &str, needle: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    if needle.is_ascii() {
        return replace_ascii_case_insensitive(text, needle, "");
    }
    text.replace(needle, "")
}

fn build_global_sweep_probe_with_secondary(
    persona_name: &str,
    book_name: &str,
    entry: &WorldEntry,
    include_secondary_keys: bool,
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
    let mut raw_query = if book_name.contains("气味") || book_name.contains("嗅") {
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

    let required_secondary = required_secondary_keys_for_probe(entry);
    if !required_secondary.is_empty() {
        if include_secondary_keys {
            let suffix = format!("（情境：{}）", required_secondary.join("、"));
            let suffix_chars = suffix.chars().count();
            let body_max = 120usize.saturating_sub(suffix_chars).max(40);
            let clipped_body = clip_probe_query(&raw_query, body_max);
            let body_no_period = clipped_body.trim_end_matches('。');
            return format!("{body_no_period}{suffix}。");
        }
        // Negative selective check: ensure none of the entry's secondary keys accidentally appear.
        for sec in &entry.secondary_keys {
            let trimmed = sec.trim();
            if !trimmed.is_empty() {
                raw_query = remove_substring_case_insensitive(&raw_query, trimmed);
            }
        }
    }

    clip_probe_query(&raw_query, 120)
}

fn build_global_sweep_probe_input(
    persona_name: &str,
    book_name: &str,
    entry: &WorldEntry,
) -> String {
    build_global_sweep_probe_with_secondary(persona_name, book_name, entry, true)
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
                        WorldBookScope::Chat | WorldBookScope::Persona | WorldBookScope::Character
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
    sync_unit_vectors: bool,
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
                sync_unit_vectors,
                max_concurrency: 4,
                ..Default::default()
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

fn compute_total_turn_tokens(
    reconstructor_prompt_tokens: usize,
    reconstructor_completion_tokens: usize,
    writer_prompt_api_tokens: usize,
    writer_completion_api_tokens: usize,
    writer_prompt_estimated_tokens: usize,
) -> usize {
    let writer_tokens = if writer_prompt_api_tokens > 0 || writer_completion_api_tokens > 0 {
        writer_prompt_api_tokens + writer_completion_api_tokens
    } else {
        writer_prompt_estimated_tokens
    };
    reconstructor_prompt_tokens + reconstructor_completion_tokens + writer_tokens
}

#[derive(Debug, Clone)]
struct LegacyCappedSimulation {
    surviving_hits: usize,
    truncated_hits: usize,
    constant_hits: usize,
    keyword_direct_hits: usize,
    keyword_recursive_hits: usize,
    activated_titles: Vec<String>,
    worldinfo_block: String,
    worldinfo_tokens: usize,
    context_score: FactScore,
}

fn simulate_legacy_capped_worldinfo(
    candidates: &[GreenLightCandidate],
    hits: &[tt_domain::models::world_info::matcher::GreenLightHit],
    cap_tokens: usize,
    case: &EvalCase,
    expanded_persona: &str,
    user_name: &str,
) -> LegacyCappedSimulation {
    let mut surviving_hits = 0usize;
    let mut truncated_hits = 0usize;
    let mut constant_hits = 0usize;
    let mut keyword_direct_hits = 0usize;
    let mut keyword_recursive_hits = 0usize;
    let mut activated_titles = Vec::<String>::new();
    let mut raw_blocks = Vec::<String>::new();
    let mut used_tokens = 0usize;

    for hit in hits {
        let entry = &candidates[hit.candidate_index].entry;
        let trimmed = entry.content.trim();
        let expanded_entry = if trimmed.is_empty() {
            String::new()
        } else {
            expand_macros_for_eval(trimmed, &case.character_name, user_name)
        };
        let entry_tokens = if expanded_entry.is_empty() {
            0
        } else {
            estimate_tokens_fast(&expanded_entry)
        };

        let admitted = cap_tokens == 0
            || entry.ignore_budget
            || entry_tokens == 0
            || used_tokens + entry_tokens <= cap_tokens;
        if !admitted {
            truncated_hits += 1;
            continue;
        }

        surviving_hits += 1;
        used_tokens += entry_tokens;
        match hit.reason {
            GreenLightHitReason::Constant => constant_hits += 1,
            GreenLightHitReason::KeywordDirect => keyword_direct_hits += 1,
            GreenLightHitReason::KeywordRecursive => keyword_recursive_hits += 1,
            _ => {}
        }
        let label = if entry.comment.trim().is_empty() {
            format!("{}#{}", entry.book_name, entry.uid)
        } else {
            format!(
                "{}#{} ({})",
                entry.book_name,
                entry.uid,
                entry.comment.trim()
            )
        };
        activated_titles.push(label);
        if !expanded_entry.is_empty() {
            raw_blocks.push(expanded_entry);
        }
    }

    let worldinfo_block = if raw_blocks.is_empty() {
        String::new()
    } else {
        format!("<worldinfo>\n{}\n</worldinfo>", raw_blocks.join("\n\n"))
    };
    let worldinfo_tokens = estimate_tokens_fast(&worldinfo_block);
    let system_prompt = if worldinfo_block.is_empty() {
        expanded_persona.to_string()
    } else {
        format!("{expanded_persona}\n\n{worldinfo_block}")
    };
    let context_score =
        FactScore::evaluate(&system_prompt, &case.required_facts, &case.forbidden_leaks);

    LegacyCappedSimulation {
        surviving_hits,
        truncated_hits,
        constant_hits,
        keyword_direct_hits,
        keyword_recursive_hits,
        activated_titles,
        worldinfo_block,
        worldinfo_tokens,
        context_score,
    }
}

fn evaluate_legacy_baseline_context(
    case: &EvalCase,
    user_name: &str,
    fair_baseline_budget: Option<usize>,
) -> (String, BaselineEvalResult, LegacyCappedSimulation) {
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
    // budget=100%, cap=0 (unless overridden by --fair-baseline-budget).
    let config = GreenLightConfig {
        scan_depth: 4,
        case_sensitive: false,
        match_whole_words: false,
        recursive: true,
        max_recursion_steps: 0,
        ..GreenLightConfig::default()
    };

    let green_out = evaluate_green_light(&candidates, &scan, &config, &MacroEngine::default());
    let expanded_persona =
        expand_macros_for_eval(&case.character_persona, &case.character_name, user_name);

    // Always compute the realistic 4,096-token capped SillyTavern simulation alongside the active
    // baseline so reports transparently show BOTH uncapped bloat AND capped silent truncation.
    let capped_4096 = simulate_legacy_capped_worldinfo(
        &candidates,
        &green_out.hits,
        FAIR_BASELINE_REFERENCE_CAP_TOKENS,
        case,
        &expanded_persona,
        user_name,
    );

    let applied_sim = match fair_baseline_budget {
        Some(cap) if cap == FAIR_BASELINE_REFERENCE_CAP_TOKENS => capped_4096.clone(),
        Some(cap) => simulate_legacy_capped_worldinfo(
            &candidates,
            &green_out.hits,
            cap,
            case,
            &expanded_persona,
            user_name,
        ),
        None => simulate_legacy_capped_worldinfo(
            &candidates,
            &green_out.hits,
            0,
            case,
            &expanded_persona,
            user_name,
        ),
    };

    let system_prompt = if applied_sim.worldinfo_block.is_empty() {
        expanded_persona
    } else {
        format!("{expanded_persona}\n\n{}", applied_sim.worldinfo_block)
    };

    let writer_messages = build_writer_messages(case);
    let writer_prompt_estimated_tokens =
        estimate_chat_prompt_tokens(&system_prompt, &writer_messages);

    let result = BaselineEvalResult {
        budget_cap_applied: fair_baseline_budget,
        activated_entry_count: applied_sim.surviving_hits,
        truncated_entry_count: applied_sim.truncated_hits,
        constant_hits: applied_sim.constant_hits,
        keyword_direct_hits: applied_sim.keyword_direct_hits,
        keyword_recursive_hits: applied_sim.keyword_recursive_hits,
        activated_titles: applied_sim.activated_titles,
        worldinfo_estimated_tokens: applied_sim.worldinfo_tokens,
        writer_prompt_estimated_tokens,
        writer_prompt_api_tokens: 0,
        writer_completion_api_tokens: 0,
        total_turn_tokens: writer_prompt_estimated_tokens,
        writer_latency_ms: 0,
        answer: None,
        answer_score: None,
        context_score: applied_sim.context_score,
        error: None,
    };

    (system_prompt, result, capped_4096)
}

struct SharedCompilerBackend<'a> {
    world_compiler_repo: &'a Arc<dyn WorldCompilerRepository>,
    world_compiler_service: &'a Arc<WorldCompilerService>,
    prompt_template_service: &'a Arc<PromptTemplateService>,
}

async fn begin_eval_readonly_template_session(
    prompt_template_service: &PromptTemplateService,
    active_world_books: &[String],
    case: &EvalCase,
    user_name: &str,
) -> Result<TemplateSession, String> {
    let mut chat_messages: Vec<Value> = case
        .chat_history
        .iter()
        .map(|(role, content)| {
            let is_user = role == "user";
            json!({
                "name": if is_user {
                    user_name
                } else {
                    case.character_name.as_str()
                },
                "is_user": is_user,
                "is_system": role == "system",
                "mes": content,
            })
        })
        .collect();
    chat_messages.push(json!({
        "name": user_name,
        "is_user": true,
        "is_system": false,
        "mes": case.user_input,
    }));

    let last_char_message = case
        .chat_history
        .iter()
        .rev()
        .find(|(role, _)| role != "user" && role != "system")
        .map(|(_, content)| content.clone());
    let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
        user_name: user_name.to_string(),
        char_name: case.character_name.clone(),
        last_message: Some(case.user_input.clone()),
        last_user_message: Some(case.user_input.clone()),
        last_char_message,
        last_message_id: chat_messages.len().checked_sub(1).map(|i| i as i64),
        ..Default::default()
    });

    prompt_template_service
        .begin_session_with_headers(
            TemplateSessionInit {
                evaluate_ejs: true,
                mode: TemplateEvalMode::ReadOnlyPreview,
                character: None,
                chat_messages,
                active_world_books: active_world_books.to_vec(),
                global_variables: Map::new(),
                preset_variables: Map::new(),
                character_variables: Map::new(),
                local_variables: Map::new(),
                message_variables: Map::new(),
                materialize_initial_into_local: true,
                macro_engine,
                preset_json: Value::Null,
                quick_replies_json: Value::Null,
            },
            None,
        )
        .await
        .map_err(|err| {
            format!(
                "Failed to begin isolated read-only TemplateSession for case '{}': {}",
                case.id,
                sanitize_eval_error(&err.to_string())
            )
        })
}

async fn run_single_case(
    case: &EvalCase,
    user_name: &str,
    cli: &CliArgs,
    provider_llm: Option<&ChatCompletionCompilerLlmClient>,
    shared_real_db: Option<SharedCompilerBackend<'_>>,
    inherited_remote_embed_route: Option<&EvalRemoteEmbeddingRoute>,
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
    let (baseline_system_prompt, mut baseline, capped_4096) =
        evaluate_legacy_baseline_context(case, user_name, cli.fair_baseline_budget);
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
    baseline.total_turn_tokens = compute_total_turn_tokens(
        0,
        0,
        baseline.writer_prompt_api_tokens,
        baseline.writer_completion_api_tokens,
        baseline.writer_prompt_estimated_tokens,
    );

    // -------------------------------------------------------------------------
    // Path 2: Plan A (World Compiler on shared isolated real-DB snapshot or
    // fresh per-case benchmark SQLite DB for synthetic fixtures)
    // -------------------------------------------------------------------------
    let is_real_db = shared_real_db.is_some();
    let (
        _case_temp,
        world_compiler_repo,
        world_compiler_service,
        shared_prompt_template_service,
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
            Some(Arc::clone(shared.prompt_template_service)),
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
        let case_vectors_dir = case_temp.path().join("vectors");
        fs::create_dir_all(&case_vectors_dir)
            .map_err(|err| format!("Failed to create case vectors dir for '{}': {err}", case.id))?;
        let case_secret_repo: Arc<dyn SecretRepository> =
            Arc::new(SqliteSecretRepository::new(Arc::clone(&case_library)));
        let remote_embed_cfg = cli.remote_embed_config();
        let remote_route = if let Some(cfg) = remote_embed_cfg.as_ref() {
            Some(EvalRemoteEmbeddingRoute::from_embed_config(cfg)?)
        } else {
            inherited_remote_embed_route.cloned()
        };
        let (case_vector_repo, case_embedding_service, _embed_recorder) =
            if let Some(ref route) = remote_route {
                build_eval_vector_stack_with_remote_route(
                    case_vectors_dir.join("vectors.redb"),
                    case_secret_repo,
                    route,
                )?
            } else {
                build_eval_vector_stack(
                    case_vectors_dir.join("vectors.redb"),
                    case_secret_repo,
                    cli.real_local_embeddings,
                    None,
                )?
            };
        let base_service =
            WorldCompilerService::new(world_info_repo.clone(), world_compiler_repo.clone())
                .with_vector_recall(case_vector_repo, case_embedding_service);
        let world_compiler_service = Arc::new(if let Some(ref route) = remote_route {
            base_service.for_embedding_source(
                WorldCompilerEmbeddingSource::Remote,
                Some(&route.api),
                false,
            )
        } else {
            base_service
        });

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
            None,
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
    let plan_req = PlannedWorldContextRequest {
        scoped_books,
        chat_history: case.chat_history.clone(),
        user_input: case.user_input.clone(),
        active_anchors: vec![],
        token_budget,
        explicit_token_budget: cli.budget,
        available_context_tokens,
        use_llm_reconstructor: !cli.no_llm_plan,
        enable_atomic_closure: true,
        // Match production online chat path on real-DB snapshots so unvectorized entries never
        // trigger blocking cold remote embeddings during online turn measurement.
        sync_unit_vectors_inline: !is_real_db,
        ..Default::default()
    };
    let plan_start = Instant::now();
    let planned = if let Some(prompt_template_service) = shared_prompt_template_service {
        let template_session = begin_eval_readonly_template_session(
            prompt_template_service.as_ref(),
            &all_book_names,
            case,
            user_name,
        )
        .await?;
        let runtime_evaluator = TemplateSessionRuntimeEvaluator::new(&template_session);
        world_compiler_service
            .plan_world_context_with_evaluator(&plan_req, llm_trait_opt, Some(&runtime_evaluator))
            .await
    } else {
        world_compiler_service
            .plan_world_context(&plan_req, llm_trait_opt)
            .await
    }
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
        agent_steps_used: planned.trace.agent_steps_used,
        agent_tool_calls: planned.trace.agent_tool_calls,
        agent_units_discovered: planned.trace.agent_units_discovered,
        agent_skipped_sufficient: planned.trace.agent_skipped_sufficient,
        agent_skip_reason: planned.trace.agent_skip_reason,
        agent_zero_hit_rescue: planned.trace.agent_zero_hit_rescue,
        agent_budget_capped: planned.trace.agent_budget_capped,
        unit_vector_hits_count: planned.trace.unit_vector_hits_count,
        background_vector_sync_queued: planned.trace.background_vector_sync_queued,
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
    plan_a.total_turn_tokens = compute_total_turn_tokens(
        plan_a.trace.reconstructor_prompt_tokens,
        plan_a.trace.reconstructor_completion_tokens,
        plan_a.writer_prompt_api_tokens,
        plan_a.writer_completion_api_tokens,
        plan_a.writer_prompt_estimated_tokens,
    );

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
        "  [Token Transparency] Base(card+preset+chat) est={} tok | Baseline WI est tok={} (Cap4096: {} survived / {} truncated, ~{} tok, ctx_facts={}/{}) vs Plan A <scene_brief> est tok={} (Pure WI Reduct={:.1}%) | TotalTok(in+out): Baseline={} (in={} out={}) vs Plan A={} (recon={}+{} writer={}+{})",
        base_prompt_estimated_tokens,
        baseline.worldinfo_estimated_tokens,
        capped_4096.surviving_hits,
        capped_4096.truncated_hits,
        capped_4096.worldinfo_tokens,
        capped_4096.context_score.facts_hit.len(),
        case.required_facts.len(),
        plan_a.trace.brief_tokens,
        worldinfo_reduction_pct,
        baseline.total_turn_tokens,
        baseline.writer_prompt_api_tokens,
        baseline.writer_completion_api_tokens,
        plan_a.total_turn_tokens,
        plan_a.trace.reconstructor_prompt_tokens,
        plan_a.trace.reconstructor_completion_tokens,
        plan_a.writer_prompt_api_tokens,
        plan_a.writer_completion_api_tokens,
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
        baseline_fair_capped_4096_hits: capped_4096.surviving_hits,
        baseline_fair_capped_4096_truncated: capped_4096.truncated_hits,
        baseline_fair_capped_4096_tokens: capped_4096.worldinfo_tokens,
        baseline_fair_capped_4096_context_facts_hit: capped_4096.context_score.facts_hit.len(),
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
    format!(
        "{prefix}\n... [truncated {remaining} chars]",
        remaining = count - max_chars
    )
}

fn print_summary_table(reports: &[CaseEvalReport], dry_run: bool) {
    println!();
    println!("{}", "=".repeat(184));
    println!(
        "SUMMARY TABLE ({})",
        if dry_run {
            "DRY-RUN: TotalTok(in+out) uses fast-estimated prompt tokens; facts/leaks scored on assembled context"
        } else {
            "LIVE A/B: TotalTok(in+out) = reconstructor(in+out) + writer(in+out); live answer totals count ONLY live answered cases (errors/overflows separated)"
        }
    );
    println!("{}", "=".repeat(184));
    println!(
        "{:<42} | {:>9} | {:>15} | {:>9} | {:>15} | {:>7} | {:>15} | {:>14} | {:>14} | {:>8} | {:>8}",
        "Case ID",
        "Base In",
        "Base Tot(in+out)",
        "PlanA In",
        "PlanA Tot(in+out)",
        "Reduct%",
        "Cap4096(s/t)",
        "Base F/L",
        "PlanA F/L",
        "Base ms",
        "PlanA ms",
    );
    println!("{}", "-".repeat(184));

    let mut sum_base_in = 0usize;
    let mut sum_base_tot = 0usize;
    let mut sum_plana_in = 0usize;
    let mut sum_plana_tot = 0usize;
    let mut sum_cap4096_hits = 0usize;
    let mut sum_cap4096_trunc = 0usize;
    let mut sum_base_live_cases = 0usize;
    let mut sum_base_live_req = 0usize;
    let mut sum_base_live_hits = 0usize;
    let mut sum_base_live_neg = 0usize;
    let mut sum_base_live_leaks = 0usize;
    let mut sum_plana_live_cases = 0usize;
    let mut sum_plana_live_req = 0usize;
    let mut sum_plana_live_hits = 0usize;
    let mut sum_plana_live_neg = 0usize;
    let mut sum_plana_live_leaks = 0usize;
    let mut sum_base_ctx_req = 0usize;
    let mut sum_base_ctx_hits = 0usize;
    let mut sum_base_ctx_leaks = 0usize;
    let mut sum_plana_ctx_hits = 0usize;
    let mut sum_plana_ctx_leaks = 0usize;
    let mut sum_base_ms = 0u64;
    let mut sum_plana_ms = 0u64;

    for r in reports {
        let base_in = effective_tokens(
            r.baseline.writer_prompt_api_tokens,
            r.baseline.writer_prompt_estimated_tokens,
        );
        let base_tot = r.baseline.total_turn_tokens;
        let plana_in = effective_tokens(
            r.plan_a.writer_prompt_api_tokens,
            r.plan_a.writer_prompt_estimated_tokens,
        );
        let plana_tot = r.plan_a.total_turn_tokens;

        sum_base_ctx_req += r.required_fact_count;
        sum_base_ctx_hits += r.baseline.context_score.facts_hit.len();
        sum_base_ctx_leaks += r.baseline.context_score.forbidden_leaks_found.len();
        sum_plana_ctx_hits += r.plan_a.context_score.facts_hit.len();
        sum_plana_ctx_leaks += r.plan_a.context_score.forbidden_leaks_found.len();

        let base_fl = if dry_run {
            format!(
                "{}/{} L:{}",
                r.baseline.context_score.facts_hit.len(),
                r.required_fact_count,
                r.baseline.context_score.forbidden_leaks_found.len()
            )
        } else if let Some(ref score) = r.baseline.answer_score {
            sum_base_live_cases += 1;
            sum_base_live_req += r.required_fact_count;
            sum_base_live_hits += score.facts_hit.len();
            sum_base_live_neg += score.facts_negated.len();
            sum_base_live_leaks += score.forbidden_leaks_found.len();
            if score.facts_negated.is_empty() {
                format!(
                    "{}/{} L:{}",
                    score.facts_hit.len(),
                    r.required_fact_count,
                    score.forbidden_leaks_found.len()
                )
            } else {
                format!(
                    "{}/{} L:{} N:{}",
                    score.facts_hit.len(),
                    r.required_fact_count,
                    score.forbidden_leaks_found.len(),
                    score.facts_negated.len()
                )
            }
        } else {
            "ERR(no-reply)".to_string()
        };

        let plana_fl = if dry_run {
            format!(
                "{}/{} L:{}",
                r.plan_a.context_score.facts_hit.len(),
                r.required_fact_count,
                r.plan_a.context_score.forbidden_leaks_found.len()
            )
        } else if let Some(ref score) = r.plan_a.answer_score {
            sum_plana_live_cases += 1;
            sum_plana_live_req += r.required_fact_count;
            sum_plana_live_hits += score.facts_hit.len();
            sum_plana_live_neg += score.facts_negated.len();
            sum_plana_live_leaks += score.forbidden_leaks_found.len();
            if score.facts_negated.is_empty() {
                format!(
                    "{}/{} L:{}",
                    score.facts_hit.len(),
                    r.required_fact_count,
                    score.forbidden_leaks_found.len()
                )
            } else {
                format!(
                    "{}/{} L:{} N:{}",
                    score.facts_hit.len(),
                    r.required_fact_count,
                    score.forbidden_leaks_found.len(),
                    score.facts_negated.len()
                )
            }
        } else {
            "ERR(no-reply)".to_string()
        };

        let base_ms = r.baseline.writer_latency_ms;
        let plana_ms = r.plan_a.plan_total_ms + r.plan_a.writer_latency_ms;

        sum_base_in += base_in;
        sum_base_tot += base_tot;
        sum_plana_in += plana_in;
        sum_plana_tot += plana_tot;
        sum_cap4096_hits += r.baseline_fair_capped_4096_hits;
        sum_cap4096_trunc += r.baseline_fair_capped_4096_truncated;
        sum_base_ms += base_ms;
        sum_plana_ms += plana_ms;

        let cap4096_col = format!(
            "{}/{}({}t)",
            r.baseline_fair_capped_4096_hits,
            r.baseline_fair_capped_4096_hits + r.baseline_fair_capped_4096_truncated,
            r.baseline_fair_capped_4096_tokens
        );

        println!(
            "{:<42} | {:>9} | {:>15} | {:>9} | {:>15} | {:>6.1}% | {:>15} | {:>14} | {:>14} | {:>8} | {:>8}",
            clip_inline_chars(&r.id, 42),
            base_in,
            base_tot,
            plana_in,
            plana_tot,
            r.writer_prompt_reduction_pct,
            cap4096_col,
            base_fl,
            plana_fl,
            base_ms,
            plana_ms,
        );
    }

    let total_reduction = if sum_base_in > 0 {
        (1.0 - (sum_plana_in as f64 / sum_base_in as f64)) * 100.0
    } else {
        0.0
    };
    let total_base_fl = if dry_run {
        format!("{sum_base_ctx_hits}/{sum_base_ctx_req} L:{sum_base_ctx_leaks}")
    } else {
        format!("{sum_base_live_hits}/{sum_base_live_req} L:{sum_base_live_leaks}")
    };
    let total_plana_fl = if dry_run {
        format!("{sum_plana_ctx_hits}/{sum_base_ctx_req} L:{sum_plana_ctx_leaks}")
    } else {
        format!("{sum_plana_live_hits}/{sum_plana_live_req} L:{sum_plana_live_leaks}")
    };

    println!("{}", "-".repeat(184));
    println!(
        "{:<42} | {:>9} | {:>15} | {:>9} | {:>15} | {:>6.1}% | {:>15} | {:>14} | {:>14} | {:>8} | {:>8}",
        "TOTAL",
        sum_base_in,
        sum_base_tot,
        sum_plana_in,
        sum_plana_tot,
        total_reduction,
        format!(
            "{sum_cap4096_hits}/{}",
            sum_cap4096_hits + sum_cap4096_trunc
        ),
        total_base_fl,
        total_plana_fl,
        sum_base_ms,
        sum_plana_ms,
    );
    if !dry_run {
        println!(
            "LIVE ANSWERED ONLY: Baseline={}/{} cases (facts={}/{}, negated={}, leaks={}) | PlanA={}/{} cases (facts={}/{}, negated={}, leaks={}) | ContextRef: Base={}/{} L:{} PlanA={}/{} L:{}",
            sum_base_live_cases,
            reports.len(),
            sum_base_live_hits,
            sum_base_live_req,
            sum_base_live_neg,
            sum_base_live_leaks,
            sum_plana_live_cases,
            reports.len(),
            sum_plana_live_hits,
            sum_plana_live_req,
            sum_plana_live_neg,
            sum_plana_live_leaks,
            sum_base_ctx_hits,
            sum_base_ctx_req,
            sum_base_ctx_leaks,
            sum_plana_ctx_hits,
            sum_base_ctx_req,
            sum_plana_ctx_leaks,
        );
    }
    println!("{}", "=".repeat(184));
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
        println!("  compile diagnostics: {:?}", r.plan_a.compile.diagnostics);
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
    println!(
        "  ambiguous_quarantined: {:?}",
        t.ambiguous_quarantined_refs
    );
    println!(
        "  rejected_false_positives: {:?}",
        t.rejected_false_positives
    );
    println!("  ppr_promoted_units: {:?}", t.ppr_promoted_units);
    println!("  verbatim_spans_fetched: {:?}", t.verbatim_spans_fetched);
    if !t.diagnostics.is_empty() {
        println!("  planner diagnostics: {:?}", t.diagnostics);
    }

    println!();
    println!(
        "--- Plan A <scene_brief> Preview ({} est tok) ---",
        t.brief_tokens
    );
    println!(
        "{}",
        clip_preview(&r.plan_a.scene_brief, SCENE_BRIEF_PREVIEW_CHARS)
    );

    println!();
    println!(
        "--- Context Overhead Breakdown: Base System+Chat ~{} tok | Baseline WI est tok={} vs Plan A <scene_brief> est tok={} (Pure WI Reduction={:.1}%) ---",
        r.base_prompt_estimated_tokens,
        r.baseline.worldinfo_estimated_tokens,
        t.brief_tokens,
        r.worldinfo_reduction_pct,
    );
    println!(
        "--- Legacy Baseline Summary: cap={} | activated={} (truncated={}, const={}, direct={}, recursive={}) | Baseline WI est tok={} | FairCap4096: survived={} truncated={} (~{} tok, ctx_facts={}/{}) | Full Prompt est={} api_in={} api_out={} | TotalTok(in+out)={} | {} ms ---",
        r.baseline
            .budget_cap_applied
            .map_or_else(|| "uncapped(0)".to_string(), |c| c.to_string()),
        r.baseline.activated_entry_count,
        r.baseline.truncated_entry_count,
        r.baseline.constant_hits,
        r.baseline.keyword_direct_hits,
        r.baseline.keyword_recursive_hits,
        r.baseline.worldinfo_estimated_tokens,
        r.baseline_fair_capped_4096_hits,
        r.baseline_fair_capped_4096_truncated,
        r.baseline_fair_capped_4096_tokens,
        r.baseline_fair_capped_4096_context_facts_hit,
        r.required_fact_count,
        r.baseline.writer_prompt_estimated_tokens,
        r.baseline.writer_prompt_api_tokens,
        r.baseline.writer_completion_api_tokens,
        r.baseline.total_turn_tokens,
        r.baseline.writer_latency_ms,
    );
    if let Some(ref err) = r.baseline.error {
        println!("  [BASELINE ERROR] {}", sanitize_eval_error(err));
    }
    if let Some(ref score) = r.baseline.answer_score {
        println!(
            "  Baseline Answer Score: hits={:?} | missed={:?} | negated={:?} | leaks={:?}",
            score.facts_hit, score.facts_missed, score.facts_negated, score.forbidden_leaks_found
        );
    } else {
        let score_label = if r.baseline.error.is_some() {
            "Baseline Context Score (fallback)"
        } else {
            "Baseline Context Score (dry-run)"
        };
        println!(
            "  {score_label}: hits={:?} | missed={:?} | negated={:?} | leaks={:?}",
            r.baseline.context_score.facts_hit,
            r.baseline.context_score.facts_missed,
            r.baseline.context_score.facts_negated,
            r.baseline.context_score.forbidden_leaks_found
        );
    }
    if let Some(ref answer) = r.baseline.answer {
        println!("[Baseline Verbatim Answer]\n{answer}");
    }

    println!();
    println!(
        "--- Plan A Writer Summary: <scene_brief> est tok={} | Full Prompt est={} api_in={} api_out={} | TotalTok(in+out)={} | Full Reduction={:.1}% (Pure WI={:.1}%) | {} ms ---",
        t.brief_tokens,
        r.plan_a.writer_prompt_estimated_tokens,
        r.plan_a.writer_prompt_api_tokens,
        r.plan_a.writer_completion_api_tokens,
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
            "  Plan A Answer Score: hits={:?} | missed={:?} | negated={:?} | leaks={:?}",
            score.facts_hit, score.facts_missed, score.facts_negated, score.forbidden_leaks_found
        );
    } else {
        println!(
            "  Plan A Context Score (dry-run): hits={:?} | missed={:?} | negated={:?} | leaks={:?}",
            r.plan_a.context_score.facts_hit,
            r.plan_a.context_score.facts_missed,
            r.plan_a.context_score.facts_negated,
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
            let requires_secondary_keys = required_secondary_keys_for_probe(entry);
            let entry_prefix = format!("{book_name}#{}#", entry.uid);
            let book_prefix = format!("{book_name}#");

            // 1. Negative selective check: for selective entries with positive secondary-key
            //    logic (`AndAny`/`AndAll`), first probe WITHOUT any secondary key to verify
            //    World Compiler strictly respects SillyTavern's native selective gate.
            let selective_blocked_without_secondary = if !requires_secondary_keys.is_empty() {
                let neg_probe_input = build_global_sweep_probe_with_secondary(
                    &assets.persona_name,
                    book_name,
                    entry,
                    false,
                );
                let neg_planned = world_compiler_service
                    .plan_world_context(
                        &PlannedWorldContextRequest {
                            scoped_books: scoped_books.clone(),
                            chat_history: vec![],
                            user_input: neg_probe_input,
                            active_anchors: vec![],
                            token_budget,
                            explicit_token_budget: cli.budget,
                            available_context_tokens,
                            use_llm_reconstructor: !cli.no_llm_plan,
                            enable_atomic_closure: true,
                            sync_unit_vectors_inline: false,
                            ..Default::default()
                        },
                        llm_trait_opt,
                    )
                    .await
                    .map_err(|err| {
                        format!(
                            "plan_world_context failed during negative selective check for '{}#{}': {}",
                            book_name,
                            entry.uid,
                            sanitize_eval_error(&err.to_string())
                        )
                    })?;
                let neg_entry_leaked = neg_planned
                    .brief
                    .included_unit_ids
                    .iter()
                    .any(|id| id.starts_with(&entry_prefix))
                    || neg_planned
                        .admitted_entry_keys
                        .contains(&(book_name.clone(), entry.uid));
                Some(!neg_entry_leaked)
            } else {
                None
            };

            // 2. Positive probe: naturally includes required secondary keys (when any) so recall
            //    tests activation once the SillyTavern selective condition is satisfied.
            let probe_user_input =
                build_global_sweep_probe_input(&assets.persona_name, book_name, entry);
            println!(
                "\n>>> [Global Sweep] book='{}' uid=#{} ({}) | sec_keys={:?} | query={}",
                book_name,
                entry.uid,
                clip_inline_chars(entry.comment.trim(), 24),
                requires_secondary_keys,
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
                        explicit_token_budget: cli.budget,
                        available_context_tokens,
                        use_llm_reconstructor: !cli.no_llm_plan,
                        enable_atomic_closure: true,
                        sync_unit_vectors_inline: false,
                        ..Default::default()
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
                "    result: entry_hit={} book_hit={} sel_neg_blocked={:?} | brief={} tok | pin_tc={} | {} ms | units={:?}",
                target_entry_recalled,
                target_book_recalled,
                selective_blocked_without_secondary,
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
                requires_secondary_keys,
                selective_blocked_without_secondary,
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
    let selective_negative_checks_run = probes
        .iter()
        .filter(|p| p.selective_blocked_without_secondary.is_some())
        .count();
    let selective_negative_checks_blocked = probes
        .iter()
        .filter(|p| p.selective_blocked_without_secondary == Some(true))
        .count();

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
        selective_negative_checks_run,
        selective_negative_checks_blocked,
        compile: compiled.metrics.clone(),
        probes,
    })
}

fn print_global_sweep_summary(sweep: &GlobalSweepReport) {
    println!();
    println!("{}", "=".repeat(156));
    println!(
        "GLOBAL WORLDBOOK RANDOM-ENTRY RECALL SWEEP (seed={} | mounted={} books / {} enabled entries | swept={} global books / {} probes | selective_neg_blocked={}/{})",
        sweep.sample_seed,
        sweep.total_mounted_books,
        sweep.total_mounted_enabled_entries,
        sweep.global_books_swept,
        sweep.probes_run,
        sweep.selective_negative_checks_blocked,
        sweep.selective_negative_checks_run,
    );
    println!("{}", "=".repeat(156));
    println!(
        "{:<30} | {:>5} | {:<18} | {:>8} | {:>7} | {:>8} | {:>8} | {:>5} | {:>7} | Probe Preview",
        "Global Book",
        "UID",
        "Comment",
        "EntryHit",
        "BookHit",
        "SelGate",
        "BriefTok",
        "PinTC",
        "Plan ms",
    );
    println!("{}", "-".repeat(156));

    let mut sum_brief_tok = 0usize;
    let mut sum_plan_ms = 0u64;
    for probe in &sweep.probes {
        sum_brief_tok += probe.brief_tokens;
        sum_plan_ms += probe.plan_ms;
        let sel_label = match probe.selective_blocked_without_secondary {
            Some(true) => "BLK:OK",
            Some(false) => "BLK:LEAK",
            None => "-",
        };
        println!(
            "{:<30} | {:>5} | {:<18} | {:>8} | {:>7} | {:>8} | {:>8} | {:>5} | {:>7} | {}",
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
            if probe.target_entry_recalled {
                "YES"
            } else {
                "NO"
            },
            if probe.target_book_recalled {
                "YES"
            } else {
                "NO"
            },
            sel_label,
            probe.brief_tokens,
            probe.turn_contracts_pinned,
            probe.plan_ms,
            clip_inline_chars(&probe.probe_user_input, 40),
        );
    }

    let avg_brief_tok = sum_brief_tok.checked_div(sweep.probes_run).unwrap_or(0);
    let avg_plan_ms = sum_plan_ms
        .checked_div(sweep.probes_run as u64)
        .unwrap_or(0);
    println!("{}", "-".repeat(156));
    println!(
        "{:<30} | {:>5} | {:<18} | {:>8} | {:>7} | {:>8} | {:>8} | {:>5} | {:>7} | Entry={:.1}% Book={:.1}%",
        "TOTAL / RECALL",
        sweep.probes_run,
        format!("{} books", sweep.global_books_swept),
        format!("{}/{}", sweep.target_entry_recall_hits, sweep.probes_run),
        format!("{}/{}", sweep.target_book_recall_hits, sweep.probes_run),
        format!(
            "{}/{}",
            sweep.selective_negative_checks_blocked, sweep.selective_negative_checks_run
        ),
        format!("avg {avg_brief_tok}"),
        "-",
        format!("avg {avg_plan_ms}"),
        sweep.target_entry_recall_pct,
        sweep.target_book_recall_pct,
    );
    println!("{}", "=".repeat(156));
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
        println!(
            "MULTI-TURN SESSION [{}] — {}",
            session.session_id, session.title
        );
        println!("{}", "#".repeat(108));

        let mut session_history = Vec::<(String, String)>::new();
        let mut turn_reports = Vec::<MultiTurnTurnReport>::with_capacity(session.turns.len());

        let mut live_answered_turns = 0usize;
        let mut fallback_turns = 0usize;
        let mut live_answer_facts_hit = 0usize;
        let mut live_answer_facts_total = 0usize;
        let mut live_answer_facts_negated = 0usize;
        let mut live_answer_leaks_total = 0usize;
        let mut context_expected_books_total = 0usize;
        let mut context_expected_books_hit = 0usize;
        let mut context_forbidden_books_leaked = 0usize;
        let mut context_facts_total = 0usize;
        let mut context_facts_hit = 0usize;
        let mut context_leaks_total = 0usize;
        let mut session_total_turn_tokens = 0usize;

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
                        explicit_token_budget: cli.budget,
                        available_context_tokens,
                        use_llm_reconstructor: !cli.no_llm_plan,
                        enable_atomic_closure: true,
                        sync_unit_vectors_inline: false,
                        ..Default::default()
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
                format!(
                    "{}\n\n{}",
                    workspace.system_prompt_base, expanded_scene_brief
                )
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

            let total_turn_tokens = compute_total_turn_tokens(
                planned.trace.reconstructor_prompt_tokens,
                planned.trace.reconstructor_completion_tokens,
                writer_prompt_api_tokens,
                writer_completion_api_tokens,
                writer_prompt_estimated_tokens,
            );
            session_total_turn_tokens += total_turn_tokens;

            // Pure retrieval metrics (always counted across all turns).
            context_expected_books_total += turn.expected_book_prefixes.len();
            context_expected_books_hit += expected_books_hit.len();
            context_forbidden_books_leaked += forbidden_books_leaked.len();
            context_facts_total += turn.required_facts.len();
            context_facts_hit += context_score.facts_hit.len();
            context_leaks_total += context_score.forbidden_leaks_found.len();

            // Strict separation: count live answer accuracy ONLY when `used_fallback_reply == false`!
            if !used_fallback_reply && let Some(ref live_score) = answer_score {
                live_answered_turns += 1;
                live_answer_facts_total += turn.required_facts.len();
                live_answer_facts_hit += live_score.facts_hit.len();
                live_answer_facts_negated += live_score.facts_negated.len();
                live_answer_leaks_total += live_score.forbidden_leaks_found.len();
            } else {
                fallback_turns += 1;
            }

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
            total_turns: turn_reports.len(),
            live_answered_turns,
            fallback_turns,
            live_answer_facts_hit,
            live_answer_facts_total,
            live_answer_facts_negated,
            live_answer_leaks_total,
            context_expected_books_hit,
            context_expected_books_total,
            context_forbidden_books_leaked,
            context_facts_hit,
            context_facts_total,
            context_leaks_total,
            total_turn_tokens: session_total_turn_tokens,
            turns: turn_reports,
        });
    }

    Ok(session_reports)
}

fn print_multi_turn_turn_details(t: &MultiTurnTurnReport) {
    println!(
        "  [Plan] {} ms | brief={}/{} tok | pin_tc={} | recon_tok={}+{} | TotalTok(in+out)={} | included_units={:?}",
        t.plan_total_ms,
        t.brief_tokens,
        t.effective_token_ceiling,
        t.turn_contracts_pinned,
        t.reconstructor_prompt_tokens,
        t.reconstructor_completion_tokens,
        t.total_turn_tokens,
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
    if !t.used_fallback_reply
        && let Some(ref score) = t.answer_score
    {
        println!(
            "  [Writer Live] api_tok={}+{} (TotalTok={}) | {} ms | hits={:?} missed={:?} negated={:?} leaks={:?}",
            t.writer_prompt_api_tokens,
            t.writer_completion_api_tokens,
            t.total_turn_tokens,
            t.writer_latency_ms,
            score.facts_hit,
            score.facts_missed,
            score.facts_negated,
            score.forbidden_leaks_found,
        );
    } else {
        println!(
            "  [Context Score ({})] est_tok={} (TotalTok={}) | hits={:?} missed={:?} negated={:?} leaks={:?}",
            if t.error.is_some() {
                "fallback-after-error"
            } else {
                "dry-run"
            },
            t.writer_prompt_estimated_tokens,
            t.total_turn_tokens,
            t.context_score.facts_hit,
            t.context_score.facts_missed,
            t.context_score.facts_negated,
            t.context_score.forbidden_leaks_found,
        );
    }
    if let Some(ref answer) = t.answer {
        println!("  [Writer Verbatim Answer]\n{}", clip_preview(answer, 1200));
    }
}

fn print_multi_turn_summary(sessions: &[MultiTurnSessionReport], dry_run: bool) {
    let agg = MultiTurnAggregateSummary::from_sessions(sessions);
    println!();
    println!("{}", "=".repeat(176));
    println!(
        "STATEFUL MULTI-TURN REAL-TAVERN SUMMARY ({} sessions, {} turns | live_answered={}/{} fallback={} | mode={})",
        sessions.len(),
        agg.total_turns,
        agg.live_answered_turns,
        agg.total_turns,
        agg.fallback_turns,
        if dry_run {
            "DRY-RUN (Live F/L=N/A; pure retrieval + context metrics only)"
        } else {
            "LIVE (Live F/L counts ONLY used_fallback_reply==false turns; fallback turns NEVER conflated into live accuracy)"
        }
    );
    println!("{}", "=".repeat(176));
    println!(
        "{:<40} | {:>4} | {:>8} | {:>15} | {:>5} | {:>7} | {:>7} | {:>8} | {:>9} | {:>14} | {:>8}",
        "Session / Turn",
        "Hist",
        "BriefTok",
        "TotalTok(in+out)",
        "PinTC",
        "Plan ms",
        "Writ ms",
        "ExpBooks",
        "ForbBooks",
        "Live F/L",
        "Fallback",
    );
    println!("{}", "-".repeat(176));

    let mut sum_plan_ms = 0u64;
    let mut sum_writer_ms = 0u64;

    for session in sessions {
        for t in &session.turns {
            let exp_total = t.expected_book_prefixes.len();
            let live_fl = if !t.used_fallback_reply
                && let Some(ref score) = t.answer_score
            {
                let req_total = score.facts_hit.len() + score.facts_missed.len();
                if score.facts_negated.is_empty() {
                    format!(
                        "{}/{req_total} L:{}",
                        score.facts_hit.len(),
                        score.forbidden_leaks_found.len()
                    )
                } else {
                    format!(
                        "{}/{req_total} L:{} N:{}",
                        score.facts_hit.len(),
                        score.forbidden_leaks_found.len(),
                        score.facts_negated.len()
                    )
                }
            } else if dry_run {
                "DRY-RUN".to_string()
            } else {
                "FALLBACK(err)".to_string()
            };

            sum_plan_ms += t.plan_total_ms;
            sum_writer_ms += t.writer_latency_ms;

            println!(
                "{:<40} | {:>4} | {:>8} | {:>15} | {:>5} | {:>7} | {:>7} | {:>8} | {:>9} | {:>14} | {:>8}",
                clip_inline_chars(&format!("{}: {}", session.session_id, t.turn_id), 40),
                t.history_messages_in,
                t.brief_tokens,
                t.total_turn_tokens,
                t.turn_contracts_pinned,
                t.plan_total_ms,
                t.writer_latency_ms,
                format!("{}/{exp_total}", t.expected_books_hit.len()),
                t.forbidden_books_leaked.len(),
                live_fl,
                if t.used_fallback_reply { "yes" } else { "no" },
            );
        }
    }

    println!("{}", "-".repeat(176));
    println!(
        "{:<40} | {:>4} | {:>8} | {:>15} | {:>5} | {:>7} | {:>7} | {:>8} | {:>9} | {:>14} | {:>8}",
        "TOTAL (SEPARATED)",
        "-",
        "-",
        agg.total_turn_tokens,
        "-",
        sum_plan_ms,
        sum_writer_ms,
        format!(
            "{}/{}",
            agg.context_expected_books_hit, agg.context_expected_books_total
        ),
        agg.context_forbidden_books_leaked,
        format!(
            "{}/{} L:{}",
            agg.live_answer_facts_hit, agg.live_answer_facts_total, agg.live_answer_leaks_total
        ),
        agg.fallback_turns,
    );
    println!(
        "  [Live Answered ONLY]  live_answered_turns={}/{} (fallback_turns={}) | live_answer_facts={}/{} (negated={}) | live_answer_leaks={}",
        agg.live_answered_turns,
        agg.total_turns,
        agg.fallback_turns,
        agg.live_answer_facts_hit,
        agg.live_answer_facts_total,
        agg.live_answer_facts_negated,
        agg.live_answer_leaks_total,
    );
    println!(
        "  [Pure Retrieval]      context_expected_books={}/{} | context_forbidden_books_leaked={} | context_facts_ref={}/{} (leaks={}) | TotalTok(in+out)={}",
        agg.context_expected_books_hit,
        agg.context_expected_books_total,
        agg.context_forbidden_books_leaked,
        agg.context_facts_hit,
        agg.context_facts_total,
        agg.context_leaks_total,
        agg.total_turn_tokens,
    );
    println!("{}", "=".repeat(176));
}

const REDACTED_SK_SENTINEL: &str = "TT_REDACTED_SK";

/// Pre-redacts `sk-<token>` secrets including extended token characters (`.`, `/`, `=`)
/// before delegating to `sanitize_text_for_log`, using a bracketless sentinel so `Bearer`
/// redaction does not leave trailing `]` artifacts.
fn redact_extended_sk_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < input.len() {
        let prev_char = out.chars().next_back();
        let at_word_start =
            prev_char.is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')));

        if at_word_start
            && input[i..].len() >= 3
            && input[i..].is_char_boundary(3)
            && input[i..i + 3].eq_ignore_ascii_case("sk-")
        {
            let body_start = i + 3;
            let mut body_end = body_start;
            for (rel_idx, ch) in input[body_start..].char_indices() {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '.' | '/' | '=') {
                    body_end = body_start + rel_idx + ch.len_utf8();
                } else {
                    break;
                }
            }
            while body_end > body_start && input.as_bytes()[body_end - 1] == b'.' {
                body_end -= 1;
            }
            if body_end - body_start >= 3 {
                out.push_str(REDACTED_SK_SENTINEL);
                i = body_end;
                continue;
            }
        }

        let ch = input[i..].chars().next().expect("non-empty slice");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

pub(crate) fn sanitize_eval_error(raw: &str) -> String {
    // Strip raw multiline upstream bodies by keeping only the first non-empty line,
    // then delegate secret redaction (`Bearer`, `sk-`/`key-`, `api_key=`, `token=`,
    // `://user:pass@`), whitespace collapsing, and UTF-8 capping to `sanitize_text_for_log`.
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let pre_redacted = redact_extended_sk_tokens(first_line);
    sanitize_text_for_log(&pre_redacted).replace(REDACTED_SK_SENTINEL, "[REDACTED_KEY]")
}

fn scrub_remote_embed_error(raw: &str, api_key: &str) -> String {
    const EXACT_KEY_SENTINEL: &str = "TT_REDACTED_SECRET";
    let with_key_scrubbed = if !api_key.is_empty() {
        raw.replace(api_key, EXACT_KEY_SENTINEL)
    } else {
        raw.to_string()
    };
    sanitize_eval_error(&with_key_scrubbed).replace(EXACT_KEY_SENTINEL, "[REDACTED]")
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

fn resolve_path_with_canonical_ancestor(
    path: &Path,
    require_dir_ancestor: bool,
) -> Result<PathBuf, String> {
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
                        format!("Failed to inspect ancestor '{}': {err}", resolved.display())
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
                return Err(format!("Failed to inspect path '{}': {err}", cur.display()));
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

struct EvalNoopModelDownloadPublisher;

impl LocalModelDownloadEventPublisher for EvalNoopModelDownloadPublisher {
    fn publish_local_model_download(&self, _event: LocalModelDownloadEvent) {}
}

struct EvalNoopRemoteEmbeddingRepo;

#[async_trait]
impl RemoteEmbeddingRepository for EvalNoopRemoteEmbeddingRepo {
    async fn embed(
        &self,
        request: RemoteEmbeddingRequest,
    ) -> Result<RemoteEmbeddingBatch, DomainError> {
        Ok(RemoteEmbeddingBatch {
            embeddings: vec![vec![1.0_f32; 4]; request.texts.len()],
            reported_model: Some("noop".to_string()),
        })
    }

    async fn list_models(
        &self,
        _catalog: RemoteEmbeddingCatalog,
    ) -> Result<Vec<Value>, DomainError> {
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordedLocalEmbedCall {
    model: LocalEmbeddingModel,
    is_query: bool,
    text_count: usize,
}

/// Deterministic offline local embedding repository combining orthogonal domain concept
/// channels with FNV-1a signed hashed CJK unigram/bigram + lowercased ASCII lexical features.
///
/// Each `LocalEmbeddingModel` uses a distinct dimensionality and feature salt so Harrier vs
/// Qwen vs Bekko scopes are genuinely isolated in both Redb metadata and vector space, while
/// indirect semantic queries produce high cosine similarity even with ZERO lexical overlap.
struct SemanticFeatureLocalEmbeddingRepo;

impl SemanticFeatureLocalEmbeddingRepo {
    const CONCEPT_CHANNELS: usize = 32;

    const CONCEPT_CLUSTERS: &'static [(usize, f32, &'static [&'static str])] = &[
        // Check 9a: unsectioned tail fact (zero character overlap between query & tail)
        (
            0,
            6.0,
            &[
                "星尘祭坛",
                "隐藏铭文",
                "银色符文",
                "石台底盘",
                "银色古符",
                "逆转沙漏",
            ],
        ),
        // Check 9b: sectioned tail fact (zero character overlap between query & tail)
        (
            1,
            6.0,
            &["深渊书库", "隐门密语", "青铜秘匣", "低声诵咏", "霜月照临"],
        ),
        // Check 10: 32 prob=0 distractors + rank-33 valid entry
        (2, 5.5, &["翡翠星门", "校准密钥", "翠玉门扉", "调谐凭证"]),
        // Check 11: unified LocalEmbeddingModel::HarrierOss270M indirect query
        (
            3,
            6.0,
            &["极光灯塔", "禁航信号", "海岬白塔", "双色航灯", "绕行暗礁"],
        ),
        // Indirect blood-awakens-pact cluster (does not match raw Check 12 user input so multi-hop stays real)
        (4, 5.0, &["血液唤醒古老契约", "滴血触发月蚀仪式"]),
        // General eval corpus semantic clusters
        (5, 3.5, &["热可可", "暖饮", "下午茶", "打盹", "听雨"]),
        (
            6,
            4.0,
            &["霜月夜宴", "暗袋怀表", "怀表编号", "表盖刻字", "束腰礼服"],
        ),
        (
            7,
            4.0,
            &["锤子菜", "银白披肩长发", "赤红挑染", "婆山镇", "二踢脚"],
        ),
        (8, 4.0, &["兔女郎", "睡意满满忙碌day", "藏青色", "透明球形"]),
        (9, 3.5, &["液态白银", "银毒", "发条机械", "白银城"]),
    ];

    fn model_dim(model: LocalEmbeddingModel) -> usize {
        match model {
            LocalEmbeddingModel::Qwen3Embedding06B => 256,
            LocalEmbeddingModel::HarrierOss270M => 192,
            LocalEmbeddingModel::BekkoA8M => 128,
        }
    }

    fn model_salt(model: LocalEmbeddingModel) -> u64 {
        match model {
            LocalEmbeddingModel::Qwen3Embedding06B => 0x9E37_79B9_7F4A_7C15,
            LocalEmbeddingModel::HarrierOss270M => 0xBF58_476D_1CE4_E5B9,
            LocalEmbeddingModel::BekkoA8M => 0x94D0_49BB_1331_11EB,
        }
    }

    fn is_cjk(ch: char) -> bool {
        matches!(
            ch as u32,
            0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xF900..=0xFAFF
                | 0x20000..=0x2A6DF
                | 0x3040..=0x30FF
                | 0xAC00..=0xD7AF
        )
    }

    fn fnv1a_salted(bytes: &[u8], salt: u64) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325_u64 ^ salt;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    fn add_hashed_feature(vec: &mut [f32], salt: u64, feature: &str, weight: f32) {
        let lexical_len = vec.len().saturating_sub(Self::CONCEPT_CHANNELS);
        if lexical_len == 0 || feature.is_empty() {
            return;
        }
        let hash = Self::fnv1a_salted(feature.as_bytes(), salt);
        let bucket = Self::CONCEPT_CHANNELS + (hash as usize % lexical_len);
        let sign = if (hash >> 63) == 0 { 1.0_f32 } else { -1.0_f32 };
        vec[bucket] += sign * weight;
    }

    fn embed_text(model: LocalEmbeddingModel, text: &str) -> Vec<f32> {
        let dim = Self::model_dim(model);
        let salt = Self::model_salt(model);
        let mut vec = vec![0.0_f32; dim];
        let lower = text.to_lowercase();

        for &(channel, weight, phrases) in Self::CONCEPT_CLUSTERS {
            if channel < Self::CONCEPT_CHANNELS
                && phrases.iter().any(|phrase| lower.contains(phrase))
            {
                vec[channel] += weight;
            }
        }

        let mut prev_cjk: Option<char> = None;
        let mut ascii_buf = String::new();
        let mut char_buf = [0u8; 4];
        let mut bigram_buf = String::with_capacity(8);

        for ch in lower.chars() {
            if Self::is_cjk(ch) {
                if !ascii_buf.is_empty() {
                    if ascii_buf.len() >= 2 {
                        Self::add_hashed_feature(&mut vec, salt, &ascii_buf, 1.0);
                    }
                    ascii_buf.clear();
                }
                let uni = ch.encode_utf8(&mut char_buf);
                Self::add_hashed_feature(&mut vec, salt, uni, 0.25);
                if let Some(prev) = prev_cjk {
                    bigram_buf.clear();
                    bigram_buf.push(prev);
                    bigram_buf.push(ch);
                    Self::add_hashed_feature(&mut vec, salt, &bigram_buf, 1.0);
                }
                prev_cjk = Some(ch);
            } else if ch.is_ascii_alphanumeric() {
                prev_cjk = None;
                ascii_buf.push(ch);
            } else {
                prev_cjk = None;
                if !ascii_buf.is_empty() {
                    if ascii_buf.len() >= 2 {
                        Self::add_hashed_feature(&mut vec, salt, &ascii_buf, 1.0);
                    }
                    ascii_buf.clear();
                }
            }
        }
        if ascii_buf.len() >= 2 {
            Self::add_hashed_feature(&mut vec, salt, &ascii_buf, 1.0);
        }

        // Normalize concept channels (`0..CONCEPT_CHANNELS`) and lexical channels
        // (`CONCEPT_CHANNELS..dim`) independently so long 2,400-char tail units do NOT dilute
        // semantic concept similarity below `VECTOR_RECALL_STRONG_SCORE` (0.55), while exact
        // lexical matches still strictly outrank indirect semantic-only matches (~0.95 vs ~0.74).
        let concept_end = Self::CONCEPT_CHANNELS.min(dim);
        let concept_norm = vec[..concept_end].iter().map(|v| v * v).sum::<f32>().sqrt();
        let lexical_norm = vec[concept_end..].iter().map(|v| v * v).sum::<f32>().sqrt();

        if concept_norm > 1e-8 && lexical_norm > 1e-8 {
            const CONCEPT_BLEND: f32 = 0.86;
            const LEXICAL_BLEND: f32 = 0.51;
            for v in &mut vec[..concept_end] {
                *v = (*v / concept_norm) * CONCEPT_BLEND;
            }
            for v in &mut vec[concept_end..] {
                *v = (*v / lexical_norm) * LEXICAL_BLEND;
            }
        } else if concept_norm > 1e-8 {
            for v in &mut vec[..concept_end] {
                *v /= concept_norm;
            }
        } else if lexical_norm > 1e-8 {
            for v in &mut vec[concept_end..] {
                *v /= lexical_norm;
            }
        } else {
            vec[dim - 1] = 1.0;
        }

        let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 1e-8 && norm.is_finite() {
            for v in &mut vec {
                *v /= norm;
            }
        }
        vec
    }
}

#[async_trait]
impl LocalEmbeddingRepository for SemanticFeatureLocalEmbeddingRepo {
    async fn embed(&self, request: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        Ok(request
            .texts
            .iter()
            .map(|text| Self::embed_text(request.model, text))
            .collect())
    }
}

struct RecordingLocalEmbeddingRepo {
    inner: Arc<dyn LocalEmbeddingRepository>,
    calls: StdMutex<Vec<RecordedLocalEmbedCall>>,
}

impl RecordingLocalEmbeddingRepo {
    fn new(inner: Arc<dyn LocalEmbeddingRepository>) -> Self {
        Self {
            inner,
            calls: StdMutex::new(Vec::new()),
        }
    }

    fn clear_calls(&self) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn recorded_calls(&self) -> Vec<RecordedLocalEmbedCall> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait]
impl LocalEmbeddingRepository for RecordingLocalEmbeddingRepo {
    async fn embed(&self, request: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(RecordedLocalEmbedCall {
                model: request.model,
                is_query: request.is_query,
                text_count: request.texts.len(),
            });
        self.inner.embed(request).await
    }
}

fn l2_normalize_embedding(mut vec: Vec<f32>) -> Result<Vec<f32>, DomainError> {
    if vec.is_empty() {
        return Err(DomainError::InternalError(
            "Remote OpenAI embedding returned an empty vector".to_string(),
        ));
    }
    let mut sum_sq = 0.0_f64;
    for &v in &vec {
        if !v.is_finite() {
            return Err(DomainError::InternalError(
                "Remote OpenAI embedding returned a non-finite component".to_string(),
            ));
        }
        let d = f64::from(v);
        sum_sq += d * d;
    }
    let norm = sum_sq.sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return Err(DomainError::InternalError(
            "Remote OpenAI embedding returned a zero-norm vector".to_string(),
        ));
    }
    for v in &mut vec {
        *v = (f64::from(*v) / norm) as f32;
    }
    Ok(vec)
}

/// Bridges an OpenAI-compatible remote embedding API (e.g. `Qwen3-Embedding-8B`) into
/// `LocalEmbeddingRepository` by reusing `tt_adapter_media_http::HttpEmbeddingRepository`.
///
/// The API key is NEVER printed, logged, or serialized (custom `Debug` redacts it).
struct RemoteOpenAiLocalEmbeddingBridge {
    repo: HttpEmbeddingRepository,
    base_url: String,
    model: String,
    api_key: String,
}

impl std::fmt::Debug for RemoteOpenAiLocalEmbeddingBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteOpenAiLocalEmbeddingBridge")
            .field("base_url", &sanitize_url_for_log(&self.base_url))
            .field("model", &self.model)
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

impl RemoteOpenAiLocalEmbeddingBridge {
    fn new(base_url: String, model: String, api_key: String) -> Result<Self, String> {
        let base_url = validate_remote_embed_base_url(&base_url)?;
        let model = model.trim().to_string();
        if model.is_empty() {
            return Err("--remote-embed-model cannot be empty".to_string());
        }
        let http_clients = Arc::new(HttpClientPool::new(
            "TauriTavern-WorldCompilerEval-RemoteEmbed/1.0",
        ));
        // The CLI's explicit --remote-embed-url scopes only this ephemeral evaluation pool.
        let endpoint = url::Url::parse(&base_url).map_err(|e| e.to_string())?;
        http_clients.allow_user_endpoints(&[endpoint.origin().ascii_serialization()]);
        Ok(Self {
            repo: HttpEmbeddingRepository::new(http_clients),
            base_url,
            model,
            api_key,
        })
    }

    fn scrub_secret_from_error(&self, err: &DomainError) -> DomainError {
        let safe_url = sanitize_url_for_log(&self.base_url);
        let scrubbed = scrub_remote_embed_error(&err.to_string(), &self.api_key);
        DomainError::InternalError(format!("remote embed ({safe_url}): {scrubbed}"))
    }
}

#[async_trait]
impl LocalEmbeddingRepository for RemoteOpenAiLocalEmbeddingBridge {
    async fn embed(&self, request: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        if request.texts.is_empty() {
            return Ok(Vec::new());
        }
        let expected_count = request.texts.len();
        let mut normalized = Vec::with_capacity(expected_count);

        for chunk in request.texts.chunks(REMOTE_EMBED_BATCH_SIZE) {
            let batch = self
                .repo
                .embed(RemoteEmbeddingRequest {
                    protocol: RemoteEmbeddingProtocol::OpenAi {
                        provider: "custom".to_string(),
                        user_configured_endpoint: true,
                        base_url: self.base_url.clone(),
                        api_key: self.api_key.clone(),
                        model: self.model.clone(),
                        omit_model: false,
                        headers: HashMap::new(),
                    },
                    texts: chunk.to_vec(),
                    is_query: request.is_query,
                })
                .await
                .map_err(|err| self.scrub_secret_from_error(&err))?;
            if batch.embeddings.len() != chunk.len() {
                return Err(DomainError::InternalError(format!(
                    "Remote OpenAI embedding ({}) chunk count mismatch: got {} vectors for {} inputs",
                    sanitize_url_for_log(&self.base_url),
                    batch.embeddings.len(),
                    chunk.len()
                )));
            }
            for vec in batch.embeddings {
                normalized.push(l2_normalize_embedding(vec)?);
            }
        }

        if normalized.len() != expected_count {
            return Err(DomainError::InternalError(format!(
                "Remote OpenAI embedding ({}) total count mismatch: got {} vectors for {expected_count} inputs",
                sanitize_url_for_log(&self.base_url),
                normalized.len()
            )));
        }
        Ok(normalized)
    }
}

type EvalVectorStack = (
    Arc<dyn VectorRepository>,
    Arc<EmbeddingService>,
    Arc<RecordingLocalEmbeddingRepo>,
);

fn eval_embedding_mode_label(
    real_local_embeddings: bool,
    remote_embed: Option<&RemoteOpenAiEmbedConfig>,
) -> String {
    if let Some(cfg) = remote_embed {
        format!("remote_openai_embedder({})", cfg.model)
    } else if real_local_embeddings {
        "real_candle_local_embedder".to_string()
    } else {
        "simulated_keyword_embedder".to_string()
    }
}

#[async_trait]
impl RemoteEmbeddingRepository for RemoteOpenAiLocalEmbeddingBridge {
    async fn embed(
        &self,
        request: RemoteEmbeddingRequest,
    ) -> Result<RemoteEmbeddingBatch, DomainError> {
        let embeddings = LocalEmbeddingRepository::embed(
            self,
            LocalEmbeddingRequest {
                model: LocalEmbeddingModel::default(),
                texts: request.texts,
                is_query: request.is_query,
            },
        )
        .await?;
        Ok(RemoteEmbeddingBatch {
            embeddings,
            reported_model: Some(self.model.clone()),
        })
    }

    async fn list_models(
        &self,
        _catalog: RemoteEmbeddingCatalog,
    ) -> Result<Vec<serde_json::Value>, DomainError> {
        Ok(Vec::new())
    }
}

/// Unified remote OpenAI-compatible embedding route used across all eval harnesses so
/// `--real-arknights-tavern`, `--multihop-live`, `--airp-multiturn`, and explicit
/// `--remote-embed-url` runs all share the EXACT production `VectorSource::OpenAi` profile
/// (`world-compiler:openai\nmodel=...\nendpoint=...`) and `QueryEmbeddingCache`.
#[derive(Clone)]
pub(crate) struct EvalRemoteEmbeddingRoute {
    remote_repo: Arc<dyn RemoteEmbeddingRepository>,
    local_fallback_repo: Arc<dyn LocalEmbeddingRepository>,
    pub(crate) api: WorldCompilerApi,
    pub(crate) label: String,
}

/// Normalizes a CLI `--remote-embed-url` + `--remote-embed-model` into the EXACT production
/// `WorldCompilerApi` shape BEFORE constructing any HTTP bridge, ensuring the actual HTTP
/// endpoint (`{api.base_url}/embeddings`) and the vector scope profile (`endpoint={api.base_url}`)
/// are always derived from the single normalized base URL.
fn normalize_eval_remote_embed_api(
    raw_base_url: &str,
    model: &str,
) -> Result<WorldCompilerApi, String> {
    let validated = validate_remote_embed_base_url(raw_base_url)?;
    let stripped = validated
        .strip_suffix("/embeddings")
        .unwrap_or(&validated)
        .trim_end_matches('/')
        .to_string();
    let mut api = WorldCompilerApi {
        base_url: stripped,
        model: model.trim().to_string(),
        secret_id: "eval-remote-embed".to_string(),
        embedding_model: Some(model.trim().to_string()),
    };
    api.normalize()
        .map_err(|err| format!("Invalid --remote-embed-url for production profile: {err}"))?;
    Ok(api)
}

impl EvalRemoteEmbeddingRoute {
    fn from_world_compiler_api(api: &WorldCompilerApi, api_key: String) -> Result<Self, String> {
        let mut normalized = api.clone();
        normalized
            .normalize()
            .map_err(|err| format!("Invalid remote world_compiler.api: {err}"))?;
        let embed_model = normalized
            .embedding_model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .ok_or_else(|| "world_compiler.api.embedding_model is missing".to_string())?;
        let bridge = Arc::new(RemoteOpenAiLocalEmbeddingBridge::new(
            normalized.base_url.clone(),
            embed_model.clone(),
            api_key,
        )?);
        let label = format!(
            "remote_openai:{embed_model}@{}",
            sanitize_url_for_log(&normalized.base_url)
        );
        Ok(Self {
            remote_repo: bridge.clone(),
            local_fallback_repo: bridge,
            api: normalized,
            label,
        })
    }

    fn from_embed_config_with_env<F>(
        cfg: &RemoteOpenAiEmbedConfig,
        env_lookup: F,
    ) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        // Normalize URL into production `WorldCompilerApi` FIRST so both the HTTP bridge and
        // the `world-compiler:openai` vector profile share the exact same canonical base_url.
        let api = normalize_eval_remote_embed_api(&cfg.base_url, &cfg.model)?;
        let api_key = env_lookup(REMOTE_EMBED_API_KEY_ENV)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                format!(
                    "Remote OpenAI embedding bridge requires environment variable {REMOTE_EMBED_API_KEY_ENV} to be set"
                )
            })?;
        let bridge = Arc::new(RemoteOpenAiLocalEmbeddingBridge::new(
            api.base_url.clone(),
            cfg.model.clone(),
            api_key,
        )?);
        let label = format!(
            "remote_openai:{}@{}",
            cfg.model,
            sanitize_url_for_log(&api.base_url)
        );
        Ok(Self {
            remote_repo: bridge.clone(),
            local_fallback_repo: bridge,
            api,
            label,
        })
    }

    fn from_embed_config(cfg: &RemoteOpenAiEmbedConfig) -> Result<Self, String> {
        Self::from_embed_config_with_env(cfg, |name| env::var(name).ok())
    }

    #[cfg(test)]
    fn from_mock(
        remote_repo: Arc<dyn RemoteEmbeddingRepository>,
        mut api: WorldCompilerApi,
        label: impl Into<String>,
    ) -> Result<Self, String> {
        api.normalize()
            .map_err(|err| format!("Invalid mock WorldCompilerApi: {err}"))?;
        Ok(Self {
            remote_repo,
            local_fallback_repo: Arc::new(SemanticFeatureLocalEmbeddingRepo),
            api,
            label: label.into(),
        })
    }
}

/// In-memory secret wrapper supplying a non-secret placeholder token ONLY for the eval route's
/// `(secret_slot, secret_id)` so `EmbeddingService::embed_for_compiler` routes cleanly to
/// `EvalRemoteEmbeddingRoute::remote_repo` without ever writing real API keys to temp SQLite.
struct EvalRemoteRouteSecretRepo {
    expected_slot: String,
    expected_secret_id: String,
    inner: Arc<dyn SecretRepository>,
}

#[async_trait]
impl SecretRepository for EvalRemoteRouteSecretRepo {
    async fn save(&self, secrets: &tt_domain::models::secret::Secrets) -> Result<(), DomainError> {
        self.inner.save(secrets).await
    }

    async fn load(&self) -> Result<tt_domain::models::secret::Secrets, DomainError> {
        self.inner.load().await
    }

    async fn write_secret(
        &self,
        key: &str,
        value: &str,
        label: &str,
    ) -> Result<String, DomainError> {
        self.inner.write_secret(key, value, label).await
    }

    async fn read_secret(
        &self,
        key: &str,
        secret_id: Option<&str>,
    ) -> Result<Option<String>, DomainError> {
        if key == self.expected_slot && secret_id == Some(self.expected_secret_id.as_str()) {
            return Ok(Some("eval-bridge-delegated".to_string()));
        }
        self.inner.read_secret(key, secret_id).await
    }

    async fn delete_secret(&self, key: &str, secret_id: Option<&str>) -> Result<(), DomainError> {
        self.inner.delete_secret(key, secret_id).await
    }

    async fn rotate_secret(&self, key: &str, id: &str) -> Result<(), DomainError> {
        self.inner.rotate_secret(key, id).await
    }

    async fn rename_secret(&self, key: &str, id: &str, label: &str) -> Result<(), DomainError> {
        self.inner.rename_secret(key, id, label).await
    }
}

fn build_eval_vector_stack_with_store_and_remote_route(
    vector_store: Arc<RedbVectorStore>,
    secret_repo: Arc<dyn SecretRepository>,
    route: &EvalRemoteEmbeddingRoute,
) -> Result<EvalVectorStack, String> {
    let wrapped_secrets: Arc<dyn SecretRepository> = Arc::new(EvalRemoteRouteSecretRepo {
        expected_slot: route.api.secret_slot(),
        expected_secret_id: route.api.secret_id.clone(),
        inner: secret_repo,
    });
    build_eval_vector_stack_with_store_and_embedders(
        vector_store,
        wrapped_secrets,
        Arc::clone(&route.local_fallback_repo),
        Arc::clone(&route.remote_repo),
    )
}

fn build_eval_vector_stack_with_remote_route(
    vectors_db_path: PathBuf,
    secret_repo: Arc<dyn SecretRepository>,
    route: &EvalRemoteEmbeddingRoute,
) -> Result<EvalVectorStack, String> {
    let vector_store = Arc::new(RedbVectorStore::with_cache_size(
        vectors_db_path,
        4 * 1024 * 1024,
    ));
    build_eval_vector_stack_with_store_and_remote_route(vector_store, secret_repo, route)
}

fn build_eval_vector_stack_with_store_and_embedders(
    vector_store: Arc<RedbVectorStore>,
    secret_repo: Arc<dyn SecretRepository>,
    inner_local: Arc<dyn LocalEmbeddingRepository>,
    remote_repo: Arc<dyn RemoteEmbeddingRepository>,
) -> Result<EvalVectorStack, String> {
    let wi_vector_repo: Arc<dyn VectorRepository> = Arc::new(vector_store.namespaced("worldinfo"));
    let recorder = Arc::new(RecordingLocalEmbeddingRepo::new(inner_local));
    let embedding_service = Arc::new(EmbeddingService::new(
        remote_repo,
        recorder.clone(),
        secret_repo,
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
            .map_err(|err| format!("Failed to resolve ignored IosPolicy: {err}"))?,
    ));
    Ok((wi_vector_repo, embedding_service, recorder))
}

fn build_eval_vector_stack_with_embedders(
    vectors_db_path: PathBuf,
    secret_repo: Arc<dyn SecretRepository>,
    inner_local: Arc<dyn LocalEmbeddingRepository>,
    remote_repo: Arc<dyn RemoteEmbeddingRepository>,
) -> Result<EvalVectorStack, String> {
    let vector_store = Arc::new(RedbVectorStore::with_cache_size(
        vectors_db_path,
        4 * 1024 * 1024,
    ));
    build_eval_vector_stack_with_store_and_embedders(
        vector_store,
        secret_repo,
        inner_local,
        remote_repo,
    )
}

fn build_eval_vector_stack_with_store(
    vector_store: Arc<RedbVectorStore>,
    secret_repo: Arc<dyn SecretRepository>,
    real_local_embeddings: bool,
) -> Result<EvalVectorStack, String> {
    let inner_local: Arc<dyn LocalEmbeddingRepository> = if real_local_embeddings {
        let cache_dir = env::var_os("TT_EVAL_EMBEDDING_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| env::temp_dir().join("tt-world-compiler-eval-embedding-cache"));
        Arc::new(CandleLocalEmbeddingRepository::new(
            cache_dir,
            Arc::new(HttpClientPool::new(
                "TauriTavern-WorldCompilerEval-Embed/1.0",
            )),
            Arc::new(EvalNoopModelDownloadPublisher),
        ))
    } else {
        Arc::new(SemanticFeatureLocalEmbeddingRepo)
    };
    build_eval_vector_stack_with_store_and_embedders(
        vector_store,
        secret_repo,
        inner_local,
        Arc::new(EvalNoopRemoteEmbeddingRepo),
    )
}

fn build_eval_vector_stack_with_local_embedder(
    vectors_db_path: PathBuf,
    secret_repo: Arc<dyn SecretRepository>,
    inner_local: Arc<dyn LocalEmbeddingRepository>,
) -> Result<EvalVectorStack, String> {
    build_eval_vector_stack_with_embedders(
        vectors_db_path,
        secret_repo,
        inner_local,
        Arc::new(EvalNoopRemoteEmbeddingRepo),
    )
}

fn build_eval_vector_stack(
    vectors_db_path: PathBuf,
    secret_repo: Arc<dyn SecretRepository>,
    real_local_embeddings: bool,
    remote_embed: Option<&RemoteOpenAiEmbedConfig>,
) -> Result<EvalVectorStack, String> {
    if let Some(cfg) = remote_embed {
        let route = EvalRemoteEmbeddingRoute::from_embed_config(cfg)?;
        return build_eval_vector_stack_with_remote_route(vectors_db_path, secret_repo, &route);
    }
    let inner_local: Arc<dyn LocalEmbeddingRepository> = if real_local_embeddings {
        let cache_dir = env::var_os("TT_EVAL_EMBEDDING_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| env::temp_dir().join("tt-world-compiler-eval-embedding-cache"));
        Arc::new(CandleLocalEmbeddingRepository::new(
            cache_dir,
            Arc::new(HttpClientPool::new(
                "TauriTavern-WorldCompilerEval-Embed/1.0",
            )),
            Arc::new(EvalNoopModelDownloadPublisher),
        ))
    } else {
        Arc::new(SemanticFeatureLocalEmbeddingRepo)
    };
    build_eval_vector_stack_with_local_embedder(vectors_db_path, secret_repo, inner_local)
}

struct TemplateSessionRuntimeEvaluator<'a> {
    session: &'a TemplateSession,
    checkpoints: StdMutex<Vec<TemplateSessionCheckpoint>>,
}

impl<'a> TemplateSessionRuntimeEvaluator<'a> {
    fn new(session: &'a TemplateSession) -> Self {
        Self {
            session,
            checkpoints: StdMutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl WorldEntryRuntimeEvaluator for TemplateSessionRuntimeEvaluator<'_> {
    fn supports_dynamic_ejs(&self) -> bool {
        self.session.evaluate_ejs_enabled()
    }

    fn begin_transaction(&self) -> usize {
        let mut guard = self
            .checkpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = guard.len();
        guard.push(self.session.checkpoint());
        id
    }

    fn rollback_transaction(&self, checkpoint_id: usize) {
        let checkpoint = {
            let mut guard = self
                .checkpoints
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(cp) = guard.get(checkpoint_id).cloned() else {
                return;
            };
            // Keep `checkpoint_id` reusable across multiple convergence replay iterations while
            // discarding any deeper nested checkpoints captured after it.
            guard.truncate(checkpoint_id + 1);
            cp
        };
        self.session.rollback(checkpoint);
    }

    async fn evaluate_entry(&self, entry: &WorldEntry) -> Result<String, ApplicationError> {
        let checkpoint = self.session.checkpoint();
        let label = format!("worldinfo:{}#{}", entry.book_name, entry.uid);
        let evaluated = match self
            .session
            .evaluate_segment_in_book(&entry.content, &label, Some(&entry.book_name), None)
            .await
        {
            Ok(text) => text,
            Err(err) => {
                self.session.rollback(checkpoint);
                return Err(err);
            }
        };
        if evaluated.trim().is_empty() {
            self.session.rollback(checkpoint);
            return Ok(String::new());
        }
        Ok(evaluated)
    }
}

pub(crate) struct SemanticsAuditHarness {
    _temp_dir: TempDir,
    snap_db_path: PathBuf,
    pub(crate) chat_repository: Arc<dyn ChatRepository>,
    pub(crate) settings_repository: Arc<dyn SettingsRepository>,
    pub(crate) wi_vector_repo: Arc<dyn VectorRepository>,
    pub(crate) embedding_service: Arc<EmbeddingService>,
    embed_recorder: Arc<RecordingLocalEmbeddingRepo>,
    pub(crate) world_info_repo: Arc<dyn WorldInfoRepository>,
    pub(crate) world_compiler_repo: Arc<dyn WorldCompilerRepository>,
    pub(crate) world_compiler_service: Arc<WorldCompilerService>,
    prompt_template_service: Arc<PromptTemplateService>,
    pub(crate) context_compiler_service: Arc<ContextCompilerService>,
    pub(crate) remote_embed_route: Option<EvalRemoteEmbeddingRoute>,
}

fn build_semantics_audit_harness(
    real_local_embeddings: bool,
    remote_embed: Option<&RemoteOpenAiEmbedConfig>,
) -> Result<SemanticsAuditHarness, String> {
    build_semantics_audit_harness_with_options(real_local_embeddings, remote_embed, None, None)
}

fn build_semantics_audit_harness_with_options(
    real_local_embeddings: bool,
    remote_embed: Option<&RemoteOpenAiEmbedConfig>,
    local_embed_override: Option<Arc<dyn LocalEmbeddingRepository>>,
    world_compiler_llm_client: Option<Arc<dyn WorldCompilerLlmClient>>,
) -> Result<SemanticsAuditHarness, String> {
    build_semantics_audit_harness_with_route(
        real_local_embeddings,
        remote_embed,
        None,
        local_embed_override,
        world_compiler_llm_client,
    )
}

pub(crate) fn build_semantics_audit_harness_with_route(
    real_local_embeddings: bool,
    remote_embed: Option<&RemoteOpenAiEmbedConfig>,
    remote_embed_route: Option<EvalRemoteEmbeddingRoute>,
    local_embed_override: Option<Arc<dyn LocalEmbeddingRepository>>,
    world_compiler_llm_client: Option<Arc<dyn WorldCompilerLlmClient>>,
) -> Result<SemanticsAuditHarness, String> {
    let temp_dir = tempfile::Builder::new()
        .prefix("tt-world-compiler-semantics-audit-")
        .tempdir()
        .map_err(|err| format!("Failed to create semantics-audit tempdir: {err}"))?;
    let root = temp_dir.path();
    let default_user = root.join("default-user");
    let characters_dir = default_user.join("characters");
    let vectors_dir = default_user.join("vectors");
    fs::create_dir_all(&characters_dir)
        .map_err(|err| format!("Failed to create characters dir: {err}"))?;
    fs::create_dir_all(&vectors_dir)
        .map_err(|err| format!("Failed to create vectors dir: {err}"))?;
    let default_avatar = default_user.join("default.png");
    fs::write(&default_avatar, b"png")
        .map_err(|err| format!("Failed to write default avatar: {err}"))?;

    let library = SqliteLibrary::open(root)
        .map_err(|err| format!("Failed to open isolated semantics-audit sqlite: {err}"))?;
    let snap_db_path = root.join("_tauritavern").join("library.db");

    let agent_repo = Arc::new(SqliteAgentRepository::new(
        Arc::clone(&library),
        root.join("_tauritavern/agent-workspaces"),
    ));
    let chat_repository = Arc::new(SqliteChatRepository::new(
        Arc::clone(&library),
        Default::default(),
        Arc::default(),
        COMMIT_FRAME_BYTES,
    ));
    let chat_repository_dyn: Arc<dyn ChatRepository> = chat_repository.clone();
    let settings_repository: Arc<dyn SettingsRepository> = Arc::new(SqliteSettingsRepository::new(
        Arc::clone(&library),
        default_user.clone(),
        JsonDocument::default(),
        TauriTavernSettings::default(),
        Arc::default(),
        COMMIT_FRAME_BYTES,
    ));
    let preset_repository = Arc::new(SqlitePresetRepository::new(Arc::clone(&library)));
    let llm_connection_service = Arc::new(LlmConnectionService::new(
        Arc::new(SqliteLlmConnectionRepository::new(Arc::clone(&library))),
        settings_repository.clone(),
    ));
    let tokenization_service = Arc::new(TokenizationService::new(Arc::new(
        MiktikTokenizerRepository::new(
            root.join("tokenizers"),
            Arc::new(HttpClientPool::new("TauriTavern-SemanticsAudit/1.0")),
        ),
    )));
    let world_info_repo: Arc<dyn WorldInfoRepository> = Arc::new(SqliteWorldInfoRepository::new(
        Arc::clone(&library),
        Arc::default(),
        COMMIT_FRAME_BYTES,
    ));
    let world_compiler_repo: Arc<dyn WorldCompilerRepository> =
        Arc::new(SqliteWorldCompilerRepository::new(Arc::clone(&library)));
    let character_repository = Arc::new(SqliteCharacterRepository::new(
        Arc::clone(&library),
        characters_dir,
        default_user.join("user/images"),
        default_avatar,
        Arc::new(MediaAvatarImageProcessor),
    ));
    let secret_repo: Arc<dyn SecretRepository> =
        Arc::new(SqliteSecretRepository::new(Arc::clone(&library)));
    let effective_remote_route = if let Some(route) = remote_embed_route {
        Some(route)
    } else if local_embed_override.is_none()
        && let Some(cfg) = remote_embed
    {
        Some(EvalRemoteEmbeddingRoute::from_embed_config(cfg)?)
    } else {
        None
    };
    let (wi_vector_repo, embedding_service, embed_recorder) =
        if let Some(ref route) = effective_remote_route {
            build_eval_vector_stack_with_remote_route(
                vectors_dir.join("vectors.redb"),
                secret_repo,
                route,
            )?
        } else if let Some(custom_embed) = local_embed_override {
            build_eval_vector_stack_with_local_embedder(
                vectors_dir.join("vectors.redb"),
                secret_repo,
                custom_embed,
            )?
        } else {
            build_eval_vector_stack(
                vectors_dir.join("vectors.redb"),
                secret_repo,
                real_local_embeddings,
                None,
            )?
        };
    let base_world_compiler_service =
        WorldCompilerService::new(world_info_repo.clone(), world_compiler_repo.clone())
            .with_vector_recall(wi_vector_repo.clone(), embedding_service.clone());
    let world_compiler_service = Arc::new(if let Some(ref route) = effective_remote_route {
        base_world_compiler_service.for_embedding_source(
            WorldCompilerEmbeddingSource::Remote,
            Some(&route.api),
            false,
        )
    } else {
        base_world_compiler_service
    });
    let chat_state_service = Arc::new(ChatStateService::new(
        agent_repo as Arc<dyn ChatStateRepository>,
        settings_repository.clone(),
    ));
    let world_info_engine = Arc::new(WorldInfoEngineService::new(
        world_info_repo.clone(),
        wi_vector_repo.clone(),
        embedding_service.clone(),
        tokenization_service.clone(),
    ));
    let regex_service = Arc::new(
        RegexService::new(
            settings_repository.clone(),
            character_repository.clone(),
            preset_repository.clone(),
        )
        .with_js_regex_fallback(Arc::new(QuickJsRegexFallback::new())),
    );
    let host_scope_coordinator = Arc::new(HostVariableScopeCoordinator::new());
    let prompt_template_service = Arc::new(
        PromptTemplateService::new(
            Arc::new(QuickJsPromptTemplateEvaluator::new()),
            chat_state_service.clone(),
            world_info_repo.clone(),
            character_repository.clone(),
            chat_repository.clone(),
            chat_repository.clone(),
        )
        .with_context_repositories(preset_repository.clone(), settings_repository.clone())
        .with_host_scope_coordinator(host_scope_coordinator),
    );
    let mut context_compiler_builder = ContextCompilerService::new(
        world_info_engine,
        chat_state_service,
        prompt_template_service.clone(),
        regex_service,
        character_repository,
        chat_repository.clone(),
        chat_repository,
        preset_repository,
        settings_repository.clone(),
        tokenization_service,
        llm_connection_service,
    )
    .with_world_compiler(world_compiler_service.clone());
    if let Some(llm_client) = world_compiler_llm_client {
        context_compiler_builder =
            context_compiler_builder.with_world_compiler_llm_client(llm_client);
    }
    let context_compiler_service = Arc::new(context_compiler_builder);

    Ok(SemanticsAuditHarness {
        _temp_dir: temp_dir,
        snap_db_path,
        chat_repository: chat_repository_dyn,
        settings_repository,
        wi_vector_repo,
        embedding_service,
        embed_recorder,
        world_info_repo,
        world_compiler_repo,
        world_compiler_service,
        prompt_template_service,
        context_compiler_service,
        remote_embed_route: effective_remote_route,
    })
}

pub(crate) fn compiled_context_to_wire_messages(
    compiled: &CompiledContext,
) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(compiled.messages.len());
    for msg in &compiled.messages {
        let role = match msg.role {
            AgentModelRole::System | AgentModelRole::Developer => "system",
            AgentModelRole::Assistant => "assistant",
            AgentModelRole::User | AgentModelRole::Tool => "user",
        };
        let mut text_parts = Vec::<&str>::new();
        for part in &msg.parts {
            if let AgentModelContentPart::Text { text } = part {
                text_parts.push(text.as_str());
            }
        }
        let content = text_parts.join("\n");
        if !content.trim().is_empty() {
            out.push((role.to_string(), content));
        }
    }
    out
}

#[derive(Debug, Default)]
pub(crate) struct ParsedWorldCompilerDiagTelemetry {
    pub(crate) compiler_line_found: bool,
    pub(crate) llm_active: bool,
    pub(crate) brief_tokens: usize,
    pub(crate) unit_vector_hits_count: usize,
    pub(crate) agent_steps_used: usize,
    pub(crate) agent_tool_calls: usize,
    pub(crate) agent_units_discovered: usize,
    pub(crate) agent_skipped_sufficient: bool,
    pub(crate) agent_skip_reason: Option<String>,
    pub(crate) agent_zero_hit_rescue: bool,
    pub(crate) agent_budget_capped: bool,
    pub(crate) agent_prompt_tokens: usize,
    pub(crate) agent_completion_tokens: usize,
    pub(crate) llm_stage_ms: u64,
    pub(crate) bg_vec_sync_books: Vec<String>,
    pub(crate) bg_llm_compile_books: Vec<String>,
    pub(crate) closure_hops: usize,
    pub(crate) closure_added_entries: usize,
    pub(crate) closure_suppressed_edges: usize,
    pub(crate) closure_uncertain_edges: usize,
    pub(crate) conditional_edges_evaluated: usize,
    pub(crate) conditional_edges_satisfied: usize,
    pub(crate) conditional_edges_unsatisfied: usize,
    pub(crate) conditional_edges_unknown: usize,
    pub(crate) turn_memory_hit: bool,
    pub(crate) query_embed_cache_hits: usize,
    pub(crate) timed_out: bool,
}

pub(crate) fn parse_world_compiler_diag_telemetry(
    diagnostics: &[String],
) -> ParsedWorldCompilerDiagTelemetry {
    let mut out = ParsedWorldCompilerDiagTelemetry::default();
    let Some(line) = diagnostics
        .iter()
        .find(|d| d.starts_with("world_compiler: mode="))
    else {
        return out;
    };
    out.compiler_line_found = true;
    for token in line.split_whitespace() {
        let Some((key, val)) = token.split_once('=') else {
            continue;
        };
        let clean_val = val.trim_end_matches([',', ';', ')']);
        match key {
            "llm" => out.llm_active = clean_val == "true",
            "brief_tokens" => out.brief_tokens = clean_val.parse().unwrap_or(0),
            "vec_hits" => out.unit_vector_hits_count = clean_val.parse().unwrap_or(0),
            "agent_steps" => out.agent_steps_used = clean_val.parse().unwrap_or(0),
            "agent_tools" => out.agent_tool_calls = clean_val.parse().unwrap_or(0),
            "agent_discovered" => out.agent_units_discovered = clean_val.parse().unwrap_or(0),
            "agent_skipped_sufficient" => out.agent_skipped_sufficient = clean_val == "true",
            "agent_zero_hit_rescue" => out.agent_zero_hit_rescue = clean_val == "true",
            "agent_budget_capped" => out.agent_budget_capped = clean_val == "true",
            "agent_prompt_tok" => out.agent_prompt_tokens = clean_val.parse().unwrap_or(0),
            "agent_completion_tok" => out.agent_completion_tokens = clean_val.parse().unwrap_or(0),
            "llm_ms" => out.llm_stage_ms = clean_val.parse().unwrap_or(0),
            "cond_eval" | "conditional_edges_evaluated" => {
                out.conditional_edges_evaluated = clean_val.parse().unwrap_or(0);
            }
            "cond_sat" | "conditional_edges_satisfied" => {
                out.conditional_edges_satisfied = clean_val.parse().unwrap_or(0);
            }
            "cond_unsat" | "conditional_edges_unsatisfied" => {
                out.conditional_edges_unsatisfied = clean_val.parse().unwrap_or(0);
            }
            "cond_unk" | "conditional_edges_unknown" => {
                out.conditional_edges_unknown = clean_val.parse().unwrap_or(0);
            }
            "turn_mem_hit" => {
                out.turn_memory_hit = clean_val == "true";
            }
            "bg_vec_sync" => {
                let inner = clean_val.trim_start_matches('[').trim_end_matches(']');
                if !inner.is_empty() {
                    out.bg_vec_sync_books = inner
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                }
            }
            "bg_llm_compile" | "background_llm_compile_queued" => {
                let inner = clean_val.trim_start_matches('[').trim_end_matches(']');
                if !inner.is_empty() {
                    out.bg_llm_compile_books = inner
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                }
            }
            _ => {}
        }
    }
    if let Some(closure_line) = diagnostics.iter().find(|d| d.starts_with("closure: hops=")) {
        for part in closure_line["closure: ".len()..].split(',') {
            let Some((key, val)) = part.trim().split_once('=') else {
                continue;
            };
            match key.trim() {
                "hops" => out.closure_hops = val.trim().parse().unwrap_or(0),
                "added_entries" => out.closure_added_entries = val.trim().parse().unwrap_or(0),
                "suppressed_edges" => {
                    out.closure_suppressed_edges = val.trim().parse().unwrap_or(0);
                }
                "uncertain_edges" => {
                    out.closure_uncertain_edges = val.trim().parse().unwrap_or(0);
                }
                _ => {}
            }
        }
    }
    for diag in diagnostics {
        if let Some(rest) = diag
            .strip_prefix("conditional_edges:")
            .or_else(|| diag.strip_prefix("conditional_eval:"))
            .or_else(|| diag.strip_prefix("agent_conditional_edges:"))
        {
            for part in rest.split([',', ' ']) {
                let Some((key, val)) = part.trim().split_once('=') else {
                    continue;
                };
                let parsed = val
                    .trim()
                    .trim_end_matches([',', ';', ')'])
                    .parse()
                    .unwrap_or(0);
                match key.trim() {
                    "evaluated" | "cond_eval" | "conditional_edges_evaluated" => {
                        out.conditional_edges_evaluated = parsed;
                    }
                    "satisfied" | "cond_sat" | "conditional_edges_satisfied" => {
                        out.conditional_edges_satisfied = parsed;
                    }
                    "unsatisfied" | "cond_unsat" | "conditional_edges_unsatisfied" => {
                        out.conditional_edges_unsatisfied = parsed;
                    }
                    "unknown" | "cond_unk" | "conditional_edges_unknown" => {
                        out.conditional_edges_unknown = parsed;
                    }
                    _ => {}
                }
            }
        }
        if let Some(rest) = diag.strip_prefix("planner vector_query_embed_cache:") {
            for token in rest.split_whitespace() {
                if let Some(val) = token.strip_prefix("hits=") {
                    out.query_embed_cache_hits = out
                        .query_embed_cache_hits
                        .saturating_add(val.trim_end_matches([',', ';']).parse().unwrap_or(0));
                }
            }
        }
        if let Some(rest) = diag.strip_prefix("background_llm_compile_queued=[")
            && out.bg_llm_compile_books.is_empty()
        {
            let inner = rest.trim_end_matches(']');
            if !inner.is_empty() {
                out.bg_llm_compile_books = inner
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
            }
        }
    }
    let non_summary_diags = diagnostics
        .iter()
        .filter(|d| !d.starts_with("world_compiler: mode="));
    let has_hard_timeout = non_summary_diags.clone().any(|d| {
        d.contains("planner agent_timeout")
            || d.contains("planner agent_tool_timeout")
            || d.contains("planner finish_conditional_expansion_timeout")
            || d.contains("planner turn_offers_timeout")
            || d.contains("router_1hop_lookup_timeout")
    });
    out.timed_out = has_hard_timeout;
    if out.agent_skipped_sufficient {
        out.agent_skip_reason = if non_summary_diags.clone().any(|d| {
            d.contains("local_dependency_closure_complete")
                || (d.starts_with("closure: hops=") && !d.contains("added_entries=0"))
        }) {
            Some("local_dependency_closure_complete".to_string())
        } else {
            Some("local_evidence_sufficient".to_string())
        };
    } else if non_summary_diags.clone().any(|d| {
        d.contains("agent_token_budget_exceeded") || d.contains("agent_token_budget_exhausted")
    }) {
        out.agent_skip_reason = Some("agent_token_budget_exhausted".to_string());
    } else if has_hard_timeout {
        out.agent_skip_reason = Some("agent_timeout".to_string());
    }
    out
}

pub(crate) fn compiled_context_injected_lore_text(compiled: &CompiledContext) -> String {
    let static_text = compiled_context_segment_text(compiled, 0..compiled.static_prefix_end_index);
    let tail_text = compiled_context_segment_text(
        compiled,
        compiled.history_end_index..compiled.messages.len(),
    );
    match (static_text.trim().is_empty(), tail_text.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => static_text,
        (true, false) => tail_text,
        (false, false) => format!("{static_text}\n{tail_text}"),
    }
}

fn compiled_context_segment_text(
    compiled: &CompiledContext,
    range: std::ops::Range<usize>,
) -> String {
    let mut parts = Vec::<&str>::new();
    for msg in &compiled.messages[range] {
        for part in &msg.parts {
            if let AgentModelContentPart::Text { text } = part {
                parts.push(text.as_str());
            }
        }
    }
    parts.join("\n")
}

fn compiled_context_full_text(compiled: &CompiledContext) -> String {
    compiled_context_segment_text(compiled, 0..compiled.messages.len())
}

fn extract_xml_tag_block<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(&text[start..end])
}

fn build_audit_long_history_messages(
    turns: usize,
    filler_repeats: usize,
    final_user_msg: &str,
) -> (Vec<Value>, usize) {
    let mut messages = Vec::with_capacity(turns * 2 + 1);
    let mut raw_history_tokens = 0usize;
    for turn in 1..=turns {
        let user_text = format!(
            "回合 #{turn} 玩家行动：沿着雾气弥漫的石阶巡视旧城墙、检查哨塔补给账册并向守卫打听商队行踪。"
        )
        .repeat(filler_repeats);
        let assistant_text = format!(
            "回合 #{turn} 旁白记录：城墙火把在夜风中摇曳，守卫核对通行印鉴后详细汇报了南门货车、城防换岗与仓库库存情况。"
        )
        .repeat(filler_repeats);
        raw_history_tokens += estimate_tokens_fast(&user_text);
        raw_history_tokens += estimate_tokens_fast(&assistant_text);
        messages.push(json!({
            "name": "User",
            "is_user": true,
            "is_system": false,
            "mes": user_text
        }));
        messages.push(json!({
            "name": "Assistant",
            "is_user": false,
            "is_system": false,
            "mes": assistant_text
        }));
    }
    raw_history_tokens += estimate_tokens_fast(final_user_msg);
    messages.push(json!({
        "name": "User",
        "is_user": true,
        "is_system": false,
        "mes": final_user_msg
    }));
    (messages, raw_history_tokens)
}

fn make_audit_entry(
    book: &str,
    uid: i64,
    comment: &str,
    keys: &[&str],
    content: &str,
) -> WorldEntry {
    let mut entry = WorldEntry::new_default(book, uid, 1_767_000_000_000);
    entry.entry_key = uid.to_string();
    entry.comment = comment.to_string();
    entry.keys = keys.iter().map(|s| (*s).to_string()).collect();
    entry.content = content.to_string();
    entry.constant = false;
    entry.disabled = false;
    entry
}

async fn run_semantics_audit(
    real_local_embeddings: bool,
    remote_embed: Option<&RemoteOpenAiEmbedConfig>,
) -> Result<SemanticsAuditReport, String> {
    let harness = build_semantics_audit_harness(real_local_embeddings, remote_embed)?;
    let mut checks = Vec::<SemanticsAuditCheckResult>::new();

    // -------------------------------------------------------------------------
    // Check 1: SillyTavern native `selective` secondary-key gate (missing vs present)
    //          verified through BOTH WorldCompilerService & ContextCompilerService.
    // -------------------------------------------------------------------------
    {
        let book = "audit_selective_skills";
        let mut lockpick = make_audit_entry(
            book,
            1,
            "盗贼开锁术",
            &["开锁术"],
            "只有职业盗贼才能使用万能撬锁工具施展开锁术，且消耗 2 点法力「SELECTIVE_LOCKPICK_SECRET」。",
        );
        lockpick.selective = true;
        lockpick.selective_logic = SelectiveLogic::AndAny;
        lockpick.secondary_keys = vec!["盗贼".to_string()];

        let decoy = make_audit_entry(
            book,
            2,
            "王室秘库守卫",
            &["王室秘库"],
            "王室秘库由重甲近卫轮班看守。",
        );

        harness
            .world_info_repo
            .replace_book_entries(book, vec![lockpick, decoy], WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("semantics-audit seed selective book failed: {err}"))?;

        let missing_input = "我拿出万能撬锁工具尝试施展开锁术打开王室秘库。";
        let present_input = "作为熟练的盗贼，我施展开锁术破解王室秘库。";

        let wc_missing = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: missing_input.to_string(),
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("selective missing wc plan failed: {err}"))?;

        let wc_present = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: present_input.to_string(),
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("selective present wc plan failed: {err}"))?;

        let cc_missing = harness
            .context_compiler_service
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "AuditSystem" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 512
                })),
                inline_messages: Some(vec![json!({
                    "name": "User",
                    "is_user": true,
                    "is_system": false,
                    "mes": missing_input
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                evaluate_ejs: true,
                ..Default::default()
            })
            .await
            .map_err(|err| format!("selective missing context_compiler failed: {err}"))?;
        let cc_present = harness
            .context_compiler_service
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "AuditSystem" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 512
                })),
                inline_messages: Some(vec![json!({
                    "name": "User",
                    "is_user": true,
                    "is_system": false,
                    "mes": present_input
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                evaluate_ejs: true,
                ..Default::default()
            })
            .await
            .map_err(|err| format!("selective present context_compiler failed: {err}"))?;

        let cc_missing_text = compiled_context_full_text(&cc_missing);
        let cc_present_text = compiled_context_full_text(&cc_present);

        let wc_blocked_ok = !wc_missing.brief.text.contains("SELECTIVE_LOCKPICK_SECRET")
            && !wc_missing
                .admitted_entry_keys
                .contains(&(book.to_string(), 1));
        let wc_admitted_ok = wc_present.brief.text.contains("SELECTIVE_LOCKPICK_SECRET")
            && wc_present
                .admitted_entry_keys
                .contains(&(book.to_string(), 1));
        let cc_blocked_ok = !cc_missing_text.contains("SELECTIVE_LOCKPICK_SECRET");
        let cc_admitted_ok = cc_present_text.contains("SELECTIVE_LOCKPICK_SECRET");
        let passed = wc_blocked_ok && wc_admitted_ok && cc_blocked_ok && cc_admitted_ok;

        checks.push(SemanticsAuditCheckResult {
            id: "selective_secondary_key_gate".to_string(),
            name: "Selective Secondary-Key Gate (missing vs present)".to_string(),
            passed,
            detail: format!(
                "WC(missing_blocked={wc_blocked_ok}, present_admitted={wc_admitted_ok}) | CC(missing_blocked={cc_blocked_ok}, present_admitted={cc_admitted_ok})"
            ),
        });
    }

    // -------------------------------------------------------------------------
    // Check 2: `/第[一二三]道门/` regex key activation + broad `/.*/` quarantine
    //          verified through BOTH WorldCompilerService & ContextCompilerService.
    // -------------------------------------------------------------------------
    {
        let book = "audit_regex_dungeon";
        let regex_door = make_audit_entry(
            book,
            1,
            "三道封印门机关",
            &["/第[一二三]道门/"],
            "青铜密室的机关暗门需要逆时针旋转三圈才能解除封印「REGEX_DOOR_ACTIVATED」。",
        );
        let broad_regex = make_audit_entry(
            book,
            2,
            "宽泛通配干扰项",
            &["/.*/"],
            "不应由通配正则自动激活的无关词条「BROAD_REGEX_NOISE」。",
        );
        harness
            .world_info_repo
            .replace_book_entries(
                book,
                vec![regex_door, broad_regex],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .map_err(|err| format!("semantics-audit seed regex book failed: {err}"))?;

        let input = "我们穿过走廊来到第二道门前，仔细端详青铜锁芯。";
        let wc_res = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: input.to_string(),
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("regex wc plan failed: {err}"))?;

        let cc_res = harness
            .context_compiler_service
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "AuditSystem" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 512
                })),
                inline_messages: Some(vec![json!({
                    "name": "User",
                    "is_user": true,
                    "is_system": false,
                    "mes": input
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                evaluate_ejs: true,
                ..Default::default()
            })
            .await
            .map_err(|err| format!("regex context_compiler failed: {err}"))?;
        let cc_text = compiled_context_full_text(&cc_res);

        let wc_regex_hit = wc_res.brief.text.contains("REGEX_DOOR_ACTIVATED")
            && wc_res.admitted_entry_keys.contains(&(book.to_string(), 1));
        let wc_broad_blocked = !wc_res.brief.text.contains("BROAD_REGEX_NOISE");
        let cc_regex_hit = cc_text.contains("REGEX_DOOR_ACTIVATED");
        let passed = wc_regex_hit && wc_broad_blocked && cc_regex_hit;

        checks.push(SemanticsAuditCheckResult {
            id: "regex_key_activation".to_string(),
            name: "Regex Key /第[一二三]道门/ + /.*/ Quarantine".to_string(),
            passed,
            detail: format!(
                "WC(regex_hit={wc_regex_hit}, broad_quarantined={wc_broad_blocked}) | CC(regex_hit={cc_regex_hit})"
            ),
        });
    }

    // -------------------------------------------------------------------------
    // Check 3: Dynamic EJS `getvar('door_open')` true vs false via live QuickJS
    //          TemplateSession (+ strict unevaluated branch block without runtime).
    // -------------------------------------------------------------------------
    {
        let book = "audit_dynamic_ejs_temple";
        let ejs_content = format!(
            "<% if (getvar('door_open')) {{ %>银门已开启，可以通过。{}<% }} else {{ %>银门紧闭，禁止通过。{}<% }} %>",
            "银门后方是通往月光圣殿的白玉阶梯，沿途铭刻着古代星图。".repeat(4),
            "银门表面覆满寒霜与封印锁链，任何强行靠近者都会被斥退。".repeat(4),
        );
        let door_entry = make_audit_entry(book, 1, "银门状态", &["银门"], &ejs_content);
        harness
            .world_info_repo
            .replace_book_entries(book, vec![door_entry], WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("semantics-audit seed dynamic EJS book failed: {err}"))?;

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Global, book.to_string())],
            user_input: "我们来到银门前，观察现在能否通过。".to_string(),
            ..Default::default()
        };

        // 3a. Without runtime evaluator: strictly blocked with zero branch leak.
        let wc_no_rt = harness
            .world_compiler_service
            .plan_world_context(&req, None)
            .await
            .map_err(|err| format!("dynamic EJS no-runtime plan failed: {err}"))?;
        let no_rt_blocked_ok = !wc_no_rt.brief.text.contains("银门已开启")
            && !wc_no_rt.brief.text.contains("银门紧闭")
            && !wc_no_rt.brief.text.contains("<%")
            && wc_no_rt.admitted_entry_keys.is_empty();

        // 3b. Live QuickJS TemplateSession with `door_open = true`.
        let mut open_vars = Map::new();
        open_vars.insert("door_open".to_string(), Value::Bool(true));
        let open_session = harness
            .prompt_template_service
            .begin_session(TemplateSessionInit {
                evaluate_ejs: true,
                mode: TemplateEvalMode::ReadOnlyPreview,
                active_world_books: vec![book.to_string()],
                local_variables: open_vars,
                macro_engine: MacroEngine::default(),
                ..Default::default()
            })
            .await
            .map_err(|err| format!("begin live QuickJS session (door_open=true) failed: {err}"))?;
        let open_evaluator = TemplateSessionRuntimeEvaluator::new(&open_session);
        let wc_open = harness
            .world_compiler_service
            .plan_world_context_with_evaluator(&req, None, Some(&open_evaluator))
            .await
            .map_err(|err| format!("dynamic EJS door_open=true plan failed: {err}"))?;
        let wc_open_ok = wc_open.brief.text.contains("银门已开启，可以通过。")
            && !wc_open.brief.text.contains("银门紧闭")
            && !wc_open.brief.text.contains("<%");

        // 3c. Live QuickJS TemplateSession with `door_open = false`.
        let mut closed_vars = Map::new();
        closed_vars.insert("door_open".to_string(), Value::Bool(false));
        let closed_session = harness
            .prompt_template_service
            .begin_session(TemplateSessionInit {
                evaluate_ejs: true,
                mode: TemplateEvalMode::ReadOnlyPreview,
                active_world_books: vec![book.to_string()],
                local_variables: closed_vars,
                macro_engine: MacroEngine::default(),
                ..Default::default()
            })
            .await
            .map_err(|err| format!("begin live QuickJS session (door_open=false) failed: {err}"))?;
        let closed_evaluator = TemplateSessionRuntimeEvaluator::new(&closed_session);
        let wc_closed = harness
            .world_compiler_service
            .plan_world_context_with_evaluator(&req, None, Some(&closed_evaluator))
            .await
            .map_err(|err| format!("dynamic EJS door_open=false plan failed: {err}"))?;
        let wc_closed_ok = wc_closed.brief.text.contains("银门紧闭，禁止通过。")
            && !wc_closed.brief.text.contains("银门已开启")
            && !wc_closed.brief.text.contains("<%");

        // 3d. End-to-end ContextCompilerService live QuickJS check for true & false.
        let cc_open = harness
            .context_compiler_service
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('door_open', true) %>AuditSystem" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 512
                })),
                inline_messages: Some(vec![json!({
                    "name": "User",
                    "is_user": true,
                    "is_system": false,
                    "mes": "我们来到银门前，观察现在能否通过。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                evaluate_ejs: true,
                ..Default::default()
            })
            .await
            .map_err(|err| format!("dynamic EJS context_compiler (true) failed: {err}"))?;
        let cc_closed = harness
            .context_compiler_service
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('door_open', false) %>AuditSystem" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 512
                })),
                inline_messages: Some(vec![json!({
                    "name": "User",
                    "is_user": true,
                    "is_system": false,
                    "mes": "我们来到银门前，观察现在能否通过。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                evaluate_ejs: true,
                ..Default::default()
            })
            .await
            .map_err(|err| format!("dynamic EJS context_compiler (false) failed: {err}"))?;

        let cc_open_text = compiled_context_full_text(&cc_open);
        let cc_closed_text = compiled_context_full_text(&cc_closed);
        let cc_open_ok = cc_open_text.contains("银门已开启，可以通过。")
            && !cc_open_text.contains("银门紧闭")
            && !cc_open_text.contains("<%");
        let cc_closed_ok = cc_closed_text.contains("银门紧闭，禁止通过。")
            && !cc_closed_text.contains("银门已开启")
            && !cc_closed_text.contains("<%");

        let passed = no_rt_blocked_ok && wc_open_ok && wc_closed_ok && cc_open_ok && cc_closed_ok;
        checks.push(SemanticsAuditCheckResult {
            id: "dynamic_ejs_quickjs_door_open".to_string(),
            name: "Dynamic EJS getvar('door_open') via Live QuickJS".to_string(),
            passed,
            detail: format!(
                "WC(no_rt_blocked={no_rt_blocked_ok}, true={wc_open_ok}, false={wc_closed_ok}) | CC(true={cc_open_ok}, false={cc_closed_ok})"
            ),
        });
    }

    // -------------------------------------------------------------------------
    // Check 4: Tiny 100-token remaining context cap (WorldCompilerService + ContextCompilerService)
    // -------------------------------------------------------------------------
    {
        let book = "audit_tiny_budget";
        let verbose_lore = format!(
            "阿米娅是罗德岛公开领袖，掌握高阶源石技艺并佩戴十枚抑制戒指。{}",
            "她在泰拉各地奔走协调医疗救援与矿石病研究，承担着沉重的责任与同伴的信任。".repeat(25)
        );
        let amiya = make_audit_entry(book, 1, "阿米娅", &["阿米娅"], &verbose_lore);
        harness
            .world_info_repo
            .replace_book_entries(book, vec![amiya], WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("semantics-audit seed tiny budget book failed: {err}"))?;

        let wc_100 = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: "阿米娅今天在舰桥上有什么安排？".to_string(),
                    token_budget: 0,
                    available_context_tokens: Some(100),
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("tiny budget 100 wc plan failed: {err}"))?;

        let wc_0 = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: "阿米娅今天在舰桥上有什么安排？".to_string(),
                    token_budget: 500,
                    explicit_token_budget: Some(0),
                    available_context_tokens: Some(100),
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("tiny budget 0 wc plan failed: {err}"))?;

        let wc_avail_0 = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: "阿米娅今天在舰桥上有什么安排？".to_string(),
                    token_budget: 500,
                    available_context_tokens: Some(0),
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("tiny budget avail-0 wc plan failed: {err}"))?;

        let cc_100 = harness
            .context_compiler_service
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "AuditSystem" }],
                    "openai_max_context": 220,
                    "openai_max_tokens": 120
                })),
                inline_messages: Some(vec![json!({
                    "name": "User",
                    "is_user": true,
                    "is_system": false,
                    "mes": "阿米娅今天在舰桥上有什么安排？"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                world_info_hard_token_cap: Some(100),
                include_world_info: true,
                evaluate_ejs: true,
                ..Default::default()
            })
            .await
            .map_err(|err| format!("tiny budget 100 context_compiler failed: {err}"))?;

        let wc_100_ok = wc_100.trace.effective_token_ceiling <= 100
            && wc_100.brief.estimated_tokens <= 100
            && wc_100.trace.brief_tokens <= 100;
        let wc_0_explicit_ok = wc_0.trace.effective_token_ceiling == 0
            && wc_0.trace.total_source_entries == 0
            && wc_0.brief.estimated_tokens == 0
            && wc_0.brief.text.is_empty()
            && wc_0.admitted_entry_keys.is_empty();
        let wc_0_avail_ok = wc_avail_0.trace.effective_token_ceiling == 0
            && wc_avail_0.trace.total_source_entries == 0
            && wc_avail_0.brief.estimated_tokens == 0
            && wc_avail_0.brief.text.is_empty()
            && wc_avail_0.admitted_entry_keys.is_empty();
        let wc_0_ok = wc_0_explicit_ok && wc_0_avail_ok;
        let cc_wi_tokens: usize = cc_100
            .world_info
            .static_constant_entries
            .iter()
            .chain(cc_100.world_info.ephemeral_dynamic_entries.iter())
            .map(|e| e.tokens)
            .sum();
        let cc_100_ok = cc_wi_tokens <= 100;
        let passed = wc_100_ok && wc_0_ok && cc_100_ok;

        checks.push(SemanticsAuditCheckResult {
            id: "tiny_100_token_budget_cap".to_string(),
            name: "Tiny 100-Token Remaining Context Cap".to_string(),
            passed,
            detail: format!(
                "WC100(ceiling={}, brief={} tok, ok={wc_100_ok}) | WC0(explicit_ok={wc_0_explicit_ok}, avail_ok={wc_0_avail_ok}, ok={wc_0_ok}) | CC100(wi_tok={cc_wi_tokens}, ok={cc_100_ok})",
                wc_100.trace.effective_token_ceiling,
                wc_100.brief.estimated_tokens,
            ),
        });
    }

    // -------------------------------------------------------------------------
    // Check 5: Same-millisecond metadata + clearing `inclusion_group` IR cache invalidation
    // -------------------------------------------------------------------------
    {
        let book = "audit_cache_invalidation";
        let mut entry = make_audit_entry(
            book,
            1,
            "旧标题：星辰法师",
            &["旧关键词"],
            "掌握星轨推演与秘银结界术的宫廷大法师。",
        );
        entry.inclusion_group = "mage_group".to_string();
        harness
            .world_info_repo
            .replace_book_entries(book, vec![entry.clone()], WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("semantics-audit seed cache book failed: {err}"))?;

        let first = harness
            .world_compiler_service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .map_err(|err| format!("cache audit initial compile failed: {err}"))?;
        let compiled_rec = harness
            .world_compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .map_err(|err| format!("cache audit list_compiled_entries failed: {err}"))?
            .pop()
            .ok_or_else(|| "cache audit missing compiled entry".to_string())?;
        let compiled_at_ms = compiled_rec.compiled_at_ms;

        // Mutate comment, keys, and CLEAR inclusion_group while preserving identical content &
        // pinning `updated_at_ms == compiled_at_ms` directly in the isolated temp SQLite DB.
        entry.comment = "新标题：白塔贤者".to_string();
        entry.keys = vec!["白塔贤者".to_string()];
        entry.inclusion_group.clear();
        harness
            .world_info_repo
            .replace_book_entries(book, vec![entry], WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("semantics-audit update cache book failed: {err}"))?;
        {
            let conn = rusqlite::Connection::open(&harness.snap_db_path).map_err(|err| {
                format!("open isolated audit sqlite for same-ms pin failed: {err}")
            })?;
            conn.execute(
                "UPDATE world_entries SET updated_at_ms = ?1 WHERE book_name = ?2 AND uid = 1",
                rusqlite::params![compiled_at_ms, book],
            )
            .map_err(|err| format!("pin same-ms updated_at_ms failed: {err}"))?;
        }

        let second = harness
            .world_compiler_service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .map_err(|err| format!("cache audit same-ms recompile failed: {err}"))?;
        let updated_units = harness
            .world_compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .map_err(|err| format!("cache audit list_compiled_units failed: {err}"))?;
        let third = harness
            .world_compiler_service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .map_err(|err| format!("cache audit warm recompile failed: {err}"))?;

        let invalidated_ok = first.entries_compiled_local == 1
            && second.entries_skipped_cached == 0
            && second.entries_compiled_local == 1
            && updated_units.first().is_some_and(|u| {
                u.title.contains("新标题：白塔贤者") && u.exclusive_group.is_empty()
            });
        let warm_hit_ok = third.entries_skipped_cached == 1 && third.entries_compiled_local == 0;
        let passed = invalidated_ok && warm_hit_ok;

        checks.push(SemanticsAuditCheckResult {
            id: "same_ms_cache_invalidation".to_string(),
            name: "Same-ms Metadata & Clear inclusion_group Cache Invalidation".to_string(),
            passed,
            detail: format!(
                "invalidated_on_same_ms={invalidated_ok} (2nd skipped={}, compiled={}) | warm_cache_hit={warm_hit_ok} (3rd skipped={})",
                second.entries_skipped_cached,
                second.entries_compiled_local,
                third.entries_skipped_cached,
            ),
        });
    }

    // -------------------------------------------------------------------------
    // Check 6: Long-history joint budget (2,048/20t & 8,192/80t) via real SQLite
    //          + WorldCompilerService + ContextCompilerService (CompilerLocal)
    //          + live QuickJS TemplateSession — no WI starvation, no window overflow.
    // -------------------------------------------------------------------------
    {
        let book = "audit_long_history_joint_budget";
        let gate_entry = make_audit_entry(
            book,
            1,
            "银门密令",
            &["银门"],
            "银门开启的唯一口令是紫藤花。",
        );
        harness
            .world_info_repo
            .replace_book_entries(book, vec![gate_entry], WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("semantics-audit seed long-history book failed: {err}"))?;

        let final_user_msg = "查看银门。";
        let windows = [(2_048usize, 256usize, 20usize, 2usize), (8_192, 512, 80, 2)];
        let mut all_windows_ok = true;
        let mut window_summaries = Vec::<String>::with_capacity(windows.len());

        for (context_limit, response_tokens, turns, filler_repeats) in windows {
            let (messages, raw_history_tokens) =
                build_audit_long_history_messages(turns, filler_repeats, final_user_msg);
            let compiled = harness
                .context_compiler_service
                .compile_chat_context(CompileChatContextInput {
                    inline_preset: Some(json!({
                        "prompts": [{ "identifier": "main", "content": "AuditSystem" }],
                        "openai_max_context": context_limit,
                        "openai_max_tokens": response_tokens
                    })),
                    inline_messages: Some(messages),
                    extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                    include_world_info: true,
                    evaluate_ejs: true,
                    max_context: Some(context_limit),
                    max_response_tokens: Some(response_tokens),
                    world_info_budget_pct: Some(0.25),
                    world_info_hard_token_cap: Some(2_048),
                    world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                    ..Default::default()
                })
                .await
                .map_err(|err| {
                    format!(
                        "long-history joint budget ({context_limit}/{turns}t) compile failed: {err}"
                    )
                })?;

            let full_text = compiled_context_full_text(&compiled);
            let history_text = compiled_context_segment_text(
                &compiled,
                compiled.static_prefix_end_index..compiled.history_end_index,
            );
            let tail_text = compiled_context_segment_text(
                &compiled,
                compiled.history_end_index..compiled.messages.len(),
            );

            let raw_exceeds_window = raw_history_tokens > context_limit;
            let has_wisteria = tail_text.contains("<scene_brief>") && full_text.contains("紫藤花");
            let has_latest_turn =
                history_text.contains(final_user_msg) && full_text.contains(final_user_msg);
            let oldest_trimmed = !history_text.contains("回合 #1 ");
            let prompt_plus_resp = compiled
                .provenance
                .total_tokens
                .saturating_add(compiled.context_limits.response);
            let within_limit = compiled.context_limits.context == context_limit
                && compiled.context_limits.response == response_tokens
                && prompt_plus_resp <= compiled.context_limits.context;
            let window_ok = raw_exceeds_window
                && has_wisteria
                && has_latest_turn
                && oldest_trimmed
                && within_limit;
            all_windows_ok &= window_ok;

            window_summaries.push(format!(
                "{context_limit}/{turns}t(raw={raw_history_tokens}, prompt+resp={prompt_plus_resp}/{context_limit}, wisteria={has_wisteria}, latest={has_latest_turn}, trimmed={oldest_trimmed}, ok={window_ok})"
            ));
        }

        checks.push(SemanticsAuditCheckResult {
            id: "long_history_joint_budget_no_starvation".to_string(),
            name: "Long-History Joint Budget (2K/20t & 8K/80t)".to_string(),
            passed: all_windows_ok,
            detail: window_summaries.join(" | "),
        });
    }

    // -------------------------------------------------------------------------
    // Check 7: Functional blue-light rule without `[强调]` title prefix across
    //          BOTH Character and Global scopes — must land in `<mandatory_constraints>`.
    // -------------------------------------------------------------------------
    {
        let scope_cases = [
            (
                "Character",
                WorldBookScope::Character,
                "audit_functional_blue_light_character",
            ),
            (
                "Global",
                WorldBookScope::Global,
                "audit_functional_blue_light_global",
            ),
        ];
        let mut all_scopes_ok = true;
        let mut scope_summaries = Vec::<String>::with_capacity(scope_cases.len());

        for (label, scope, book) in scope_cases {
            let mut rule_entry = make_audit_entry(
                book,
                1,
                "旁白规则",
                &[],
                "每次回复必须以【旅行日志】开头，并使用第二人称。",
            );
            rule_entry.constant = true;

            harness
                .world_info_repo
                .replace_book_entries(book, vec![rule_entry], WorldBookReplaceMode::Upsert)
                .await
                .map_err(|err| {
                    format!("semantics-audit seed functional blue-light ({label}) failed: {err}")
                })?;

            let compiled = harness
                .context_compiler_service
                .compile_chat_context(CompileChatContextInput {
                    inline_preset: Some(json!({
                        "prompts": [{ "identifier": "main", "content": "AuditSystem" }],
                        "openai_max_context": 8192,
                        "openai_max_tokens": 512
                    })),
                    inline_messages: Some(vec![json!({
                        "name": "User",
                        "is_user": true,
                        "is_system": false,
                        "mes": "继续沿着林间小路前行，观察前方营地的动静。"
                    })]),
                    extra_world_books: vec![(scope, book.to_string())],
                    include_world_info: true,
                    evaluate_ejs: true,
                    max_context: Some(8192),
                    max_response_tokens: Some(512),
                    world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                    ..Default::default()
                })
                .await
                .map_err(|err| {
                    format!("functional blue-light ({label}) context_compiler failed: {err}")
                })?;

            let full_text = compiled_context_full_text(&compiled);
            let mandatory_block = extract_xml_tag_block(&full_text, "mandatory_constraints");
            let has_mandatory_tag = mandatory_block.is_some();
            let has_travel_log_in_mandatory =
                mandatory_block.is_some_and(|block| block.contains("【旅行日志】"));
            let scope_ok = has_mandatory_tag && has_travel_log_in_mandatory;
            all_scopes_ok &= scope_ok;

            scope_summaries.push(format!(
                "{label}(mandatory_tag={has_mandatory_tag}, has_travel_log={has_travel_log_in_mandatory}, ok={scope_ok})"
            ));
        }

        checks.push(SemanticsAuditCheckResult {
            id: "functional_blue_light_naming_and_scope_parity".to_string(),
            name: "Functional Blue-Light Naming & Scope Parity".to_string(),
            passed: all_scopes_ok,
            detail: scope_summaries.join(" | "),
        });
    }

    // -------------------------------------------------------------------------
    // Check 8: Native `use_probability=true, probability=0` suppression &
    //          Pass-0 constant blue-light `delay=10` immunity vs green-light
    //          `delay=10` blocking — CompilerLocal vs Legacy (Classic) parity.
    // -------------------------------------------------------------------------
    {
        let book = "audit_prob_zero_and_delay_parity";

        let mut prob_zero_green = make_audit_entry(
            book,
            1,
            "零概率绿灯陷阱",
            &["银门"],
            "银门零概率隐藏分支：PROB_ZERO_SHOULD_NOT_INJECT。",
        );
        prob_zero_green.use_probability = true;
        prob_zero_green.probability = 0;

        let mut delayed_blue = make_audit_entry(
            book,
            2,
            "银门常驻铭文",
            &[],
            "银门常驻蓝灯铭文：DELAYED_BLUE_LIGHT_PASS0。",
        );
        delayed_blue.constant = true;
        delayed_blue.delay = Some(10);

        let mut delayed_green = make_audit_entry(
            book,
            3,
            "延迟绿灯条目",
            &["银门"],
            "银门十回合后才解锁的秘密：DELAYED_GREEN_BLOCKED。",
        );
        delayed_green.delay = Some(10);

        harness
            .world_info_repo
            .replace_book_entries(
                book,
                vec![prob_zero_green, delayed_blue, delayed_green],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .map_err(|err| format!("semantics-audit seed prob/delay book failed: {err}"))?;

        let make_input = |mode: WorldInfoCompilerMode| CompileChatContextInput {
            inline_preset: Some(json!({
                "prompts": [{ "identifier": "main", "content": "AuditSystem" }],
                "openai_max_context": 8192,
                "openai_max_tokens": 512
            })),
            inline_messages: Some(vec![json!({
                "name": "User",
                "is_user": true,
                "is_system": false,
                "mes": "查看银门。"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            evaluate_ejs: true,
            max_context: Some(8192),
            max_response_tokens: Some(512),
            world_info_compiler_mode: Some(mode),
            ..Default::default()
        };

        let compiler_res = harness
            .context_compiler_service
            .compile_chat_context(make_input(WorldInfoCompilerMode::CompilerLocal))
            .await
            .map_err(|err| format!("prob/delay parity CompilerLocal compile failed: {err}"))?;
        let legacy_res = harness
            .context_compiler_service
            .compile_chat_context(make_input(WorldInfoCompilerMode::Legacy))
            .await
            .map_err(|err| format!("prob/delay parity Legacy compile failed: {err}"))?;

        let compiler_text = compiled_context_full_text(&compiler_res);
        let legacy_text = compiled_context_full_text(&legacy_res);

        let compiler_prob_zero_blocked = !compiler_text.contains("PROB_ZERO_SHOULD_NOT_INJECT");
        let compiler_delayed_green_blocked = !compiler_text.contains("DELAYED_GREEN_BLOCKED");
        let compiler_delayed_blue_present = compiler_text.contains("DELAYED_BLUE_LIGHT_PASS0");

        let legacy_prob_zero_blocked = !legacy_text.contains("PROB_ZERO_SHOULD_NOT_INJECT");
        let legacy_delayed_green_blocked = !legacy_text.contains("DELAYED_GREEN_BLOCKED");
        let legacy_delayed_blue_present = legacy_text.contains("DELAYED_BLUE_LIGHT_PASS0");

        let compiler_ok = compiler_prob_zero_blocked
            && compiler_delayed_green_blocked
            && compiler_delayed_blue_present;
        let legacy_ok =
            legacy_prob_zero_blocked && legacy_delayed_green_blocked && legacy_delayed_blue_present;
        let passed = compiler_ok && legacy_ok;

        checks.push(SemanticsAuditCheckResult {
            id: "native_probability_zero_and_constant_delay_parity".to_string(),
            name: "Native Probability=0 & Constant Delay Pass-0 Parity".to_string(),
            passed,
            detail: format!(
                "CompilerLocal(prob0_blocked={compiler_prob_zero_blocked}, green_delay_blocked={compiler_delayed_green_blocked}, blue_delay_pass0={compiler_delayed_blue_present}) | Legacy(prob0_blocked={legacy_prob_zero_blocked}, green_delay_blocked={legacy_delayed_green_blocked}, blue_delay_pass0={legacy_delayed_blue_present})"
            ),
        });
    }

    // -------------------------------------------------------------------------
    // Check 9: Automatic unit-level dense vector indexing (`wi_units:{book}`),
    //          tail-unit semantic recall on 3,500+ char unsectioned & sectioned
    //          entries (ZERO keyword/FTS overlap), and metadata-only hash invalidation.
    // -------------------------------------------------------------------------
    {
        let book = "audit_unit_auto_embed_tail";
        let unsectioned_filler = "港口北岸潮汐石阶与铁钟哨站每逢秋冬交替便由老匠人逐段检修油漆与铜铆钉，沿途商船水手会在石堤旁清点绳缆、锚链、帆布与木桶补给。".repeat(60);
        let unsectioned_content = format!(
            "{unsectioned_filler}\n\n石台底盘阴面刻有一道冰凉银色古符，载明逆转沙漏即可唤醒秘匣（TAIL_UNSECTIONED_SIGIL_907）。"
        );
        let sectioned_filler = "外廊花岗石柱与黄铜油灯每旬擦拭一次，值守学徒按时登记灯油消耗、换班名册与木梯修缮记录，沿街行人常于清晨听见塔顶铜钟报时。".repeat(20);
        let sectioned_content = format!(
            "## 一、外廊石柱\n{sectioned_filler}\n\n## 二、油灯维护\n{sectioned_filler}\n\n## 三、铜钟规制\n{sectioned_filler}\n\n## 四、幽室玄锁\n青铜秘匣唯独向低声诵咏「霜月照临」并出示黑曜环印者敞开（TAIL_SECTIONED_PASS_412）。"
        );

        assert!(
            unsectioned_content.chars().count() >= 3_500
                && sectioned_content.chars().count() >= 3_500
        );

        let mut unsec_entry = make_audit_entry(
            book,
            1,
            "北岸石堤杂记",
            &["不触发未分段键"],
            &unsectioned_content,
        );
        let sec_entry = make_audit_entry(
            book,
            2,
            "外廊维护规程",
            &["不触发分段键"],
            &sectioned_content,
        );

        harness
            .world_info_repo
            .replace_book_entries(
                book,
                vec![unsec_entry.clone(), sec_entry.clone()],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .map_err(|err| format!("semantics-audit seed check 9 failed: {err}"))?;

        // NO manual sync_book_vectors — automatic unit indexing must fire during planning!
        let unsec_query = "星尘祭坛的隐藏铭文写了什么？";
        let unsec_res = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: unsec_query.to_string(),
                    auto_vector_index_enabled: true,
                    vector_top_k: 32,
                    vector_min_score: 0.35,
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("check 9 unsectioned tail recall failed: {err}"))?;

        let sec_query = "深渊书库隐门密语如何触发？";
        let sec_res = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: sec_query.to_string(),
                    auto_vector_index_enabled: true,
                    vector_top_k: 32,
                    vector_min_score: 0.35,
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("check 9 sectioned tail recall failed: {err}"))?;

        let unit_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::default())
            .scope(&unit_vector_collection_id(book));
        let mut hashes_before = harness
            .wi_vector_repo
            .list_hashes(&unit_scope)
            .await
            .map_err(|err| format!("check 9 list_hashes before failed: {err}"))?;
        hashes_before.sort_unstable();

        // Edit ONLY comment + keys on Entry 1 (content byte-identical, keeping Entry 2 intact)
        // and verify unit vector hash invalidation cleanly replaces Entry 1's hashes.
        unsec_entry.comment = "北岸石堤补档·已修订".to_string();
        unsec_entry.keys = vec!["修订后不触发键".to_string()];
        harness
            .world_info_repo
            .replace_book_entries(
                book,
                vec![unsec_entry, sec_entry],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .map_err(|err| format!("check 9 metadata-only update failed: {err}"))?;

        let after_edit_res = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: unsec_query.to_string(),
                    auto_vector_index_enabled: true,
                    vector_top_k: 32,
                    vector_min_score: 0.35,
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("check 9 post-edit recall failed: {err}"))?;

        let mut hashes_after = harness
            .wi_vector_repo
            .list_hashes(&unit_scope)
            .await
            .map_err(|err| format!("check 9 list_hashes after failed: {err}"))?;
        hashes_after.sort_unstable();

        let auto_indexed_ok = !hashes_before.is_empty();
        let unsec_tail_ok = unsec_res.trace.unit_vector_hits_count > 0
            && unsec_res.brief.text.contains("TAIL_UNSECTIONED_SIGIL_907");
        let sec_tail_ok = sec_res.trace.unit_vector_hits_count > 0
            && sec_res.brief.text.contains("TAIL_SECTIONED_PASS_412");
        let hash_invalidated_ok = hashes_before != hashes_after
            && hashes_after.len() == hashes_before.len()
            && after_edit_res
                .brief
                .text
                .contains("TAIL_UNSECTIONED_SIGIL_907");
        let passed = auto_indexed_ok && unsec_tail_ok && sec_tail_ok && hash_invalidated_ok;

        checks.push(SemanticsAuditCheckResult {
            id: "unit_auto_embedding_and_tail_recall".to_string(),
            name: "Auto Unit-Vector Tail Recall & Metadata Hash Invalidation".to_string(),
            passed,
            detail: format!(
                "auto_indexed={} (units={}) | unsec_tail={unsec_tail_ok} (vec_hits={}) | sec_tail={sec_tail_ok} (vec_hits={}) | meta_hash_invalidated={hash_invalidated_ok}",
                auto_indexed_ok,
                hashes_before.len(),
                unsec_res.trace.unit_vector_hits_count,
                sec_res.trace.unit_vector_hits_count,
            ),
        });
    }

    // -------------------------------------------------------------------------
    // Check 10: Stepped post-filter expansion (`32 -> 96`) recovers rank-33
    //           valid entry buried under 32 `use_probability=true, probability=0` distractors.
    // -------------------------------------------------------------------------
    {
        let book = "audit_stepped_expansion_32";
        let mut entries = Vec::<WorldEntry>::with_capacity(33);
        for uid in 1..=32_i64 {
            let mut distractor = make_audit_entry(
                book,
                uid,
                &format!("翡翠星门干扰档案#{uid}"),
                &[&format!("绝不触发干扰键_{uid}")],
                &format!(
                    "翡翠星门校准密钥 翡翠星门校准密钥 干扰档案编号#{uid}：DISTRACTOR_PROB_ZERO_LEAK_{uid}。"
                ),
            );
            distractor.use_probability = true;
            distractor.probability = 0;
            entries.push(distractor);
        }

        let mut valid_rank33 = make_audit_entry(
            book,
            33,
            "北岸观测台调谐记录",
            &["绝不触发有效键_33"],
            "翠玉门扉调谐凭证：星港北岸观测台底层保存着一组石质调谐凭证，需按春分潮汐表依次旋转三枚铜环，方可解开暗礁通道封锁（RANK33_VALID_RECOVERED_777）。",
        );
        valid_rank33.use_probability = true;
        valid_rank33.probability = 100;
        entries.push(valid_rank33);

        harness
            .world_info_repo
            .replace_book_entries(book, entries, WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("semantics-audit seed check 10 failed: {err}"))?;

        let query = "翡翠星门校准密钥";
        let res = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                    user_input: query.to_string(),
                    auto_vector_index_enabled: true,
                    vector_top_k: 32,
                    vector_min_score: 0.35,
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("check 10 stepped expansion plan failed: {err}"))?;

        // Verify via direct Redb top-32 query that all 32 raw top hits were indeed the prob=0 distractors
        // (proving stepped post-filter expansion beyond top_k=32 was required to recover uid=33).
        let unit_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::default())
            .scope(&unit_vector_collection_id(book));
        let raw_query_vec = harness
            .embedding_service
            .embed_local(
                LocalEmbeddingModel::default(),
                vec![query.to_string()],
                true,
            )
            .await
            .map_err(|err| format!("check 10 embed query failed: {err}"))?
            .pop()
            .unwrap_or_default();
        let raw_top32 = harness
            .wi_vector_repo
            .query(&unit_scope, raw_query_vec, 32)
            .await
            .map_err(|err| format!("check 10 raw top32 query failed: {err}"))?;
        let raw_top32_missed_rank33 =
            raw_top32.len() == 32 && raw_top32.iter().all(|m| m.metadata.index != 33);

        let all_distractors_excluded = !res.brief.text.contains("DISTRACTOR_PROB_ZERO_LEAK_")
            && res.admitted_entry_keys.iter().all(|(_, uid)| *uid == 33);
        let rank33_recovered = res.brief.text.contains("RANK33_VALID_RECOVERED_777")
            && res.admitted_entry_keys.contains(&(book.to_string(), 33))
            && res.trace.unit_vector_hits_count >= 1;
        let passed = raw_top32_missed_rank33 && all_distractors_excluded && rank33_recovered;

        checks.push(SemanticsAuditCheckResult {
            id: "stepped_post_filter_expansion_32_distractors".to_string(),
            name: "Stepped Post-Filter Expansion Past 32 Prob=0 Distractors".to_string(),
            passed,
            detail: format!(
                "raw_top32_buried_rank33={raw_top32_missed_rank33} | distractors_excluded={all_distractors_excluded} | rank33_recovered={rank33_recovered} (unit_vec_hits={})",
                res.trace.unit_vector_hits_count,
            ),
        });
    }

    // Check 11: Unified `LocalEmbeddingModel` (`HarrierOss270M`) + Non-Blocking Chat Sync
    checks.push(Box::pin(audit_check_11_unified_harrier_model(&harness)).await?);

    // Check 12: Adaptive Agent 4-Hop Chain & Zero-Call Simple Turn
    let (check12, multihop_ctx) =
        Box::pin(audit_check_12_adaptive_agent_multihop(&harness)).await?;
    checks.push(check12);

    // Check 13: Adaptive Zero-Call Sufficiency Gate + Zero-Hit Semantic Rescue
    checks.push(Box::pin(audit_check_13_zero_call_and_zero_hit_rescue(&harness)).await?);

    // Check 14: Non-Blocking Background Vector Sync (<150ms Turn 1 -> Turn 2 Vector Hit)
    checks.push(Box::pin(audit_check_14_non_blocking_bg_vector_sync()).await?);

    // Check 15: Agent KV-Prefix Cache Byte-Stability + Token/Timeout Budget Caps
    checks.push(
        Box::pin(audit_check_15_kv_prefix_cache_and_budget_cap(
            &harness,
            &multihop_ctx,
        ))
        .await?,
    );

    // Check 16: Format-Agnostic Dependency Detection (5 formats) + Short-Reaction Gate (6 inputs)
    checks.push(
        Box::pin(audit_check_16_format_agnostic_dependency_and_short_reaction_gate(&harness))
            .await?,
    );

    // Check 17: Bracketless 4-Hop Chain through FULL ContextCompilerService::compile_chat_context
    checks.push(Box::pin(audit_check_17_chat_path_context_compiler_multihop_parity()).await?);

    // Check 18: Compile-Time Novel Alias & Fuzzy Local Closure Parity via Full ChatPath (0 Agent Calls)
    checks.push(Box::pin(audit_check_18_compile_time_alias_and_semantic_closure_parity()).await?);

    // Check 19: Length-Free Zero-Hit Knowledge-Gap Gate (Codex High 5-Input Matrix)
    checks.push(
        Box::pin(audit_check_19_length_free_zero_hit_knowledge_gap_gate(
            &harness,
        ))
        .await?,
    );

    // Check 20: V12 Polarity Negation, Obsolete & Conditional Gate + Anti-Overfitting Fresh Controls
    checks.push(
        Box::pin(audit_check_20_v12_polarity_negation_obsolete_and_conditional_gate()).await?,
    );

    // Check 21: V12 15-Unit Mega-Entry Unit Isolation & Unit-to-Unit Closure Precision
    checks.push(
        Box::pin(audit_check_21_v12_mega_entry_unit_isolation_and_unit_to_unit_precision()).await?,
    );

    // Check 22: V12 Shared-Global Character-Switch Multi-Scope Cache (0 Rebuilds on Return)
    checks.push(
        Box::pin(audit_check_22_v12_shared_global_character_switch_multi_scope_cache()).await?,
    );

    // Check 23: V13 Runtime Condition Evaluator (S10a-c) & Comma-Free Contrast (S10d)
    checks.push(
        Box::pin(audit_check_23_v13_runtime_condition_evaluator_and_comma_free_contrast()).await?,
    );

    let total_count = checks.len();
    let passed_count = checks.iter().filter(|c| c.passed).count();
    let all_passed = passed_count == total_count;

    Ok(SemanticsAuditReport {
        passed_count,
        total_count,
        all_passed,
        checks,
    })
}

struct DeterministicMultiHopMockAgent {
    u_dagger: String,
    u_ritual: String,
    u_bloodline: String,
    u_check: String,
    u_tavern: String,
    call_count: AtomicUsize,
}

#[async_trait]
impl WorldCompilerLlmClient for DeterministicMultiHopMockAgent {
    async fn complete(
        &self,
        request: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        let followup_joined: String = request
            .followup_messages
            .iter()
            .map(|(_, content)| content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let prompt = &request.user_prompt;
        let text = if prompt.contains("旧港口酒馆") {
            json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [self.u_tavern],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            })
            .to_string()
        } else if request.followup_messages.is_empty() {
            json!({
                "action": "tool_call",
                "read_unit_context": [self.u_dagger],
                "search_units": ["月蚀仪式"]
            })
            .to_string()
        } else if !followup_joined.contains("[FINAL STEP]")
            && !followup_joined.contains(&self.u_bloodline)
        {
            json!({
                "action": "tool_call",
                "read_unit_context": [self.u_ritual],
                "search_units": ["赤月血脉", "血脉觉醒检定"]
            })
            .to_string()
        } else {
            json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [self.u_dagger, self.u_ritual, self.u_bloodline],
                "selected_characters": [],
                "selected_skills": [self.u_check],
                "selected_references": [],
                "need_verbatim_spans": [self.u_dagger, self.u_ritual, self.u_bloodline, self.u_check],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            })
            .to_string()
        };

        Ok(CompilerLlmResponse {
            text,
            prompt_tokens: 180,
            completion_tokens: 60,
        })
    }
}

struct LateBoundWorldCompilerLlmClient {
    inner: OnceLock<Arc<dyn WorldCompilerLlmClient>>,
}

impl LateBoundWorldCompilerLlmClient {
    fn new() -> Self {
        Self {
            inner: OnceLock::new(),
        }
    }

    fn bind(&self, client: Arc<dyn WorldCompilerLlmClient>) {
        let _ = self.inner.set(client);
    }
}

#[async_trait]
impl WorldCompilerLlmClient for LateBoundWorldCompilerLlmClient {
    async fn complete(
        &self,
        request: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        let client = self.inner.get().ok_or_else(|| {
            ApplicationError::InternalError(
                "LateBoundWorldCompilerLlmClient called before bind()".to_string(),
            )
        })?;
        client.complete(request).await
    }
}

struct DelayedDocLocalEmbeddingRepo {
    delay: Duration,
    doc_calls_completed: Arc<AtomicUsize>,
}

#[async_trait]
impl LocalEmbeddingRepository for DelayedDocLocalEmbeddingRepo {
    async fn embed(&self, request: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        let is_query = request.is_query;
        if !is_query {
            tokio::time::sleep(self.delay).await;
        }
        let out = SemanticFeatureLocalEmbeddingRepo.embed(request).await?;
        if !is_query {
            self.doc_calls_completed.fetch_add(1, Ordering::SeqCst);
        }
        Ok(out)
    }
}

struct CountingGuardLlm(AtomicUsize);

#[async_trait]
impl WorldCompilerLlmClient for CountingGuardLlm {
    async fn complete(
        &self,
        _request: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(CompilerLlmResponse {
            text: r#"{"action":"finish","selected_world_facts":[]}"#.to_string(),
            prompt_tokens: 100,
            completion_tokens: 20,
        })
    }
}

async fn resolve_multihop_compiled_unit_ids(
    world_compiler_repo: &dyn WorldCompilerRepository,
    book_name: &str,
    label: &str,
) -> Result<(String, String, String, String, String), String> {
    let compiled_units = world_compiler_repo
        .list_compiled_units(&[book_name.to_string()])
        .await
        .map_err(|err| format!("{label} list_compiled_units failed: {err}"))?;
    let unit_id_for_uid = |target_uid: i64| -> Result<String, String> {
        compiled_units
            .iter()
            .find(|u| u.uid == target_uid)
            .map(|u| u.unit_id.clone())
            .ok_or_else(|| format!("{label} missing compiled unit for uid={target_uid}"))
    };
    Ok((
        unit_id_for_uid(1)?,
        unit_id_for_uid(2)?,
        unit_id_for_uid(3)?,
        unit_id_for_uid(4)?,
        unit_id_for_uid(5)?,
    ))
}

struct AuditMultiHopUnitIds {
    book_name: String,
    multihop_user_input: String,
    u_dagger: String,
    u_ritual: String,
    u_bloodline: String,
    u_check: String,
}

async fn audit_check_11_unified_harrier_model(
    harness: &SemanticsAuditHarness,
) -> Result<SemanticsAuditCheckResult, String> {
    let book = "audit_unified_harrier_model";
    let harrier_entry = make_audit_entry(
        book,
        1,
        "海岬瞭望塔规程",
        &["绝不匹配关键字_harrier"],
        "海岬白塔逢风暴点亮双色航灯，警示帆船绕行暗礁（HARRIER_UNIFIED_SIGNAL_808）。",
    );
    harness
        .world_info_repo
        .replace_book_entries(book, vec![harrier_entry], WorldBookReplaceMode::Upsert)
        .await
        .map_err(|err| format!("semantics-audit seed check 11 failed: {err}"))?;

    let harrier_settings = TauriTavernSettings {
        world_compiler: WorldCompilerSettings {
            mode: Some("compiler_local".to_string()),
            embedding_source: WorldCompilerEmbeddingSource::Local,
            local_embedding_model: LocalEmbeddingModel::HarrierOss270M.id().to_string(),
            auto_vector_index_enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    harness
        .settings_repository
        .save_tauritavern_settings(&harrier_settings)
        .await
        .map_err(|err| format!("check 11 save_tauritavern_settings failed: {err}"))?;

    let character_id = "AuditHarrierGM";
    let chat_file_name = "chat_c11_harrier.jsonl";
    let mut harrier_chat = Chat::new("User", character_id);
    harrier_chat.file_name = Some(chat_file_name.to_string());
    harrier_chat.add_message(ChatMessage::user("User", "极光灯塔的禁航信号规则是什么？"));
    harness
        .chat_repository
        .save(&harrier_chat)
        .await
        .map_err(|err| format!("check 11 save chat failed: {err}"))?;

    let make_harrier_input = || CompileChatContextInput {
        chat_ref: Some(AgentChatRef::Character {
            character_id: character_id.to_string(),
            file_name: chat_file_name.to_string(),
        }),
        stable_chat_id: "audit-c11-harrier".to_string(),
        inline_preset: Some(json!({
            "prompts": [{ "identifier": "main", "content": "AuditSystem" }],
            "openai_max_context": 8192,
            "openai_max_tokens": 512
        })),
        extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
        include_world_info: true,
        evaluate_ejs: true,
        read_only_preview: false,
        // Leave `world_info_compiler_mode: None` so native plugin mode from
        // `TauriTavernSettings.world_compiler.mode` is exercised end-to-end.
        world_info_compiler_mode: None,
        ..Default::default()
    };

    harness.embed_recorder.clear_calls();
    // Turn 1: live chat path uses `sync_unit_vectors_inline: false`, queueing non-blocking
    // Harrier background indexing instead of stalling chat TTFT.
    let compiled_turn1 = harness
        .context_compiler_service
        .compile_chat_context(make_harrier_input())
        .await
        .map_err(|err| format!("check 11 turn 1 compile_chat_context failed: {err}"))?;
    let turn1_diags = compiled_turn1
        .provenance
        .world_info_trace
        .as_ref()
        .map(|t| t.diagnostics.as_slice())
        .unwrap_or(&[]);
    let turn1_bg_queued = turn1_diags.iter().any(|d| {
        d.contains("embedding_model=microsoft/harrier-oss-v1-270m")
            && d.contains(&format!("bg_vec_sync=[{book}]"))
    });

    let harrier_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::HarrierOss270M)
        .scope(&unit_vector_collection_id(book));
    let qwen_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::Qwen3Embedding06B)
        .scope(&unit_vector_collection_id(book));

    // Wait briefly for the background Harrier vector sync queued by Turn 1 to finish.
    let mut harrier_hashes = Vec::new();
    for _ in 0..60 {
        harrier_hashes = harness
            .wi_vector_repo
            .list_hashes(&harrier_scope)
            .await
            .unwrap_or_default();
        if !harrier_hashes.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Turn 2: immediately recalls via Harrier unit-level vectors with zero Qwen calls.
    let compiled_turn2 = harness
        .context_compiler_service
        .compile_chat_context(make_harrier_input())
        .await
        .map_err(|err| format!("check 11 turn 2 compile_chat_context failed: {err}"))?;

    let calls = harness.embed_recorder.recorded_calls();
    let full_text = compiled_context_full_text(&compiled_turn2);
    let has_scene_brief_and_signal =
        full_text.contains("<scene_brief>") && full_text.contains("HARRIER_UNIFIED_SIGNAL_808");
    let has_doc_and_query_calls =
        calls.iter().any(|c| !c.is_query) && calls.iter().any(|c| c.is_query);
    let all_calls_harrier = !calls.is_empty()
        && calls
            .iter()
            .all(|c| c.model == LocalEmbeddingModel::HarrierOss270M);

    let qwen_hashes = harness
        .wi_vector_repo
        .list_hashes(&qwen_scope)
        .await
        .unwrap_or_default();
    let scope_isolated_ok = !harrier_hashes.is_empty() && qwen_hashes.is_empty();

    // Reset native settings cleanly after Check 11.
    let _ = harness
        .settings_repository
        .save_tauritavern_settings(&TauriTavernSettings::default())
        .await;

    let passed = turn1_bg_queued
        && has_scene_brief_and_signal
        && has_doc_and_query_calls
        && all_calls_harrier
        && scope_isolated_ok;
    Ok(SemanticsAuditCheckResult {
        id: "unified_local_embedding_model_config".to_string(),
        name: "Unified LocalEmbeddingModel (HarrierOss270M) + Non-Blocking Chat Sync".to_string(),
        passed,
        detail: format!(
            "turn1_bg_queued={turn1_bg_queued} | turn2_brief_recalled={has_scene_brief_and_signal} | doc+query_calls={has_doc_and_query_calls} (n={}) | all_harrier={all_calls_harrier} | redb(harrier={}, qwen={})",
            calls.len(),
            harrier_hashes.len(),
            qwen_hashes.len(),
        ),
    })
}

async fn audit_check_12_adaptive_agent_multihop(
    harness: &SemanticsAuditHarness,
) -> Result<(SemanticsAuditCheckResult, AuditMultiHopUnitIds), String> {
    let multihop_fixture = build_multihop_rp_chain_fixture();
    harness
        .world_info_repo
        .replace_book_entries(
            &multihop_fixture.book_name,
            multihop_fixture.entries.clone(),
            WorldBookReplaceMode::Upsert,
        )
        .await
        .map_err(|err| format!("semantics-audit seed check 12 failed: {err}"))?;

    harness
        .world_compiler_service
        .compile_books(
            std::slice::from_ref(&multihop_fixture.book_name),
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .map_err(|err| format!("check 12 compile_books failed: {err}"))?;

    let (u_dagger_id, u_ritual_id, u_bloodline_id, u_check_id, u_tavern_id) =
        resolve_multihop_compiled_unit_ids(
            harness.world_compiler_repo.as_ref(),
            &multihop_fixture.book_name,
            "check 12",
        )
        .await?;

    let mock_agent = DeterministicMultiHopMockAgent {
        u_dagger: u_dagger_id.clone(),
        u_ritual: u_ritual_id.clone(),
        u_bloodline: u_bloodline_id.clone(),
        u_check: u_check_id.clone(),
        u_tavern: u_tavern_id,
        call_count: AtomicUsize::new(0),
    };

    // (a) With compiled semantic dependency graph (unconditional 4-hop chain): Local Bounded
    //     Dependency Closure resolves ALL 4 hops deterministically with 0 Agent calls.
    let uncond_fixture = build_unconditional_multihop_chain_fixture_with_book_and_hop1_ref(
        "audit_multihop_unconditional_closure",
        "唤醒【月蚀仪式】",
    );
    harness
        .world_info_repo
        .replace_book_entries(
            &uncond_fixture.book_name,
            uncond_fixture.entries.clone(),
            WorldBookReplaceMode::Upsert,
        )
        .await
        .map_err(|err| format!("semantics-audit seed check 12a unconditional failed: {err}"))?;
    harness
        .world_compiler_service
        .compile_books(
            std::slice::from_ref(&uncond_fixture.book_name),
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .map_err(|err| format!("check 12a unconditional compile_books failed: {err}"))?;

    let closure_local_res = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, uncond_fixture.book_name.clone())],
                user_input: uncond_fixture.multihop_user_input.clone(),
                use_llm_reconstructor: false,
                adaptive_retrieval_agent_enabled: false,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|err| format!("check 12 closure local plan failed: {err}"))?;
    let closure_local_4hops_ok = closure_local_res.trace.dependency_closure_hops >= 3
        && closure_local_res.trace.dependency_closure_entries_added >= 3
        && closure_local_res.brief.text.contains("HOP1_SILVER_DAGGER")
        && closure_local_res.brief.text.contains("HOP2_ECLIPSE_RITUAL")
        && closure_local_res
            .brief
            .text
            .contains("HOP3_CRIMSON_BLOODLINE")
        && closure_local_res.brief.text.contains("2d6 + 意志 >= 9")
        && closure_local_res.brief.text.contains("红月狂化");

    // (b) When semantic graph edges are absent/unlinked (simulating runtime uncertainty where the
    //     graph state is complete for the current revision/scope yet carries 0 edges), Adaptive
    //     Multi-Step Retrieval Agent (default max_steps = 3) discovers & injects all 4 hops.
    let book_meta = harness
        .world_info_repo
        .get_world_book_meta(&multihop_fixture.book_name)
        .await
        .map_err(|err| format!("check 12 get_world_book_meta failed: {err}"))?;
    let book_rev = book_meta.map(|m| m.revision).unwrap_or(0);
    let existing_profile = harness
        .world_compiler_repo
        .list_book_graph_states(std::slice::from_ref(&multihop_fixture.book_name))
        .await
        .map_err(|err| format!("check 12 list_book_graph_states failed: {err}"))?
        .into_iter()
        .next()
        .map(|s| s.vector_linked_model_profile)
        .unwrap_or_default();
    harness
        .world_compiler_repo
        .replace_book_semantic_graph_with_state(
            &multihop_fixture.book_name,
            Some(book_rev),
            None,
            Vec::new(),
            Vec::new(),
            tt_domain::models::world_info::compiler::CompiledBookGraphState {
                book_name: multihop_fixture.book_name.clone(),
                book_revision: book_rev,
                graph_generation: 0,
                graph_fingerprint: "audit-unlinked-simulated".to_string(),
                scope_books: vec![multihop_fixture.book_name.clone()],
                vector_linked_model_profile: existing_profile,
                completed_at_ms: 1_700_000_000_000,
            },
        )
        .await
        .map_err(|err| format!("check 12 clear semantic graph failed: {err}"))?;

    let unlinked_local_res = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(
                    WorldBookScope::Character,
                    multihop_fixture.book_name.clone(),
                )],
                user_input: multihop_fixture.multihop_user_input.clone(),
                use_llm_reconstructor: false,
                adaptive_retrieval_agent_enabled: false,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|err| format!("check 12 unlinked local plan failed: {err}"))?;
    let local_hits_hop1 = unlinked_local_res.brief.text.contains("滴血银匕");
    let local_misses_hop4 = !unlinked_local_res.brief.text.contains("2d6 + 意志 >= 9")
        && !unlinked_local_res.brief.text.contains("红月狂化");

    let agent_res = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(
                    WorldBookScope::Character,
                    multihop_fixture.book_name.clone(),
                )],
                user_input: multihop_fixture.multihop_user_input.clone(),
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            Some(&mock_agent),
        )
        .await
        .map_err(|err| format!("check 12 adaptive agent plan failed: {err}"))?;
    let agent_telemetry_ok = agent_res.trace.agent_steps_used >= 2
        && agent_res.trace.agent_tool_calls >= 2
        && agent_res.trace.agent_units_discovered >= 2;
    let agent_all_4_hops_ok = agent_res.brief.text.contains("HOP1_SILVER_DAGGER")
        && agent_res.brief.text.contains("HOP2_ECLIPSE_RITUAL")
        && agent_res.brief.text.contains("HOP3_CRIMSON_BLOODLINE")
        && agent_res.brief.text.contains("2d6 + 意志 >= 9")
        && agent_res.brief.text.contains("红月狂化");

    // (c) Simple 1-hop tavern turn with same Agent config: True Zero-Call Sufficiency Gate
    //     skips the Agent completely (`agent_steps_used == 0`, `agent_skipped_sufficient == true`,
    //     `reconstructor_tokens == 0`, 0 LLM client invocations).
    mock_agent.call_count.store(0, Ordering::SeqCst);
    let simple_res = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(
                    WorldBookScope::Character,
                    multihop_fixture.book_name.clone(),
                )],
                user_input: multihop_fixture.simple_user_input.clone(),
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            Some(&mock_agent),
        )
        .await
        .map_err(|err| format!("check 12 simple 1-hop agent plan failed: {err}"))?;
    let simple_llm_calls = mock_agent.call_count.load(Ordering::SeqCst);
    let simple_recon_tokens = simple_res
        .trace
        .reconstructor_prompt_tokens
        .saturating_add(simple_res.trace.reconstructor_completion_tokens);
    let simple_zero_call_ok = simple_llm_calls == 0
        && simple_res.trace.agent_steps_used == 0
        && simple_res.trace.agent_skipped_sufficient
        && simple_res.trace.agent_tool_calls == 0
        && simple_recon_tokens == 0
        && simple_res
            .brief
            .text
            .contains(multihop_fixture.simple_marker);

    let passed = closure_local_4hops_ok
        && local_hits_hop1
        && local_misses_hop4
        && agent_telemetry_ok
        && agent_all_4_hops_ok
        && simple_zero_call_ok;
    let result = SemanticsAuditCheckResult {
        id: "adaptive_agent_multihop_rp_chain".to_string(),
        name: "Local Closure + Unlinked Agent 4-Hop & Zero-Call Simple Turn".to_string(),
        passed,
        detail: format!(
            "closure_local(hops={}, added={}, all4={closure_local_4hops_ok}) | unlinked_local(hop1={local_hits_hop1}, misses_hop4={local_misses_hop4}) | agent(steps={}, tools={}, discovered={}, all4hops={agent_all_4_hops_ok}) | simple(llm_calls={simple_llm_calls}, skipped={}, ok={simple_zero_call_ok})",
            closure_local_res.trace.dependency_closure_hops,
            closure_local_res.trace.dependency_closure_entries_added,
            agent_res.trace.agent_steps_used,
            agent_res.trace.agent_tool_calls,
            agent_res.trace.agent_units_discovered,
            simple_res.trace.agent_skipped_sufficient,
        ),
    };
    let ctx = AuditMultiHopUnitIds {
        book_name: multihop_fixture.book_name,
        multihop_user_input: multihop_fixture.multihop_user_input,
        u_dagger: u_dagger_id,
        u_ritual: u_ritual_id,
        u_bloodline: u_bloodline_id,
        u_check: u_check_id,
    };
    Ok((result, ctx))
}

async fn audit_check_13_zero_call_and_zero_hit_rescue(
    harness: &SemanticsAuditHarness,
) -> Result<SemanticsAuditCheckResult, String> {
    // Part A: Routine grounded 1-entry turn -> 0 LLM calls.
    let routine_book = "audit_zero_call_routine";
    let teashop_entry = make_audit_entry(
        routine_book,
        1,
        "雾港老茶铺",
        &["老茶铺", "姜茶"],
        "【雾港老茶铺】雾港石桥北侧的木檐小茶铺，老板常年供应驱寒红糖姜茶，每壶售价 2 枚铜币（ROUTINE_TEASHOP_FACT_13A）。",
    );
    harness
        .world_info_repo
        .replace_book_entries(
            routine_book,
            vec![teashop_entry],
            WorldBookReplaceMode::Upsert,
        )
        .await
        .map_err(|err| format!("semantics-audit seed check 13A failed: {err}"))?;

    let guard_llm = CountingGuardLlm(AtomicUsize::new(0));
    let res_a = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, routine_book.to_string())],
                user_input: "我走进雾港老茶铺，点了一壶热乎乎的姜茶。".to_string(),
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            Some(&guard_llm),
        )
        .await
        .map_err(|err| format!("check 13A plan failed: {err}"))?;
    let part_a_calls = guard_llm.0.load(Ordering::SeqCst);
    let part_a_ok = part_a_calls == 0
        && res_a.trace.agent_steps_used == 0
        && res_a.trace.agent_skipped_sufficient
        && res_a.trace.reconstructor_prompt_tokens == 0
        && res_a.trace.reconstructor_completion_tokens == 0
        && res_a.brief.text.contains("ROUTINE_TEASHOP_FACT_13A");

    // Part B: Zero-keyword-overlap implicit query -> Zero-Hit Rescue wakes Agent.
    let rescue_fixture = build_zero_keyword_blind_rescue_fixture();
    harness
        .world_info_repo
        .replace_book_entries(
            &rescue_fixture.book_name,
            rescue_fixture.entries.clone(),
            WorldBookReplaceMode::Upsert,
        )
        .await
        .map_err(|err| format!("semantics-audit seed check 13B failed: {err}"))?;
    harness
        .world_compiler_service
        .compile_books(
            std::slice::from_ref(&rescue_fixture.book_name),
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .map_err(|err| format!("check 13B compile_books failed: {err}"))?;

    let rescue_units = harness
        .world_compiler_repo
        .list_compiled_units(std::slice::from_ref(&rescue_fixture.book_name))
        .await
        .map_err(|err| format!("check 13B list_compiled_units failed: {err}"))?;
    let target_unit_ids: Vec<String> = rescue_units
        .iter()
        .filter(|u| u.uid == rescue_fixture.target_uid)
        .map(|u| u.unit_id.clone())
        .collect();

    let local_b = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, rescue_fixture.book_name.clone())],
                user_input: "我想把黑币投入雨夜泉底许愿会有什么后果".to_string(),
                use_llm_reconstructor: false,
                adaptive_retrieval_agent_enabled: false,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|err| format!("check 13B local plan failed: {err}"))?;
    let local_b_zero_hits = !local_b.brief.text.contains(rescue_fixture.verbatim_marker)
        && local_b.admitted_entry_keys.is_empty();

    struct ZeroHitRescueMockAgent {
        target_unit_ids: Vec<String>,
    }
    #[async_trait]
    impl WorldCompilerLlmClient for ZeroHitRescueMockAgent {
        async fn complete(
            &self,
            request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            let text = if request.followup_messages.is_empty() {
                json!({
                    "action": "tool_call",
                    "read_unit_context": [],
                    "search_units": ["黑蚀泉眼", "祈愿反噬"]
                })
                .to_string()
            } else {
                let obs: String = request
                    .followup_messages
                    .iter()
                    .map(|(_, c)| c.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let discovered: Vec<String> = self
                    .target_unit_ids
                    .iter()
                    .filter(|id| obs.contains(id.as_str()))
                    .cloned()
                    .collect();
                json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": discovered,
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": discovered,
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                })
                .to_string()
            };
            Ok(CompilerLlmResponse {
                text,
                prompt_tokens: 160,
                completion_tokens: 50,
            })
        }
    }
    let rescue_agent = ZeroHitRescueMockAgent { target_unit_ids };
    let res_b = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, rescue_fixture.book_name.clone())],
                user_input: "我想把黑币投入雨夜泉底许愿会有什么后果".to_string(),
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            Some(&rescue_agent),
        )
        .await
        .map_err(|err| format!("check 13B rescue agent plan failed: {err}"))?;
    let part_b_ok = local_b_zero_hits
        && res_b.trace.agent_zero_hit_rescue
        && res_b.trace.agent_steps_used >= 2
        && res_b.trace.agent_tool_calls >= 1
        && res_b.trace.agent_units_discovered >= 1
        && res_b.brief.text.contains(rescue_fixture.verbatim_marker)
        && res_b.brief.text.contains("2d6 + 冷静 >= 10")
        && res_b.brief.text.contains("纯白银铃");

    let passed = part_a_ok && part_b_ok;
    Ok(SemanticsAuditCheckResult {
        id: "adaptive_zero_call_and_zero_hit_rescue".to_string(),
        name: "Zero-Call Sufficiency Gate & Zero-Hit Semantic Rescue".to_string(),
        passed,
        detail: format!(
            "partA(calls={part_a_calls}, skipped={}, ok={part_a_ok}) | partB(local_zero={local_b_zero_hits}, rescue={}, steps={}, tools={}, discovered={}, ok={part_b_ok})",
            res_a.trace.agent_skipped_sufficient,
            res_b.trace.agent_zero_hit_rescue,
            res_b.trace.agent_steps_used,
            res_b.trace.agent_tool_calls,
            res_b.trace.agent_units_discovered,
        ),
    })
}

async fn audit_check_14_non_blocking_bg_vector_sync() -> Result<SemanticsAuditCheckResult, String> {
    let bg_temp = tempfile::Builder::new()
        .prefix("tt-audit-bg-vec-sync-")
        .tempdir()
        .map_err(|err| format!("check 14 tempdir failed: {err}"))?;
    let bg_vec_dir = bg_temp.path().join("vectors");
    fs::create_dir_all(&bg_vec_dir).map_err(|err| format!("check 14 vectors dir failed: {err}"))?;
    let bg_lib = SqliteLibrary::open(bg_temp.path())
        .map_err(|err| format!("check 14 sqlite open failed: {err}"))?;
    let bg_wi_repo: Arc<dyn WorldInfoRepository> = Arc::new(SqliteWorldInfoRepository::new(
        Arc::clone(&bg_lib),
        Arc::default(),
        COMMIT_FRAME_BYTES,
    ));
    let bg_wc_repo: Arc<dyn WorldCompilerRepository> =
        Arc::new(SqliteWorldCompilerRepository::new(Arc::clone(&bg_lib)));
    let bg_secret_repo: Arc<dyn SecretRepository> =
        Arc::new(SqliteSecretRepository::new(Arc::clone(&bg_lib)));
    let bg_vector_store = Arc::new(RedbVectorStore::with_cache_size(
        bg_vec_dir.join("vectors.redb"),
        4 * 1024 * 1024,
    ));
    let bg_vector_repo: Arc<dyn VectorRepository> =
        Arc::new(bg_vector_store.namespaced("worldinfo"));
    let doc_calls_completed = Arc::new(AtomicUsize::new(0));
    let delayed_embed: Arc<dyn LocalEmbeddingRepository> = Arc::new(DelayedDocLocalEmbeddingRepo {
        delay: Duration::from_millis(250),
        doc_calls_completed: Arc::clone(&doc_calls_completed),
    });
    let bg_embed_service = Arc::new(EmbeddingService::new(
        Arc::new(EvalNoopRemoteEmbeddingRepo),
        delayed_embed,
        bg_secret_repo,
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
            .map_err(|err| format!("check 14 ios policy failed: {err}"))?,
    ));
    let bg_compiler = Arc::new(
        WorldCompilerService::new(bg_wi_repo.clone(), bg_wc_repo)
            .with_vector_recall(bg_vector_repo.clone(), bg_embed_service),
    );

    let book = "audit_bg_vec_sync";
    let bg_entry = make_audit_entry(
        book,
        1,
        "海岬瞭望塔规程",
        &["绝不匹配背景同步键_14"],
        "海岬白塔逢风暴点亮双色航灯，警示帆船绕行暗礁（BG_VEC_SYNC_SIGNAL_14）。",
    );
    bg_wi_repo
        .replace_book_entries(book, vec![bg_entry], WorldBookReplaceMode::Upsert)
        .await
        .map_err(|err| format!("check 14 seed failed: {err}"))?;

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, book.to_string())],
        user_input: "极光灯塔的禁航信号规则是什么？".to_string(),
        auto_vector_index_enabled: true,
        sync_unit_vectors_inline: false,
        ..Default::default()
    };

    // Turn 1: MUST NOT stall on the 250ms doc embedder!
    let t1_start = Instant::now();
    let res1 = bg_compiler
        .plan_world_context(&req, None)
        .await
        .map_err(|err| format!("check 14 turn 1 failed: {err}"))?;
    let turn1_ms = t1_start.elapsed().as_millis() as u64;
    let turn1_fast = turn1_ms < 150;
    let turn1_queued = res1
        .trace
        .background_vector_sync_queued
        .iter()
        .any(|b| b == book);

    // Wait for the background sync task (250ms embed + Redb write) to complete.
    let unit_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::default())
        .scope(&unit_vector_collection_id(book));
    let mut synced_hashes = Vec::new();
    for _ in 0..80 {
        if doc_calls_completed.load(Ordering::SeqCst) > 0 {
            synced_hashes = bg_vector_repo
                .list_hashes(&unit_scope)
                .await
                .unwrap_or_default();
            if !synced_hashes.is_empty() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Turn 2: immediately hits unit-level vectors without re-queuing background sync.
    let res2 = bg_compiler
        .plan_world_context(&req, None)
        .await
        .map_err(|err| format!("check 14 turn 2 failed: {err}"))?;
    let turn2_hit_vec = res2.trace.unit_vector_hits_count > 0
        && res2.brief.text.contains("BG_VEC_SYNC_SIGNAL_14")
        && res2.trace.background_vector_sync_queued.is_empty();

    let passed = turn1_fast && turn1_queued && !synced_hashes.is_empty() && turn2_hit_vec;
    Ok(SemanticsAuditCheckResult {
        id: "non_blocking_background_vector_sync".to_string(),
        name: "Non-Blocking Background Vector Sync (<150ms Turn 1 -> Turn 2 Hit)".to_string(),
        passed,
        detail: format!(
            "turn1_ms={turn1_ms} (<150={turn1_fast}) | queued={turn1_queued} | bg_synced_hashes={} | turn2_vec_hits={} | turn2_recalled={}",
            synced_hashes.len(),
            res2.trace.unit_vector_hits_count,
            res2.brief.text.contains("BG_VEC_SYNC_SIGNAL_14"),
        ),
    })
}

async fn audit_check_15_kv_prefix_cache_and_budget_cap(
    harness: &SemanticsAuditHarness,
    mh: &AuditMultiHopUnitIds,
) -> Result<SemanticsAuditCheckResult, String> {
    struct RecordingMultiStepMockAgent {
        u_dagger: String,
        u_ritual: String,
        u_bloodline: String,
        u_check: String,
        recorded: StdMutex<Vec<CompilerLlmRequest>>,
    }

    #[async_trait]
    impl WorldCompilerLlmClient for RecordingMultiStepMockAgent {
        async fn complete(
            &self,
            request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            let followup_len = request.followup_messages.len();
            self.recorded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(request);

            let (text, p_tok, c_tok) = if followup_len == 0 {
                (
                    json!({
                        "action": "tool_call",
                        "read_unit_context": [self.u_dagger],
                        "search_units": ["月蚀仪式"]
                    })
                    .to_string(),
                    300,
                    80,
                )
            } else if followup_len == 2 {
                (
                    json!({
                        "action": "tool_call",
                        "read_unit_context": [self.u_ritual],
                        "search_units": ["赤月血脉", "血脉觉醒检定"]
                    })
                    .to_string(),
                    420,
                    90,
                )
            } else {
                (
                    json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": [self.u_dagger, self.u_ritual, self.u_bloodline],
                        "selected_characters": [],
                        "selected_skills": [self.u_check],
                        "selected_references": [],
                        "need_verbatim_spans": [self.u_dagger, self.u_ritual, self.u_bloodline, self.u_check],
                        "lookup_queries": [],
                        "synthesized_craft_and_rules": null
                    })
                    .to_string(),
                    550,
                    110,
                )
            };

            Ok(CompilerLlmResponse {
                text,
                prompt_tokens: p_tok,
                completion_tokens: c_tok,
            })
        }
    }

    let kv_mock = RecordingMultiStepMockAgent {
        u_dagger: mh.u_dagger.clone(),
        u_ritual: mh.u_ritual.clone(),
        u_bloodline: mh.u_bloodline.clone(),
        u_check: mh.u_check.clone(),
        recorded: StdMutex::new(Vec::new()),
    };
    let kv_res = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, mh.book_name.clone())],
                user_input: mh.multihop_user_input.clone(),
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                agent_max_total_tokens: 12_000,
                agent_timeout_ms: 12_000,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            Some(&kv_mock),
        )
        .await
        .map_err(|err| format!("check 15A kv-prefix plan failed: {err}"))?;

    let reqs = kv_mock
        .recorded
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let kv_prefix_stable = reqs.len() == 3
        && reqs[0].system_prompt == reqs[1].system_prompt
        && reqs[1].system_prompt == reqs[2].system_prompt
        && reqs[0].user_prompt == reqs[1].user_prompt
        && reqs[1].user_prompt == reqs[2].user_prompt
        && reqs[0].followup_messages.is_empty()
        && reqs[1].followup_messages.len() == 2
        && reqs[1].followup_messages[0].0 == "assistant"
        && reqs[1].followup_messages[1].0 == "user"
        && reqs[2].followup_messages.len() == 4
        && reqs[2].followup_messages[..2] == reqs[1].followup_messages[..2]
        && reqs[2].followup_messages[2].0 == "assistant"
        && reqs[2].followup_messages[3].0 == "user"
        && kv_res.brief.text.contains("2d6 + 意志 >= 9");

    // Part B1: Hard cumulative token budget cap (`agent_max_total_tokens = 2_600`).
    struct TokenHungryStepMockAgent {
        u_dagger: String,
    }
    #[async_trait]
    impl WorldCompilerLlmClient for TokenHungryStepMockAgent {
        async fn complete(
            &self,
            _request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            Ok(CompilerLlmResponse {
                text: json!({
                    "action": "tool_call",
                    "read_unit_context": [self.u_dagger],
                    "search_units": ["月蚀仪式"]
                })
                .to_string(),
                prompt_tokens: 2_300,
                completion_tokens: 400,
            })
        }
    }
    let tok_cap_mock = TokenHungryStepMockAgent {
        u_dagger: mh.u_dagger.clone(),
    };
    let tok_cap_res = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, mh.book_name.clone())],
                user_input: mh.multihop_user_input.clone(),
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                agent_max_total_tokens: 2_600,
                agent_timeout_ms: 12_000,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            Some(&tok_cap_mock),
        )
        .await
        .map_err(|err| format!("check 15B1 token cap plan failed: {err}"))?;
    let token_cap_ok = tok_cap_res.trace.agent_budget_capped
        && tok_cap_res.trace.agent_steps_used == 1
        && tok_cap_res.brief.text.contains("滴血银匕");

    // Part B2: Hard wall-clock timeout budget cap (`agent_timeout_ms = 2_000`).
    struct SlowTimeoutMockAgent;
    #[async_trait]
    impl WorldCompilerLlmClient for SlowTimeoutMockAgent {
        async fn complete(
            &self,
            _request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            tokio::time::sleep(Duration::from_millis(2_150)).await;
            Ok(CompilerLlmResponse {
                text: r#"{"action":"finish","selected_world_facts":[]}"#.to_string(),
                prompt_tokens: 100,
                completion_tokens: 20,
            })
        }
    }
    let timeout_res = harness
        .world_compiler_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, mh.book_name.clone())],
                user_input: mh.multihop_user_input.clone(),
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                agent_max_total_tokens: 12_000,
                agent_timeout_ms: 2_000,
                auto_vector_index_enabled: true,
                ..Default::default()
            },
            Some(&SlowTimeoutMockAgent),
        )
        .await
        .map_err(|err| format!("check 15B2 timeout cap plan failed: {err}"))?;
    let timeout_cap_ok =
        timeout_res.trace.agent_budget_capped && timeout_res.brief.text.contains("滴血银匕");

    let passed = kv_prefix_stable && token_cap_ok && timeout_cap_ok;
    Ok(SemanticsAuditCheckResult {
        id: "agent_kv_prefix_cache_and_budget_cap".to_string(),
        name: "Agent KV-Prefix Cache Byte-Stability & Token/Timeout Caps".to_string(),
        passed,
        detail: format!(
            "kv_prefix_stable={kv_prefix_stable} (steps={}) | token_cap_ok={token_cap_ok} (capped={}, steps={}) | timeout_cap_ok={timeout_cap_ok} (capped={}, reason={:?})",
            reqs.len(),
            tok_cap_res.trace.agent_budget_capped,
            tok_cap_res.trace.agent_steps_used,
            timeout_res.trace.agent_budget_capped,
            timeout_res.trace.agent_skip_reason,
        ),
    })
}

async fn audit_check_16_format_agnostic_dependency_and_short_reaction_gate(
    harness: &SemanticsAuditHarness,
) -> Result<SemanticsAuditCheckResult, String> {
    const HOP1_REF_FORMATS: &[(&str, &str)] = &[
        ("cjk_lenticular", "唤醒【月蚀仪式】"),
        ("bracketless_plain", "唤醒月蚀仪式"),
        ("cjk_guillemet", "唤醒《月蚀仪式》"),
        ("cjk_corner", "唤醒「月蚀仪式」"),
        ("ascii_square", "唤醒[月蚀仪式]"),
    ];
    const SHORT_REACTION_INPUTS: &[&str] = &[
        "嗯",
        "继续",
        "我点头",
        "我点点头",
        "我笑了笑。",
        "我看着窗外的云。",
    ];

    let mut format_passed = 0usize;
    let mut format_failures = Vec::<String>::new();
    let mut bracketless_book_name = String::new();

    for &(tag, hop1_ref) in HOP1_REF_FORMATS {
        let book_name = format!("audit_c16_dep_{tag}");
        if tag == "bracketless_plain" {
            bracketless_book_name = book_name.clone();
        }
        let fixture =
            build_unconditional_multihop_chain_fixture_with_book_and_hop1_ref(&book_name, hop1_ref);
        harness
            .world_info_repo
            .replace_book_entries(
                &fixture.book_name,
                fixture.entries.clone(),
                WorldBookReplaceMode::Upsert,
            )
            .await
            .map_err(|err| format!("check 16 seed '{tag}' failed: {err}"))?;
        harness
            .world_compiler_service
            .compile_books(
                std::slice::from_ref(&fixture.book_name),
                &CompileBooksOptions::default(),
                None,
            )
            .await
            .map_err(|err| format!("check 16 compile '{tag}' failed: {err}"))?;

        let (u_dagger, u_ritual, u_bloodline, u_check, u_tavern) =
            resolve_multihop_compiled_unit_ids(
                harness.world_compiler_repo.as_ref(),
                &fixture.book_name,
                &format!("check 16 ({tag})"),
            )
            .await?;
        let mock_agent = DeterministicMultiHopMockAgent {
            u_dagger,
            u_ritual,
            u_bloodline,
            u_check,
            u_tavern,
            call_count: AtomicUsize::new(0),
        };
        let res = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, fixture.book_name.clone())],
                    user_input: fixture.multihop_user_input.clone(),
                    use_llm_reconstructor: true,
                    adaptive_retrieval_agent_enabled: true,
                    agent_max_steps: 3,
                    auto_vector_index_enabled: true,
                    ..Default::default()
                },
                Some(&mock_agent),
            )
            .await
            .map_err(|err| format!("check 16 plan '{tag}' failed: {err}"))?;

        let (recalled_hops, _, _, _, _, _) = score_multihop_context(&res.brief.text, &fixture);
        let calls = mock_agent.call_count.load(Ordering::SeqCst);
        // Compiled semantic dependency closure now resolves ALL 5 formats deterministically
        // with 0 Agent calls and 4/4 hops recalled!
        let ok = res.trace.agent_skipped_sufficient
            && res.trace.agent_skip_reason.as_deref() == Some("local_dependency_closure_complete")
            && res.trace.dependency_closure_hops >= 3
            && res.trace.agent_steps_used == 0
            && calls == 0
            && recalled_hops == 4;
        if ok {
            format_passed += 1;
        } else {
            format_failures.push(format!(
                "{tag}(skipped={},reason={:?},closure_hops={},steps={},calls={},hops={recalled_hops}/4)",
                res.trace.agent_skipped_sufficient,
                res.trace.agent_skip_reason,
                res.trace.dependency_closure_hops,
                res.trace.agent_steps_used,
                calls
            ));
        }
    }

    let mut short_passed = 0usize;
    let mut short_failures = Vec::<String>::new();
    let guard_llm = CountingGuardLlm(AtomicUsize::new(0));
    for &short_input in SHORT_REACTION_INPUTS {
        guard_llm.0.store(0, Ordering::SeqCst);
        let res = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, bracketless_book_name.clone())],
                    user_input: short_input.to_string(),
                    use_llm_reconstructor: true,
                    adaptive_retrieval_agent_enabled: true,
                    agent_max_steps: 3,
                    auto_vector_index_enabled: true,
                    ..Default::default()
                },
                Some(&guard_llm),
            )
            .await
            .map_err(|err| format!("check 16 short input '{short_input}' failed: {err}"))?;
        let calls = guard_llm.0.load(Ordering::SeqCst);
        let ok = calls == 0 && res.trace.agent_steps_used == 0 && !res.trace.agent_zero_hit_rescue;
        if ok {
            short_passed += 1;
        } else {
            short_failures.push(format!(
                "'{short_input}'(calls={calls},steps={},rescue={})",
                res.trace.agent_steps_used, res.trace.agent_zero_hit_rescue
            ));
        }
    }

    let passed =
        format_passed == HOP1_REF_FORMATS.len() && short_passed == SHORT_REACTION_INPUTS.len();
    let detail = if passed {
        format!(
            "formats={format_passed}/{} all 0-call local closure & recalled 4/4 hops | short_inputs={short_passed}/{} all 0 Agent calls & rescue=false",
            HOP1_REF_FORMATS.len(),
            SHORT_REACTION_INPUTS.len()
        )
    } else {
        format!(
            "formats={format_passed}/{} (fail=[{}]) | short_inputs={short_passed}/{} (fail=[{}])",
            HOP1_REF_FORMATS.len(),
            format_failures.join(", "),
            SHORT_REACTION_INPUTS.len(),
            short_failures.join(", ")
        )
    };

    Ok(SemanticsAuditCheckResult {
        id: "format_agnostic_dependency_and_short_reaction_gate".to_string(),
        name: "Format-Agnostic Dependency (5 Formats) & Short-Reaction Gate (6 Inputs)".to_string(),
        passed,
        detail,
    })
}

async fn audit_check_17_chat_path_context_compiler_multihop_parity()
-> Result<SemanticsAuditCheckResult, String> {
    let fixture = build_unconditional_multihop_chain_fixture_with_book_and_hop1_ref(
        "audit_c17_bracketless_chat_path",
        "唤醒月蚀仪式",
    );
    let bracketless_ok = !fixture
        .entries
        .iter()
        .any(|e| e.content.contains('【') || e.content.contains('】'));

    struct GatedDocLocalEmbeddingRepo {
        release_rx: tokio::sync::watch::Receiver<bool>,
        doc_calls_completed: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl LocalEmbeddingRepository for GatedDocLocalEmbeddingRepo {
        async fn embed(
            &self,
            request: LocalEmbeddingRequest,
        ) -> Result<Vec<Vec<f32>>, DomainError> {
            let is_query = request.is_query;
            if !is_query {
                let mut rx = self.release_rx.clone();
                let _ = rx.wait_for(|&released| released).await;
            }
            let out = SemanticFeatureLocalEmbeddingRepo.embed(request).await?;
            if !is_query {
                self.doc_calls_completed.fetch_add(1, Ordering::SeqCst);
            }
            Ok(out)
        }
    }

    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let doc_calls_completed = Arc::new(AtomicUsize::new(0));
    let gated_embed: Arc<dyn LocalEmbeddingRepository> = Arc::new(GatedDocLocalEmbeddingRepo {
        release_rx,
        doc_calls_completed: Arc::clone(&doc_calls_completed),
    });
    let late_llm = Arc::new(LateBoundWorldCompilerLlmClient::new());
    let stack = build_semantics_audit_harness_with_options(
        false,
        None,
        Some(gated_embed),
        Some(late_llm.clone()),
    )?;

    stack
        .world_info_repo
        .replace_book_entries(
            &fixture.book_name,
            fixture.entries.clone(),
            WorldBookReplaceMode::Upsert,
        )
        .await
        .map_err(|err| format!("check 17 seed failed: {err}"))?;

    // Compile units locally WITHOUT syncing unit vectors yet so the live chat turn exercises
    // the non-blocking background unit-vector sync contract end-to-end.
    stack
        .world_compiler_service
        .compile_books(
            std::slice::from_ref(&fixture.book_name),
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|err| format!("check 17 compile_books failed: {err}"))?;

    let (u_dagger, u_ritual, u_bloodline, u_check, u_tavern) = resolve_multihop_compiled_unit_ids(
        stack.world_compiler_repo.as_ref(),
        &fixture.book_name,
        "check 17",
    )
    .await?;
    let mock_agent = Arc::new(DeterministicMultiHopMockAgent {
        u_dagger,
        u_ritual,
        u_bloodline,
        u_check,
        u_tavern,
        call_count: AtomicUsize::new(0),
    });
    late_llm.bind(mock_agent.clone());

    let settings = TauriTavernSettings {
        world_compiler: WorldCompilerSettings {
            mode: Some("compiler_llm".to_string()),
            embedding_source: WorldCompilerEmbeddingSource::Local,
            auto_vector_index_enabled: true,
            adaptive_retrieval_agent_enabled: true,
            offline_llm_compile_enabled: false,
            agent_max_steps: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    stack
        .settings_repository
        .save_tauritavern_settings(&settings)
        .await
        .map_err(|err| format!("check 17 save_tauritavern_settings failed: {err}"))?;

    let character_id = "AuditBracketlessGM";
    let chat_file_name = "chat_c17_bracketless.jsonl";
    let mut chat = Chat::new("User", character_id);
    chat.file_name = Some(chat_file_name.to_string());
    chat.add_message(ChatMessage::user("User", &fixture.multihop_user_input));
    stack
        .chat_repository
        .save(&chat)
        .await
        .map_err(|err| format!("check 17 save chat failed: {err}"))?;

    let start = Instant::now();
    // If live chat ever attempted blocking inline unit-vector doc embedding, this call would
    // block on the gated embedder and trip the timeout instead of returning with inline_docs=0.
    let compiled = tokio::time::timeout(
        Duration::from_secs(10),
        stack
            .context_compiler_service
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: character_id.to_string(),
                    file_name: chat_file_name.to_string(),
                }),
                stable_chat_id: "audit-c17-bracketless".to_string(),
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": fixture.character_persona }],
                    "openai_max_context": 16384,
                    "openai_max_tokens": 1024
                })),
                extra_world_books: vec![(WorldBookScope::Character, fixture.book_name.clone())],
                include_world_info: true,
                evaluate_ejs: true,
                read_only_preview: false,
                world_info_compiler_mode: None,
                ..Default::default()
            }),
    )
    .await
    .map_err(|_| {
        "check 17 compile_chat_context timed out (blocked on inline unit-vector doc embedder)"
            .to_string()
    })?
    .map_err(|err| format!("check 17 compile_chat_context failed: {err}"))?;
    let compile_ms = start.elapsed().as_millis() as u64;
    let doc_completed_inline = doc_calls_completed.load(Ordering::SeqCst);
    // Now release the background unit-vector doc embedder and verify it finishes asynchronously.
    let _ = release_tx.send(true);

    let diags = compiled
        .provenance
        .world_info_trace
        .as_ref()
        .map(|t| t.diagnostics.as_slice())
        .unwrap_or(&[]);
    let telemetry = parse_world_compiler_diag_telemetry(diags);
    let llm_calls = mock_agent.call_count.load(Ordering::SeqCst);
    // With compile-time dependency graph + local bounded closure, bracketless 4-hop ChatPath
    // completes with 0 Agent calls (`local_dependency_closure_complete`) while still recalling 4/4!
    let compiler_active_ok = telemetry.compiler_line_found
        && telemetry.agent_skipped_sufficient
        && telemetry.agent_skip_reason.as_deref() == Some("local_dependency_closure_complete")
        && telemetry.agent_steps_used == 0
        && llm_calls == 0;

    let outbound_text = compiled_context_full_text(&compiled);
    let (recalled_hops, _, _, has_dice, _, has_frenzy) =
        score_multihop_context(&outbound_text, &fixture);
    let outbound_all_4_hops_ok = outbound_text.contains("<scene_brief>")
        && outbound_text.contains("HOP1_SILVER_DAGGER")
        && outbound_text.contains("HOP2_ECLIPSE_RITUAL")
        && outbound_text.contains("HOP3_CRIMSON_BLOODLINE")
        && outbound_text.contains("2d6 + 意志 >= 9")
        && has_dice
        && has_frenzy
        && recalled_hops == 4;

    let bg_sync_queued = telemetry
        .bg_vec_sync_books
        .iter()
        .any(|b| b == &fixture.book_name);
    let non_blocking_inline_ok = bg_sync_queued && doc_completed_inline == 0;

    let expected_hashes = compute_expected_book_unit_vector_hashes(
        stack.world_info_repo.as_ref(),
        stack.world_compiler_repo.as_ref(),
        &fixture.book_name,
    )
    .await?;

    // Wait (bounded 5s) for the background unit-vector sync task to finish completely and
    // persist the exact complete hash set for all indexable compiled units.
    let unit_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::default())
        .scope(&unit_vector_collection_id(&fixture.book_name));
    let mut synced_hashes = HashSet::new();
    let mut bg_in_flight;
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        bg_in_flight = stack
            .world_compiler_service
            .has_in_flight_unit_vector_syncs();
        if let Ok(hashes) = stack.wi_vector_repo.list_hashes(&unit_scope).await {
            synced_hashes = hashes.into_iter().collect();
        }
        if evaluate_background_sync_completeness(&expected_hashes, &synced_hashes, bg_in_flight) {
            break;
        }
        if Instant::now() >= wait_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let bg_all_synced =
        evaluate_background_sync_completeness(&expected_hashes, &synced_hashes, bg_in_flight);
    let bg_sync_completed_ok = doc_calls_completed.load(Ordering::SeqCst) > 0 && bg_all_synced;

    let passed = bracketless_ok
        && compiler_active_ok
        && outbound_all_4_hops_ok
        && non_blocking_inline_ok
        && bg_sync_completed_ok;
    Ok(SemanticsAuditCheckResult {
        id: "chat_path_context_compiler_multihop_parity".to_string(),
        name: "Full ContextCompilerService Chat-Path Bracketless 4-Hop + Non-Blocking Sync"
            .to_string(),
        passed,
        detail: format!(
            "bracketless={bracketless_ok} | closure_zero_call={compiler_active_ok}(steps={},calls={llm_calls},reason={:?}) | hops={recalled_hops}/4(ok={outbound_all_4_hops_ok}) | non_blocking={non_blocking_inline_ok}(ms={compile_ms},inline_docs={doc_completed_inline},bg_queued={bg_sync_queued}) | bg_synced={}/{}(exact={bg_all_synced},in_flight={bg_in_flight},doc_batches={})",
            telemetry.agent_steps_used,
            telemetry.agent_skip_reason,
            synced_hashes.len(),
            expected_hashes.len(),
            doc_calls_completed.load(Ordering::SeqCst),
        ),
    })
}

async fn audit_check_18_compile_time_alias_and_semantic_closure_parity()
-> Result<SemanticsAuditCheckResult, String> {
    const NOVEL_VARIANTS: &[(&str, &str)] = &[
        ("novel_classical_alias", "唤醒月蚀之仪"),
        ("whitespace_split_alias", "唤醒月蚀 仪式"),
    ];

    let mut variant_passed = 0usize;
    let mut details = Vec::<String>::new();

    for &(tag, hop1_ref) in NOVEL_VARIANTS {
        let book_name = format!("audit_c18_{tag}");
        let fixture =
            build_unconditional_multihop_chain_fixture_with_book_and_hop1_ref(&book_name, hop1_ref);
        let guard_llm = Arc::new(CountingGuardLlm(AtomicUsize::new(0)));
        let stack = build_semantics_audit_harness_with_options(
            false,
            None,
            None,
            Some(guard_llm.clone() as Arc<dyn WorldCompilerLlmClient>),
        )?;

        let settings = TauriTavernSettings {
            world_compiler: WorldCompilerSettings {
                embedding_source: WorldCompilerEmbeddingSource::Local,
                offline_llm_compile_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        stack
            .settings_repository
            .save_tauritavern_settings(&settings)
            .await
            .map_err(|err| format!("check 18 save_tauritavern_settings '{tag}' failed: {err}"))?;

        stack
            .world_info_repo
            .replace_book_entries(
                &fixture.book_name,
                fixture.entries.clone(),
                WorldBookReplaceMode::Upsert,
            )
            .await
            .map_err(|err| format!("check 18 seed '{tag}' failed: {err}"))?;
        stack
            .world_compiler_service
            .compile_books(
                std::slice::from_ref(&fixture.book_name),
                &CompileBooksOptions {
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("check 18 compile '{tag}' failed: {err}"))?;

        let character_id = format!("AuditC18_{tag}");
        let chat_file_name = format!("chat_c18_{tag}.jsonl");
        let mut chat = Chat::new("User", &character_id);
        chat.file_name = Some(chat_file_name.clone());
        chat.add_message(ChatMessage::user("User", &fixture.multihop_user_input));
        stack
            .chat_repository
            .save(&chat)
            .await
            .map_err(|err| format!("check 18 save chat '{tag}' failed: {err}"))?;

        let mut both_modes_ok = true;
        for (mode_label, mode) in [
            ("local", WorldInfoCompilerMode::CompilerLocal),
            ("llm", WorldInfoCompilerMode::CompilerLlm),
        ] {
            guard_llm.0.store(0, Ordering::SeqCst);
            let compiled = Box::pin(stack.context_compiler_service.compile_chat_context(
                CompileChatContextInput {
                    chat_ref: Some(AgentChatRef::Character {
                        character_id: character_id.clone(),
                        file_name: chat_file_name.clone(),
                    }),
                    stable_chat_id: format!("audit-c18-{tag}-{mode_label}"),
                    inline_preset: Some(json!({
                        "prompts": [{ "identifier": "main", "content": fixture.character_persona }],
                        "openai_max_context": 16384,
                        "openai_max_tokens": 1024
                    })),
                    extra_world_books: vec![(WorldBookScope::Character, fixture.book_name.clone())],
                    include_world_info: true,
                    evaluate_ejs: true,
                    read_only_preview: false,
                    world_info_compiler_mode: Some(mode),
                    ..Default::default()
                },
            ))
            .await
            .map_err(|err| {
                format!("check 18 {tag}/{mode_label} compile_chat_context failed: {err}")
            })?;
            let outbound = compiled_context_full_text(&compiled);
            let (hops, _, _, has_dice, _, has_frenzy) = score_multihop_context(&outbound, &fixture);
            let calls = guard_llm.0.load(Ordering::SeqCst);
            if !(hops == 4 && has_dice && has_frenzy && calls == 0) {
                both_modes_ok = false;
                details.push(format!("{tag}/{mode_label}(hops={hops}/4,calls={calls})"));
            }
        }
        if both_modes_ok {
            variant_passed += 1;
            details.push(format!("{tag}(local=4/4,llm=4/4,calls=0)"));
        }
    }

    let passed = variant_passed == NOVEL_VARIANTS.len();
    Ok(SemanticsAuditCheckResult {
        id: "compile_time_alias_and_semantic_closure_parity".to_string(),
        name: "Compile-Time Novel Alias & Whitespace Closure (Local+LLM, 0 Calls)".to_string(),
        passed,
        detail: format!(
            "variants={variant_passed}/{} | {}",
            NOVEL_VARIANTS.len(),
            details.join(" | ")
        ),
    })
}

async fn audit_check_19_length_free_zero_hit_knowledge_gap_gate(
    harness: &SemanticsAuditHarness,
) -> Result<SemanticsAuditCheckResult, String> {
    let fixture = build_novel_alias_and_zero_hit_matrix_fixture();
    harness
        .world_info_repo
        .replace_book_entries(
            &fixture.book_name,
            fixture.entries.clone(),
            WorldBookReplaceMode::Upsert,
        )
        .await
        .map_err(|err| format!("check 19 seed failed: {err}"))?;
    harness
        .world_compiler_service
        .compile_books(
            std::slice::from_ref(&fixture.book_name),
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .map_err(|err| format!("check 19 compile failed: {err}"))?;

    struct CountingRescueMockLlm(AtomicUsize);
    #[async_trait]
    impl WorldCompilerLlmClient for CountingRescueMockLlm {
        async fn complete(
            &self,
            _request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(CompilerLlmResponse {
                text: r#"{"action":"finish","selected_world_facts":[],"selected_characters":[],"selected_skills":[],"selected_references":[],"need_verbatim_spans":[],"lookup_queries":[]}"#.to_string(),
                prompt_tokens: 100,
                completion_tokens: 20,
            })
        }
    }

    // All 5 Codex High zero-hit matrix cases (no 6-char or 14-char length cliffs):
    let cases: &[(&str, bool)] = &[
        ("我点点头", false),
        ("能反击吗？", true),
        ("我现在能反击吗？", true),
        ("我轻轻点了点头然后安静地坐在椅子上。", false),
        ("我推开旧港口酒馆的木门，坐到吧台前点了一杯热麦酒。", false),
    ];

    let mock_llm = CountingRescueMockLlm(AtomicUsize::new(0));
    let mut passed_cases = 0usize;
    let mut failures = Vec::<String>::new();

    for &(input, expect_wake) in cases {
        mock_llm.0.store(0, Ordering::SeqCst);
        let res = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, fixture.book_name.clone())],
                    user_input: input.to_string(),
                    use_llm_reconstructor: true,
                    adaptive_retrieval_agent_enabled: true,
                    agent_max_steps: 3,
                    auto_vector_index_enabled: true,
                    ..Default::default()
                },
                Some(&mock_llm),
            )
            .await
            .map_err(|err| format!("check 19 input '{input}' failed: {err}"))?;
        let woke = mock_llm.0.load(Ordering::SeqCst) > 0 && res.trace.agent_steps_used > 0;
        if woke == expect_wake {
            passed_cases += 1;
        } else {
            failures.push(format!(
                "'{input}'(expect_wake={expect_wake},woke={woke},rescue={},skipped={})",
                res.trace.agent_zero_hit_rescue, res.trace.agent_skipped_sufficient
            ));
        }
    }

    let passed = passed_cases == cases.len();
    Ok(SemanticsAuditCheckResult {
        id: "length_free_zero_hit_knowledge_gap_gate".to_string(),
        name: "Length-Free Zero-Hit Knowledge-Gap Gate (5 Codex High Cases)".to_string(),
        passed,
        detail: if passed {
            format!(
                "cases={passed_cases}/{} (4-char '能反击吗？' woke=true, 16-char atmospheric woke=false)",
                cases.len()
            )
        } else {
            format!(
                "cases={passed_cases}/{} | fail=[{}]",
                cases.len(),
                failures.join(", ")
            )
        },
    })
}

async fn audit_check_20_v12_polarity_negation_obsolete_and_conditional_gate()
-> Result<SemanticsAuditCheckResult, String> {
    struct RecordingFinishMockAgent {
        recorded: StdMutex<Vec<CompilerLlmRequest>>,
    }

    #[async_trait]
    impl WorldCompilerLlmClient for RecordingFinishMockAgent {
        async fn complete(
            &self,
            request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            self.recorded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(request);
            Ok(CompilerLlmResponse {
                text: r#"{"action":"finish","selected_world_facts":[],"selected_characters":[],"selected_skills":[],"selected_references":[],"need_verbatim_spans":[],"lookup_queries":[]}"#.to_string(),
                prompt_tokens: 160,
                completion_tokens: 30,
            })
        }
    }

    let fixture: V12NegationAndObsoleteFixture = build_v12_negation_and_obsolete_fixture();
    let recording_agent = Arc::new(RecordingFinishMockAgent {
        recorded: StdMutex::new(Vec::new()),
    });
    let stack = build_semantics_audit_harness_with_options(
        false,
        None,
        None,
        Some(recording_agent.clone() as Arc<dyn WorldCompilerLlmClient>),
    )?;

    let settings = TauriTavernSettings {
        world_compiler: WorldCompilerSettings {
            mode: Some("compiler_llm".to_string()),
            embedding_source: WorldCompilerEmbeddingSource::Local,
            auto_vector_index_enabled: true,
            adaptive_retrieval_agent_enabled: true,
            offline_llm_compile_enabled: false,
            agent_max_steps: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    stack
        .settings_repository
        .save_tauritavern_settings(&settings)
        .await
        .map_err(|err| format!("check 20 save_tauritavern_settings failed: {err}"))?;

    let all_scenarios: [&V12AdversarialScenarioBook; 6] = [
        &fixture.negated_trigger,
        &fixture.obsolete_rule,
        &fixture.conditional_mention,
        &fixture.fresh_positive_control,
        &fixture.fresh_negated_control,
        &fixture.fresh_obsolete_control,
    ];
    let mut book_names = Vec::with_capacity(all_scenarios.len());
    for scenario in all_scenarios {
        stack
            .world_info_repo
            .replace_book_entries(
                &scenario.book_name,
                scenario.entries.clone(),
                WorldBookReplaceMode::Upsert,
            )
            .await
            .map_err(|err| format!("check 20 seed '{}' failed: {err}", scenario.id))?;
        book_names.push(scenario.book_name.clone());
    }
    stack
        .world_compiler_service
        .compile_books(
            &book_names,
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|err| format!("check 20 compile_books failed: {err}"))?;

    let run_scenario_chat =
        |scenario: &V12AdversarialScenarioBook, mode: WorldInfoCompilerMode, tag: &str| {
            let stack_ref = &stack;
            let recording_ref = &recording_agent;
            let scenario = scenario.clone();
            let tag = tag.to_string();
            async move {
                recording_ref
                    .recorded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear();
                let character_id = format!("AuditC20_{tag}");
                let chat_file_name = format!("chat_c20_{tag}.jsonl");
                let mut chat = Chat::new("User", &character_id);
                chat.file_name = Some(chat_file_name.clone());
                chat.add_message(ChatMessage::user("User", &scenario.user_input));
                stack_ref
                    .chat_repository
                    .save(&chat)
                    .await
                    .map_err(|err| format!("check 20 save chat '{tag}' failed: {err}"))?;

                let compiled = Box::pin(stack_ref.context_compiler_service.compile_chat_context(
                    CompileChatContextInput {
                        chat_ref: Some(AgentChatRef::Character {
                            character_id,
                            file_name: chat_file_name,
                        }),
                        stable_chat_id: format!("audit-c20-{tag}"),
                        inline_preset: Some(build_eval_inline_preset(&scenario.character_persona)),
                        extra_world_books: vec![(
                            WorldBookScope::Character,
                            scenario.book_name.clone(),
                        )],
                        include_world_info: true,
                        evaluate_ejs: true,
                        read_only_preview: false,
                        world_info_compiler_mode: Some(mode),
                        ..Default::default()
                    },
                ))
                .await
                .map_err(|err| format!("check 20 '{tag}' compile_chat_context failed: {err}"))?;

                let diags = compiled
                    .provenance
                    .world_info_trace
                    .as_ref()
                    .map(|t| t.diagnostics.as_slice())
                    .unwrap_or(&[]);
                let telemetry = parse_world_compiler_diag_telemetry(diags);
                let lore = compiled_context_injected_lore_text(&compiled);
                let recorded_reqs = recording_ref
                    .recorded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                Ok::<
                    (
                        String,
                        ParsedWorldCompilerDiagTelemetry,
                        Vec<CompilerLlmRequest>,
                    ),
                    String,
                >((lore, telemetry, recorded_reqs))
            }
        };

    // 1. Negated trigger (`银匕只会微微发热，绝不会触发月蚀仪式`): suppressed >= 1, 0 forbidden, 0 Agent calls
    let (neg_lore, neg_tel, neg_reqs) = run_scenario_chat(
        &fixture.negated_trigger,
        WorldInfoCompilerMode::CompilerLlm,
        "negated_llm",
    )
    .await?;
    let neg_score = evaluate_flexible_fact_score(
        &neg_lore,
        &fixture.negated_trigger.required_markers,
        &fixture.negated_trigger.forbidden_markers,
    );
    let neg_ok = neg_lore.contains("<scene_brief>")
        && neg_lore.contains("V12_NEGATED_DAGGER_ONLY")
        && !neg_lore.contains("V12_NEGATED_FORBIDDEN_CHECK")
        && !contains_normalized_context_marker(&neg_lore, "2d6 + 意志 >= 9")
        && neg_score.facts_missed.is_empty()
        && neg_score.forbidden_leaks_found.is_empty()
        && neg_tel.closure_suppressed_edges >= 1
        && neg_reqs.is_empty()
        && neg_tel.agent_steps_used == 0;

    // 2. Obsolete rule (`铁血手令说明：旧版月蚀仪式已废止`): suppressed >= 1, 0 forbidden, 0 Agent calls
    let (obs_lore, obs_tel, obs_reqs) = run_scenario_chat(
        &fixture.obsolete_rule,
        WorldInfoCompilerMode::CompilerLlm,
        "obsolete_llm",
    )
    .await?;
    let obs_score = evaluate_flexible_fact_score(
        &obs_lore,
        &fixture.obsolete_rule.required_markers,
        &fixture.obsolete_rule.forbidden_markers,
    );
    let obs_ok = obs_lore.contains("<scene_brief>")
        && obs_lore.contains("V12_OBSOLETE_DECREE_ONLY")
        && !obs_lore.contains("V12_OBSOLETE_FORBIDDEN_CHECK")
        && !contains_normalized_context_marker(&obs_lore, "2d6 + 意志 >= 9")
        && obs_score.facts_missed.is_empty()
        && obs_score.forbidden_leaks_found.is_empty()
        && obs_tel.closure_suppressed_edges >= 1
        && obs_reqs.is_empty()
        && obs_tel.agent_steps_used == 0;

    // 3. Conditional mention (`传闻或许存在一种月蚀仪式...`):
    //    - CompilerLocal retains fragment only & does NOT auto-inject V12_CONDITIONAL_MARKER
    //    - CompilerLlm invokes Agent AND Step 1 prompt <uncertain_dependency_hints> has polarity=uncertain & act_conf=
    let (cond_local_lore, cond_local_tel, _) = run_scenario_chat(
        &fixture.conditional_mention,
        WorldInfoCompilerMode::CompilerLocal,
        "conditional_local",
    )
    .await?;
    let cond_local_score = evaluate_flexible_fact_score(
        &cond_local_lore,
        &fixture.conditional_mention.required_markers,
        &fixture.conditional_mention.forbidden_markers,
    );
    let cond_local_ok = cond_local_lore.contains("<scene_brief>")
        && cond_local_lore.contains("V12_CONDITIONAL_FRAGMENT_ONLY")
        && !cond_local_lore.contains("V12_CONDITIONAL_MARKER")
        && cond_local_score.facts_missed.is_empty()
        && cond_local_score.forbidden_leaks_found.is_empty()
        && cond_local_tel.closure_uncertain_edges >= 1;

    let (_cond_llm_lore, cond_llm_tel, cond_llm_reqs) = run_scenario_chat(
        &fixture.conditional_mention,
        WorldInfoCompilerMode::CompilerLlm,
        "conditional_llm",
    )
    .await?;
    let step1_uncertain_block = cond_llm_reqs
        .first()
        .and_then(|req| extract_xml_tag_block(&req.user_prompt, "uncertain_dependency_hints"));
    let cond_llm_ok = !cond_llm_reqs.is_empty()
        && cond_llm_tel.agent_steps_used >= 1
        && step1_uncertain_block.is_some_and(|block| {
            block.contains("polarity=uncertain") && block.contains("act_conf=")
        });

    // 4. Anti-overfitting fresh-entity controls (`青铜星盘` / `港务公报` -> `潮汐契约` -> `深海回响` -> `潮汐抗压检定`)
    let (fresh_pos_lore, fresh_pos_tel, fresh_pos_reqs) = run_scenario_chat(
        &fixture.fresh_positive_control,
        WorldInfoCompilerMode::CompilerLlm,
        "fresh_pos_llm",
    )
    .await?;
    let fresh_pos_score = evaluate_flexible_fact_score(
        &fresh_pos_lore,
        &fixture.fresh_positive_control.required_markers,
        &fixture.fresh_positive_control.forbidden_markers,
    );
    let fresh_pos_ok = fresh_pos_lore.contains("<scene_brief>")
        && fresh_pos_score.facts_missed.is_empty()
        && fresh_pos_score.facts_hit.len() == fixture.fresh_positive_control.required_markers.len()
        && fresh_pos_reqs.is_empty()
        && fresh_pos_tel.agent_steps_used == 0;

    let (fresh_neg_lore, fresh_neg_tel, fresh_neg_reqs) = run_scenario_chat(
        &fixture.fresh_negated_control,
        WorldInfoCompilerMode::CompilerLlm,
        "fresh_neg_llm",
    )
    .await?;
    let fresh_neg_score = evaluate_flexible_fact_score(
        &fresh_neg_lore,
        &fixture.fresh_negated_control.required_markers,
        &fixture.fresh_negated_control.forbidden_markers,
    );
    let fresh_neg_ok = fresh_neg_lore.contains("<scene_brief>")
        && fresh_neg_score.facts_missed.is_empty()
        && fresh_neg_score.forbidden_leaks_found.is_empty()
        && fresh_neg_tel.closure_suppressed_edges >= 1
        && fresh_neg_reqs.is_empty()
        && fresh_neg_tel.agent_steps_used == 0;

    let (fresh_obs_lore, fresh_obs_tel, fresh_obs_reqs) = run_scenario_chat(
        &fixture.fresh_obsolete_control,
        WorldInfoCompilerMode::CompilerLlm,
        "fresh_obs_llm",
    )
    .await?;
    let fresh_obs_score = evaluate_flexible_fact_score(
        &fresh_obs_lore,
        &fixture.fresh_obsolete_control.required_markers,
        &fixture.fresh_obsolete_control.forbidden_markers,
    );
    let fresh_obs_ok = fresh_obs_lore.contains("<scene_brief>")
        && fresh_obs_score.facts_missed.is_empty()
        && fresh_obs_score.forbidden_leaks_found.is_empty()
        && fresh_obs_tel.closure_suppressed_edges >= 1
        && fresh_obs_reqs.is_empty()
        && fresh_obs_tel.agent_steps_used == 0;

    let _ = wait_for_in_flight_unit_vector_syncs(&stack, Duration::from_secs(10)).await;

    let passed = neg_ok
        && obs_ok
        && cond_local_ok
        && cond_llm_ok
        && fresh_pos_ok
        && fresh_neg_ok
        && fresh_obs_ok;
    Ok(SemanticsAuditCheckResult {
        id: "v12_polarity_negation_obsolete_and_conditional_gate".to_string(),
        name: "V12 Polarity Negation, Obsolete & Conditional Gate + Fresh Controls".to_string(),
        passed,
        detail: format!(
            "neg(ok={neg_ok},supp={},leaks={},calls={}) | obs(ok={obs_ok},supp={},leaks={},calls={}) | cond(local_ok={cond_local_ok},unc={},llm_ok={cond_llm_ok},calls={},hints={}) | fresh(pos={fresh_pos_ok}[{}/{}],neg={fresh_neg_ok}[supp={}],obs={fresh_obs_ok}[supp={}])",
            neg_tel.closure_suppressed_edges,
            neg_score.forbidden_leaks_found.len(),
            neg_reqs.len(),
            obs_tel.closure_suppressed_edges,
            obs_score.forbidden_leaks_found.len(),
            obs_reqs.len(),
            cond_local_tel.closure_uncertain_edges,
            cond_llm_reqs.len(),
            step1_uncertain_block.is_some(),
            fresh_pos_score.facts_hit.len(),
            fixture.fresh_positive_control.required_markers.len(),
            fresh_neg_tel.closure_suppressed_edges,
            fresh_obs_tel.closure_suppressed_edges,
        ),
    })
}

async fn audit_check_21_v12_mega_entry_unit_isolation_and_unit_to_unit_precision()
-> Result<SemanticsAuditCheckResult, String> {
    let fixture: V12MegaEntryUnitIsolationFixture = build_v12_mega_entry_unit_isolation_fixture();
    let guard_llm = Arc::new(CountingGuardLlm(AtomicUsize::new(0)));
    let stack = build_semantics_audit_harness_with_options(
        false,
        None,
        None,
        Some(guard_llm.clone() as Arc<dyn WorldCompilerLlmClient>),
    )?;

    let settings = TauriTavernSettings {
        world_compiler: WorldCompilerSettings {
            mode: Some("compiler_llm".to_string()),
            embedding_source: WorldCompilerEmbeddingSource::Local,
            auto_vector_index_enabled: true,
            adaptive_retrieval_agent_enabled: true,
            offline_llm_compile_enabled: false,
            agent_max_steps: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    stack
        .settings_repository
        .save_tauritavern_settings(&settings)
        .await
        .map_err(|err| format!("check 21 save_tauritavern_settings failed: {err}"))?;

    stack
        .world_info_repo
        .replace_book_entries(
            &fixture.book_name,
            fixture.entries.clone(),
            WorldBookReplaceMode::Upsert,
        )
        .await
        .map_err(|err| format!("check 21 seed failed: {err}"))?;
    stack
        .world_compiler_service
        .compile_books(
            std::slice::from_ref(&fixture.book_name),
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|err| format!("check 21 compile_books failed: {err}"))?;

    let compiled_units = stack
        .world_compiler_repo
        .list_compiled_units(std::slice::from_ref(&fixture.book_name))
        .await
        .map_err(|err| format!("check 21 list_compiled_units failed: {err}"))?;
    let weapon_units_count = compiled_units
        .iter()
        .filter(|u| u.uid == fixture.weapon_encyclopedia_uid)
        .count();
    let ritual_units_count = compiled_units
        .iter()
        .filter(|u| u.uid == fixture.ritual_encyclopedia_uid)
        .count();
    let split_counts_ok = weapon_units_count == fixture.expected_weapon_unit_count
        && ritual_units_count == fixture.expected_ritual_unit_count;

    // Query A (Isolation): touches Unit 0 (`滴血银匕`) ONLY -> 0 crimson sword / ritual / bloodline / dice leaks, 0 Agent calls
    guard_llm.0.store(0, Ordering::SeqCst);
    let mut chat_a = Chat::new("User", "AuditC21_QueryA");
    chat_a.file_name = Some("chat_c21_query_a.jsonl".to_string());
    chat_a.add_message(ChatMessage::user("User", &fixture.query_a_isolation));
    stack
        .chat_repository
        .save(&chat_a)
        .await
        .map_err(|err| format!("check 21 save chat_a failed: {err}"))?;
    let compiled_a = Box::pin(stack.context_compiler_service.compile_chat_context(
        CompileChatContextInput {
            chat_ref: Some(AgentChatRef::Character {
                character_id: "AuditC21_QueryA".to_string(),
                file_name: "chat_c21_query_a.jsonl".to_string(),
            }),
            stable_chat_id: "audit-c21-query-a".to_string(),
            inline_preset: Some(build_eval_inline_preset(&fixture.character_persona)),
            extra_world_books: vec![(WorldBookScope::Character, fixture.book_name.clone())],
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: false,
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLlm),
            ..Default::default()
        },
    ))
    .await
    .map_err(|err| format!("check 21 query_a compile_chat_context failed: {err}"))?;
    let diags_a = compiled_a
        .provenance
        .world_info_trace
        .as_ref()
        .map(|t| t.diagnostics.as_slice())
        .unwrap_or(&[]);
    let tel_a = parse_world_compiler_diag_telemetry(diags_a);
    let lore_a = compiled_context_injected_lore_text(&compiled_a);
    let calls_a = guard_llm.0.load(Ordering::SeqCst);
    let score_a = evaluate_flexible_fact_score(
        &lore_a,
        &fixture.query_a_required_markers,
        &fixture.query_a_forbidden_markers,
    );
    let query_a_ok = lore_a.contains("<scene_brief>")
        && lore_a.contains("V12_MEGA_SILVER_DAGGER_SAFE")
        && score_a.facts_missed.is_empty()
        && score_a.forbidden_leaks_found.is_empty()
        && calls_a == 0
        && tel_a.agent_steps_used == 0;

    // Query B (Precision Unit-to-Unit): touches Unit 14 (`赤色长剑`) -> `月蚀仪式` unit ONLY -> `赤月血脉` -> `血脉觉醒检定`,
    // 0 Agent calls, ZERO unrelated sibling units (`净水祈祷` / `唤风咒仪`).
    guard_llm.0.store(0, Ordering::SeqCst);
    let mut chat_b = Chat::new("User", "AuditC21_QueryB");
    chat_b.file_name = Some("chat_c21_query_b.jsonl".to_string());
    chat_b.add_message(ChatMessage::user(
        "User",
        &fixture.query_b_precision_unit_to_unit,
    ));
    stack
        .chat_repository
        .save(&chat_b)
        .await
        .map_err(|err| format!("check 21 save chat_b failed: {err}"))?;
    let compiled_b = Box::pin(stack.context_compiler_service.compile_chat_context(
        CompileChatContextInput {
            chat_ref: Some(AgentChatRef::Character {
                character_id: "AuditC21_QueryB".to_string(),
                file_name: "chat_c21_query_b.jsonl".to_string(),
            }),
            stable_chat_id: "audit-c21-query-b".to_string(),
            inline_preset: Some(build_eval_inline_preset(&fixture.character_persona)),
            extra_world_books: vec![(WorldBookScope::Character, fixture.book_name.clone())],
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: false,
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLlm),
            ..Default::default()
        },
    ))
    .await
    .map_err(|err| format!("check 21 query_b compile_chat_context failed: {err}"))?;
    let diags_b = compiled_b
        .provenance
        .world_info_trace
        .as_ref()
        .map(|t| t.diagnostics.as_slice())
        .unwrap_or(&[]);
    let tel_b = parse_world_compiler_diag_telemetry(diags_b);
    let lore_b = compiled_context_injected_lore_text(&compiled_b);
    let calls_b = guard_llm.0.load(Ordering::SeqCst);
    let score_b = evaluate_flexible_fact_score(
        &lore_b,
        &fixture.query_b_required_markers,
        &fixture.query_b_forbidden_markers,
    );
    let hops_b_hit = fixture
        .query_b_hop_markers
        .iter()
        .filter(|(_, marker)| lore_b.contains(marker))
        .count();
    let query_b_ok = lore_b.contains("<scene_brief>")
        && hops_b_hit == fixture.query_b_hop_markers.len()
        && score_b.facts_missed.is_empty()
        && score_b.forbidden_leaks_found.is_empty()
        && calls_b == 0
        && tel_b.agent_steps_used == 0;

    let _ = wait_for_in_flight_unit_vector_syncs(&stack, Duration::from_secs(10)).await;

    let passed = split_counts_ok && query_a_ok && query_b_ok;
    let detail = if passed {
        format!(
            "units(weapon={weapon_units_count}/15,ritual={ritual_units_count}/3) | queryA_isolation(ok={query_a_ok},leaks={},calls={calls_a}) | queryB_precision(ok={query_b_ok},hops={hops_b_hit}/4,sibling_leaks={},calls={calls_b})",
            score_a.forbidden_leaks_found.len(),
            score_b.forbidden_leaks_found.len(),
        )
    } else {
        format!(
            "units(weapon={weapon_units_count}/15,ritual={ritual_units_count}/3) | queryA_isolation(ok={query_a_ok},leaks={},calls={calls_a},steps={}) | queryB_precision(ok={query_b_ok},hops={hops_b_hit}/4,sibling_leaks={},calls={calls_b},steps={},diags={:?})",
            score_a.forbidden_leaks_found.len(),
            tel_a.agent_steps_used,
            score_b.forbidden_leaks_found.len(),
            tel_b.agent_steps_used,
            diags_b,
        )
    };
    Ok(SemanticsAuditCheckResult {
        id: "v12_mega_entry_15_unit_isolation_and_unit_to_unit_precision".to_string(),
        name: "V12 15-Unit Mega-Entry Isolation & Unit-to-Unit Closure Precision".to_string(),
        passed,
        detail,
    })
}

async fn audit_check_22_v12_shared_global_character_switch_multi_scope_cache()
-> Result<SemanticsAuditCheckResult, String> {
    let fixture: V12SharedGlobalCharacterSwitchFixture =
        build_v12_shared_global_character_switch_fixture();
    let guard_llm = Arc::new(CountingGuardLlm(AtomicUsize::new(0)));
    let stack = build_semantics_audit_harness_with_options(
        false,
        None,
        None,
        Some(guard_llm.clone() as Arc<dyn WorldCompilerLlmClient>),
    )?;

    let settings = TauriTavernSettings {
        world_compiler: WorldCompilerSettings {
            mode: Some("compiler_llm".to_string()),
            embedding_source: WorldCompilerEmbeddingSource::Local,
            auto_vector_index_enabled: true,
            adaptive_retrieval_agent_enabled: true,
            offline_llm_compile_enabled: false,
            agent_max_steps: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    stack
        .settings_repository
        .save_tauritavern_settings(&settings)
        .await
        .map_err(|err| format!("check 22 save_tauritavern_settings failed: {err}"))?;

    for (_, book_name, entries) in fixture
        .shared_global_books
        .iter()
        .chain(std::iter::once(&fixture.char_a_book))
        .chain(std::iter::once(&fixture.char_b_book))
    {
        stack
            .world_info_repo
            .replace_book_entries(book_name, entries.clone(), WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("check 22 seed book '{book_name}' failed: {err}"))?;
    }

    let global_book_names: Vec<String> = fixture
        .shared_global_books
        .iter()
        .map(|(_, name, _)| name.clone())
        .collect();
    let scope_a_extra: Vec<(WorldBookScope, String)> = fixture
        .scope_a_books()
        .into_iter()
        .map(|(scope, name, _)| (scope, name))
        .collect();
    let scope_b_extra: Vec<(WorldBookScope, String)> = fixture
        .scope_b_books()
        .into_iter()
        .map(|(scope, name, _)| (scope, name))
        .collect();
    let scope_a_names: Vec<String> = scope_a_extra.iter().map(|(_, n)| n.clone()).collect();
    let scope_b_names: Vec<String> = scope_b_extra.iter().map(|(_, n)| n.clone()).collect();
    let h_arknights = compute_scope_hash(&scope_a_names);
    let h_teyvat = compute_scope_hash(&scope_b_names);

    let run_switch_turn = |tag: &str,
                           char_name: &str,
                           char_persona: &str,
                           extra_books: &[(WorldBookScope, String)]| {
        let stack_ref = &stack;
        let guard_ref = &guard_llm;
        let tag = tag.to_string();
        let char_name = char_name.to_string();
        let char_persona = char_persona.to_string();
        let extra_books = extra_books.to_vec();
        let user_input = fixture.user_input.clone();
        async move {
            guard_ref.0.store(0, Ordering::SeqCst);
            let character_id = format!("AuditC22_{tag}_{char_name}");
            let chat_file_name = format!("chat_c22_{tag}.jsonl");
            let mut chat = Chat::new("User", &character_id);
            chat.file_name = Some(chat_file_name.clone());
            chat.add_message(ChatMessage::user("User", &user_input));
            stack_ref
                .chat_repository
                .save(&chat)
                .await
                .map_err(|err| format!("check 22 save chat '{tag}' failed: {err}"))?;

            let compiled = Box::pin(stack_ref.context_compiler_service.compile_chat_context(
                CompileChatContextInput {
                    chat_ref: Some(AgentChatRef::Character {
                        character_id,
                        file_name: chat_file_name,
                    }),
                    stable_chat_id: format!("audit-c22-{tag}"),
                    inline_preset: Some(build_eval_inline_preset(&char_persona)),
                    extra_world_books: extra_books,
                    include_world_info: true,
                    evaluate_ejs: true,
                    read_only_preview: false,
                    world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLlm),
                    ..Default::default()
                },
            ))
            .await
            .map_err(|err| format!("check 22 '{tag}' compile_chat_context failed: {err}"))?;

            let diags = compiled
                .provenance
                .world_info_trace
                .as_ref()
                .map(|t| t.diagnostics.clone())
                .unwrap_or_default();
            let telemetry = parse_world_compiler_diag_telemetry(&diags);
            let lore = compiled_context_injected_lore_text(&compiled);
            let calls = guard_ref.0.load(Ordering::SeqCst);
            Ok::<(String, ParsedWorldCompilerDiagTelemetry, usize, Vec<String>), String>((
                lore, telemetry, calls, diags,
            ))
        }
    };

    // Turn 1: [4 Global + Arknights] (real ContextCompilerService sets sync_unit_vectors_inline = false)
    let (t1_lore, t1_tel, t1_calls, t1_diags) = run_switch_turn(
        "t1_arknights",
        &fixture.char_a_name,
        &fixture.char_a_persona,
        &scope_a_extra,
    )
    .await?;
    let t1_bg_converged =
        wait_for_in_flight_unit_vector_syncs(&stack, Duration::from_secs(10)).await;
    let t1_score = evaluate_flexible_fact_score(
        &t1_lore,
        &fixture.char_a_required_facts,
        &fixture.char_a_forbidden_leaks,
    );
    let views_a_before = stack
        .world_compiler_repo
        .list_book_scope_views(&global_book_names, &h_arknights)
        .await
        .map_err(|err| format!("check 22 list_book_scope_views(A before) failed: {err}"))?;
    let gens_a_before: HashMap<String, i64> = views_a_before
        .iter()
        .filter(|v| v.is_complete())
        .map(|v| (v.book_name.clone(), v.graph_generation))
        .collect();
    let turn1_ok = t1_lore.contains("<scene_brief>")
        && t1_score.facts_missed.is_empty()
        && t1_score.forbidden_leaks_found.is_empty()
        && t1_calls == 0
        && t1_tel.agent_steps_used == 0
        && t1_bg_converged
        && gens_a_before.len() == global_book_names.len();

    // Turn 2: [4 Global + Teyvat]
    let (t2_lore, t2_tel, t2_calls, t2_diags) = run_switch_turn(
        "t2_teyvat",
        &fixture.char_b_name,
        &fixture.char_b_persona,
        &scope_b_extra,
    )
    .await?;
    let t2_bg_converged =
        wait_for_in_flight_unit_vector_syncs(&stack, Duration::from_secs(10)).await;
    let t2_score = evaluate_flexible_fact_score(
        &t2_lore,
        &fixture.char_b_required_facts,
        &fixture.char_b_forbidden_leaks,
    );
    let views_b = stack
        .world_compiler_repo
        .list_book_scope_views(&global_book_names, &h_teyvat)
        .await
        .map_err(|err| format!("check 22 list_book_scope_views(B) failed: {err}"))?;
    let views_b_complete = views_b.iter().filter(|v| v.is_complete()).count();
    let turn2_ok = t2_lore.contains("<scene_brief>")
        && t2_score.facts_missed.is_empty()
        && t2_score.forbidden_leaks_found.is_empty()
        && t2_calls == 0
        && t2_tel.agent_steps_used == 0
        && t2_bg_converged
        && views_b_complete == global_book_names.len();

    // Turn 3: Return to [4 Global + Arknights] -> 0 Agent calls, 0 bg vector sync queued, 0 graph rebuilds!
    let (t3_lore, t3_tel, t3_calls, t3_diags) = run_switch_turn(
        "t3_arknights_return",
        &fixture.char_a_name,
        &fixture.char_a_persona,
        &scope_a_extra,
    )
    .await?;
    let t3_bg_converged =
        wait_for_in_flight_unit_vector_syncs(&stack, Duration::from_secs(10)).await;
    let t3_score = evaluate_flexible_fact_score(
        &t3_lore,
        &fixture.char_a_required_facts,
        &fixture.char_a_forbidden_leaks,
    );
    let views_a_after = stack
        .world_compiler_repo
        .list_book_scope_views(&global_book_names, &h_arknights)
        .await
        .map_err(|err| format!("check 22 list_book_scope_views(A after) failed: {err}"))?;
    let gens_a_after: HashMap<String, i64> = views_a_after
        .iter()
        .filter(|v| v.is_complete())
        .map(|v| (v.book_name.clone(), v.graph_generation))
        .collect();
    let generations_unchanged =
        gens_a_before.len() == global_book_names.len() && gens_a_after == gens_a_before;
    let turn3_ok = t3_lore.contains("<scene_brief>")
        && t3_score.facts_missed.is_empty()
        && t3_score.forbidden_leaks_found.is_empty()
        && t3_calls == 0
        && t3_tel.agent_steps_used == 0
        && t3_tel.bg_vec_sync_books.is_empty()
        && t3_bg_converged
        && generations_unchanged;

    let passed = turn1_ok && turn2_ok && turn3_ok;
    let detail = if passed {
        format!(
            "t1_ark(ok={turn1_ok},views={}/4,bg_ok={t1_bg_converged}) | t2_teyvat(ok={turn2_ok},leaks={},views={views_b_complete}/4,bg_ok={t2_bg_converged}) | t3_return_ark(ok={turn3_ok},calls={t3_calls},bg_queued={:?},gens_unchanged={generations_unchanged},gens={:?})",
            gens_a_before.len(),
            t2_score.forbidden_leaks_found.len(),
            t3_tel.bg_vec_sync_books,
            gens_a_after,
        )
    } else {
        format!(
            "t1_ark(ok={turn1_ok},missed={:?},calls={t1_calls},views={}/4,bg_ok={t1_bg_converged},unc={}) | t2_teyvat(ok={turn2_ok},missed={:?},leaks={:?},calls={t2_calls},views={views_b_complete}/4,bg_ok={t2_bg_converged},unc={}) | t3_return_ark(ok={turn3_ok},missed={:?},calls={t3_calls},bg_queued={:?},gens_unchanged={generations_unchanged},unc={},t3_diags={:?})",
            t1_score.facts_missed,
            gens_a_before.len(),
            t1_tel.closure_uncertain_edges,
            t2_score.facts_missed,
            t2_score.forbidden_leaks_found,
            t2_tel.closure_uncertain_edges,
            t3_score.facts_missed,
            t3_tel.bg_vec_sync_books,
            t3_tel.closure_uncertain_edges,
            t3_diags,
        )
    };
    let _ = (&t1_diags, &t2_diags);
    Ok(SemanticsAuditCheckResult {
        id: "v12_shared_global_character_switch_multi_scope_cache".to_string(),
        name: "V12 Shared-Global Multi-Scope Cache & Zero-Rebuild Character Switch".to_string(),
        passed,
        detail,
    })
}

fn extract_first_conditional_edge_id(hints_block: &str) -> Option<String> {
    for line in hints_block.lines() {
        if let Some(pos) = line.find("id=") {
            let after = &line[pos + "id=".len()..];
            let token: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    None
}

async fn audit_check_23_v13_runtime_condition_evaluator_and_comma_free_contrast()
-> Result<SemanticsAuditCheckResult, String> {
    struct V13ConditionalDecisionMockAgent {
        full_moon_unit_id: String,
        glance_unit_id: String,
        blunt_unit_id: String,
        recorded: StdMutex<Vec<CompilerLlmRequest>>,
    }

    #[async_trait]
    impl WorldCompilerLlmClient for V13ConditionalDecisionMockAgent {
        async fn complete(
            &self,
            request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            let hints_block =
                extract_xml_tag_block(&request.user_prompt, "uncertain_dependency_hints");
            let edge_id = hints_block.and_then(extract_first_conditional_edge_id);
            let prompt = request.user_prompt.clone();
            self.recorded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(request);

            let (selected_source, decisions) = if prompt.contains("今天是新月，不是满月")
            {
                let decs = edge_id
                    .into_iter()
                    .map(|id| {
                        json!({
                            "edge_id": id,
                            "status": "unsatisfied",
                            "reason": "当前为新月而非满月，不满足满月之夜触发前提"
                        })
                    })
                    .collect::<Vec<_>>();
                (vec![self.full_moon_unit_id.clone()], decs)
            } else if prompt.contains("今晚是满月之夜") {
                let decs = edge_id
                    .into_iter()
                    .map(|id| {
                        json!({
                            "edge_id": id,
                            "status": "satisfied",
                            "reason": "今晚确为满月之夜，满足满月银匕触发条件"
                        })
                    })
                    .collect::<Vec<_>>();
                (vec![self.full_moon_unit_id.clone()], decs)
            } else if prompt.contains("远远看了一眼展柜里的滴血银匕") {
                let decs = edge_id
                    .into_iter()
                    .map(|id| {
                        json!({
                            "edge_id": id,
                            "status": "unsatisfied",
                            "reason": "玩家仅远观展柜未触碰或滴血，未触发唤醒条件"
                        })
                    })
                    .collect::<Vec<_>>();
                (vec![self.glance_unit_id.clone()], decs)
            } else {
                (vec![self.blunt_unit_id.clone()], Vec::new())
            };

            let text = json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": selected_source,
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "lookup_queries": [],
                "conditional_edge_decisions": decisions,
            })
            .to_string();

            Ok(CompilerLlmResponse {
                text,
                prompt_tokens: 180,
                completion_tokens: 45,
            })
        }
    }

    let fixture: V13ConditionalAndContrastFixture = build_v13_conditional_and_contrast_fixture();
    let late_llm = Arc::new(LateBoundWorldCompilerLlmClient::new());
    let stack = build_semantics_audit_harness_with_options(
        false,
        None,
        None,
        Some(late_llm.clone() as Arc<dyn WorldCompilerLlmClient>),
    )?;

    let settings = TauriTavernSettings {
        world_compiler: WorldCompilerSettings {
            mode: Some("compiler_llm".to_string()),
            embedding_source: WorldCompilerEmbeddingSource::Local,
            auto_vector_index_enabled: true,
            adaptive_retrieval_agent_enabled: true,
            offline_llm_compile_enabled: false,
            agent_max_steps: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    stack
        .settings_repository
        .save_tauritavern_settings(&settings)
        .await
        .map_err(|err| format!("check 23 save_tauritavern_settings failed: {err}"))?;

    let unique_books: [(&str, &Vec<WorldEntry>); 3] = [
        (
            &fixture.full_moon_unsatisfied.book_name,
            &fixture.full_moon_unsatisfied.entries,
        ),
        (
            &fixture.distant_glance_not_triggered.book_name,
            &fixture.distant_glance_not_triggered.entries,
        ),
        (
            &fixture.comma_free_contrast_recall.book_name,
            &fixture.comma_free_contrast_recall.entries,
        ),
    ];
    let mut book_names = Vec::with_capacity(unique_books.len());
    for (book_name, entries) in unique_books {
        stack
            .world_info_repo
            .replace_book_entries(book_name, entries.clone(), WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("check 23 seed '{book_name}' failed: {err}"))?;
        book_names.push(book_name.to_string());
    }
    stack
        .world_compiler_service
        .compile_books(
            &book_names,
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|err| format!("check 23 compile_books failed: {err}"))?;

    let resolve_primary_unit = |book: &str| {
        let wc_repo = stack.world_compiler_repo.clone();
        let book = book.to_string();
        async move {
            let units = wc_repo
                .list_compiled_units(std::slice::from_ref(&book))
                .await
                .map_err(|err| format!("check 23 list_compiled_units({book}) failed: {err}"))?;
            units
                .into_iter()
                .find(|u| u.uid == 1)
                .map(|u| u.unit_id)
                .ok_or_else(|| format!("check 23 missing uid=1 unit for book '{book}'"))
        }
    };
    let full_moon_unit_id = resolve_primary_unit(&fixture.full_moon_unsatisfied.book_name).await?;
    let glance_unit_id =
        resolve_primary_unit(&fixture.distant_glance_not_triggered.book_name).await?;
    let blunt_unit_id = resolve_primary_unit(&fixture.comma_free_contrast_recall.book_name).await?;

    let mock_agent = Arc::new(V13ConditionalDecisionMockAgent {
        full_moon_unit_id,
        glance_unit_id,
        blunt_unit_id,
        recorded: StdMutex::new(Vec::new()),
    });
    late_llm.bind(mock_agent.clone());

    let run_s10_chat =
        |scenario: &V13ConditionalScenarioBook, mode: WorldInfoCompilerMode, tag: &str| {
            let stack_ref = &stack;
            let agent_ref = &mock_agent;
            let scenario = scenario.clone();
            let tag = tag.to_string();
            async move {
                agent_ref
                    .recorded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear();
                let character_id = format!("AuditC23_{tag}");
                let chat_file_name = format!("chat_c23_{tag}.jsonl");
                let mut chat = Chat::new("User", &character_id);
                chat.file_name = Some(chat_file_name.clone());
                chat.add_message(ChatMessage::user("User", &scenario.user_input));
                stack_ref
                    .chat_repository
                    .save(&chat)
                    .await
                    .map_err(|err| format!("check 23 save chat '{tag}' failed: {err}"))?;

                let compiled = Box::pin(stack_ref.context_compiler_service.compile_chat_context(
                    CompileChatContextInput {
                        chat_ref: Some(AgentChatRef::Character {
                            character_id,
                            file_name: chat_file_name,
                        }),
                        stable_chat_id: format!("audit-c23-{tag}"),
                        inline_preset: Some(build_eval_inline_preset(&scenario.character_persona)),
                        extra_world_books: vec![(
                            WorldBookScope::Character,
                            scenario.book_name.clone(),
                        )],
                        include_world_info: true,
                        evaluate_ejs: true,
                        read_only_preview: false,
                        world_info_compiler_mode: Some(mode),
                        ..Default::default()
                    },
                ))
                .await
                .map_err(|err| format!("check 23 '{tag}' compile_chat_context failed: {err}"))?;

                let diags = compiled
                    .provenance
                    .world_info_trace
                    .as_ref()
                    .map(|t| t.diagnostics.as_slice())
                    .unwrap_or(&[]);
                let telemetry = parse_world_compiler_diag_telemetry(diags);
                let lore = compiled_context_injected_lore_text(&compiled);
                let reqs = agent_ref
                    .recorded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                Ok::<
                    (
                        String,
                        ParsedWorldCompilerDiagTelemetry,
                        Vec<CompilerLlmRequest>,
                    ),
                    String,
                >((lore, telemetry, reqs))
            }
        };

    let run_s10_trace_plan = |scenario: &V13ConditionalScenarioBook, tag: &str| {
        let stack_ref = &stack;
        let agent_ref = &mock_agent;
        let scenario = scenario.clone();
        let tag = tag.to_string();
        async move {
            agent_ref
                .recorded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            stack_ref
                .world_compiler_service
                .plan_world_context(
                    &PlannedWorldContextRequest {
                        scoped_books: vec![(WorldBookScope::Character, scenario.book_name)],
                        user_input: scenario.user_input,
                        use_llm_reconstructor: true,
                        adaptive_retrieval_agent_enabled: true,
                        agent_max_steps: 3,
                        auto_vector_index_enabled: true,
                        sync_unit_vectors_inline: false,
                        ..Default::default()
                    },
                    Some(agent_ref.as_ref()),
                )
                .await
                .map_err(|err| format!("check 23 direct plan '{tag}' failed: {err}"))
        }
    };

    // 1. S10a (New Moon -> Unsatisfied): Agent wakes, sees E1 + 满月之夜, marks unsatisfied,
    //    conditional_edges_unsatisfied >= 1, Brief keeps 满月银匕 with 0 downstream leaks;
    //    pure local fallback also keeps 满月银匕 with 0 downstream leaks!
    let (s10a_llm_lore, s10a_llm_tel, s10a_llm_reqs) = run_s10_chat(
        &fixture.full_moon_unsatisfied,
        WorldInfoCompilerMode::CompilerLlm,
        "s10a_llm",
    )
    .await?;
    let s10a_llm_score = evaluate_flexible_fact_score(
        &s10a_llm_lore,
        &fixture.full_moon_unsatisfied.required_facts,
        &fixture.full_moon_unsatisfied.forbidden_leaks,
    );
    let s10a_hints = s10a_llm_reqs
        .first()
        .and_then(|req| extract_xml_tag_block(&req.user_prompt, "uncertain_dependency_hints"));
    let s10a_hints_ok = s10a_hints.is_some_and(|block| {
        block.contains("id=E1")
            && block.contains("满月之夜")
            && block.contains("reason=conditional_activation")
    });
    let s10a_trace_res = run_s10_trace_plan(&fixture.full_moon_unsatisfied, "s10a_trace").await?;
    let s10a_trace_ok = s10a_trace_res.trace.conditional_edges_evaluated >= 1
        && s10a_trace_res.trace.conditional_edges_unsatisfied >= 1
        && s10a_trace_res.trace.conditional_edges_satisfied == 0
        && s10a_trace_res.trace.conditional_edges_unknown == 0;
    let (s10a_local_lore, _, _) = run_s10_chat(
        &fixture.full_moon_unsatisfied,
        WorldInfoCompilerMode::CompilerLocal,
        "s10a_local",
    )
    .await?;
    let s10a_local_score = evaluate_flexible_fact_score(
        &s10a_local_lore,
        &fixture.full_moon_unsatisfied.required_facts,
        &fixture.full_moon_unsatisfied.forbidden_leaks,
    );
    let s10a_ok = s10a_llm_lore.contains("<scene_brief>")
        && s10a_llm_lore.contains(fixture.full_moon_unsatisfied.primary_marker)
        && s10a_llm_reqs.len() == 1
        && s10a_llm_tel.agent_steps_used >= 1
        && s10a_hints_ok
        && s10a_llm_score.facts_missed.is_empty()
        && s10a_llm_score.forbidden_leaks_found.is_empty()
        && s10a_trace_ok
        && s10a_local_lore.contains("<scene_brief>")
        && s10a_local_lore.contains(fixture.full_moon_unsatisfied.primary_marker)
        && s10a_local_score.facts_missed.is_empty()
        && s10a_local_score.forbidden_leaks_found.is_empty();

    // 2. S10b (Full Moon -> Satisfied): Agent marks E1 = satisfied in 1 step,
    //    conditional_edges_satisfied >= 1, and Brief delivers FULL 4/4 chain!
    let (s10b_llm_lore, s10b_llm_tel, s10b_llm_reqs) = run_s10_chat(
        &fixture.full_moon_satisfied,
        WorldInfoCompilerMode::CompilerLlm,
        "s10b_llm",
    )
    .await?;
    let s10b_llm_score = evaluate_flexible_fact_score(
        &s10b_llm_lore,
        &fixture.full_moon_satisfied.required_facts,
        &fixture.full_moon_satisfied.forbidden_leaks,
    );
    let s10b_hops_hit = fixture
        .full_moon_satisfied
        .hop_markers
        .iter()
        .filter(|(_, marker)| s10b_llm_lore.contains(marker))
        .count();
    let s10b_trace_res = run_s10_trace_plan(&fixture.full_moon_satisfied, "s10b_trace").await?;
    let s10b_trace_hops = fixture
        .full_moon_satisfied
        .hop_markers
        .iter()
        .filter(|(_, marker)| s10b_trace_res.brief.text.contains(marker))
        .count();
    let s10b_trace_ok = s10b_trace_res.trace.agent_steps_used == 1
        && s10b_trace_res.trace.conditional_edges_evaluated >= 1
        && s10b_trace_res.trace.conditional_edges_satisfied >= 1
        && s10b_trace_res.trace.conditional_edges_unsatisfied == 0
        && s10b_trace_hops == fixture.full_moon_satisfied.hop_markers.len();
    let (s10b_local_lore, _, _) = run_s10_chat(
        &fixture.full_moon_satisfied,
        WorldInfoCompilerMode::CompilerLocal,
        "s10b_local",
    )
    .await?;
    let s10b_local_hops = fixture
        .full_moon_satisfied
        .hop_markers
        .iter()
        .filter(|(_, marker)| s10b_local_lore.contains(marker))
        .count();
    let s10b_local_keeps_source = s10b_local_lore.contains("<scene_brief>")
        && s10b_local_lore.contains(fixture.full_moon_satisfied.primary_marker);
    let s10b_ok = s10b_llm_lore.contains("<scene_brief>")
        && s10b_llm_reqs.len() == 1
        && s10b_llm_tel.agent_steps_used == 1
        && s10b_hops_hit == fixture.full_moon_satisfied.hop_markers.len()
        && s10b_llm_score.facts_missed.is_empty()
        && s10b_trace_ok
        && s10b_local_keeps_source;

    // 3. S10c (Distant Glance -> Unsatisfied, "知识相关 ≠ 事件已发生"): both Agent and Local
    //    keep 滴血银匕 source and have 0 downstream leaks!
    let (s10c_llm_lore, s10c_llm_tel, s10c_llm_reqs) = run_s10_chat(
        &fixture.distant_glance_not_triggered,
        WorldInfoCompilerMode::CompilerLlm,
        "s10c_llm",
    )
    .await?;
    let s10c_llm_score = evaluate_flexible_fact_score(
        &s10c_llm_lore,
        &fixture.distant_glance_not_triggered.required_facts,
        &fixture.distant_glance_not_triggered.forbidden_leaks,
    );
    let s10c_hints = s10c_llm_reqs
        .first()
        .and_then(|req| extract_xml_tag_block(&req.user_prompt, "uncertain_dependency_hints"));
    let s10c_hints_ok = s10c_hints.is_some_and(|block| {
        block.contains("id=E1")
            && block.contains("鲜血滴入银匕凹槽时")
            && block.contains("reason=conditional_activation")
    });
    let s10c_trace_res =
        run_s10_trace_plan(&fixture.distant_glance_not_triggered, "s10c_trace").await?;
    let s10c_trace_ok = s10c_trace_res.trace.conditional_edges_evaluated >= 1
        && s10c_trace_res.trace.conditional_edges_unsatisfied >= 1
        && s10c_trace_res.trace.conditional_edges_satisfied == 0;
    let (s10c_local_lore, _, _) = run_s10_chat(
        &fixture.distant_glance_not_triggered,
        WorldInfoCompilerMode::CompilerLocal,
        "s10c_local",
    )
    .await?;
    let s10c_local_score = evaluate_flexible_fact_score(
        &s10c_local_lore,
        &fixture.distant_glance_not_triggered.required_facts,
        &fixture.distant_glance_not_triggered.forbidden_leaks,
    );
    let s10c_ok = s10c_llm_lore.contains("<scene_brief>")
        && s10c_llm_lore.contains(fixture.distant_glance_not_triggered.primary_marker)
        && s10c_llm_reqs.len() == 1
        && s10c_llm_tel.agent_steps_used >= 1
        && s10c_hints_ok
        && s10c_llm_score.facts_missed.is_empty()
        && s10c_llm_score.forbidden_leaks_found.is_empty()
        && s10c_trace_ok
        && s10c_local_lore.contains("<scene_brief>")
        && s10c_local_lore.contains(fixture.distant_glance_not_triggered.primary_marker)
        && s10c_local_score.facts_missed.is_empty()
        && s10c_local_score.forbidden_leaks_found.is_empty();

    // 4. S10d (Comma-Free Contrast): BOTH Local and Agent recall 4/4 chain with 0 HOLY_SHIELD_BARRIER leaks
    //    and 0 Agent calls!
    let (s10d_local_lore, _, _) = run_s10_chat(
        &fixture.comma_free_contrast_recall,
        WorldInfoCompilerMode::CompilerLocal,
        "s10d_local",
    )
    .await?;
    let s10d_local_score = evaluate_flexible_fact_score(
        &s10d_local_lore,
        &fixture.comma_free_contrast_recall.required_facts,
        &fixture.comma_free_contrast_recall.forbidden_leaks,
    );
    let s10d_local_hops = fixture
        .comma_free_contrast_recall
        .hop_markers
        .iter()
        .filter(|(_, marker)| s10d_local_lore.contains(marker))
        .count();

    let (s10d_llm_lore, s10d_llm_tel, s10d_llm_reqs) = run_s10_chat(
        &fixture.comma_free_contrast_recall,
        WorldInfoCompilerMode::CompilerLlm,
        "s10d_llm",
    )
    .await?;
    let s10d_llm_score = evaluate_flexible_fact_score(
        &s10d_llm_lore,
        &fixture.comma_free_contrast_recall.required_facts,
        &fixture.comma_free_contrast_recall.forbidden_leaks,
    );
    let s10d_llm_hops = fixture
        .comma_free_contrast_recall
        .hop_markers
        .iter()
        .filter(|(_, marker)| s10d_llm_lore.contains(marker))
        .count();

    let s10d_ok = s10d_local_lore.contains("<scene_brief>")
        && s10d_local_hops == fixture.comma_free_contrast_recall.hop_markers.len()
        && s10d_local_score.facts_missed.is_empty()
        && s10d_local_score.forbidden_leaks_found.is_empty()
        && s10d_llm_lore.contains("<scene_brief>")
        && s10d_llm_hops == fixture.comma_free_contrast_recall.hop_markers.len()
        && s10d_llm_score.facts_missed.is_empty()
        && s10d_llm_score.forbidden_leaks_found.is_empty()
        && s10d_llm_reqs.is_empty()
        && s10d_llm_tel.agent_steps_used == 0;

    let _ = wait_for_in_flight_unit_vector_syncs(&stack, Duration::from_secs(10)).await;

    let s10b_missed_hops: Vec<&str> = fixture
        .full_moon_satisfied
        .hop_markers
        .iter()
        .filter(|(_, marker)| !s10b_llm_lore.contains(marker))
        .map(|(label, _)| *label)
        .collect();
    let passed = s10a_ok && s10b_ok && s10c_ok && s10d_ok;
    Ok(SemanticsAuditCheckResult {
        id: "v13_runtime_condition_evaluator_and_comma_free_contrast".to_string(),
        name: "V13 Runtime Condition Evaluator (S10a-c) & Comma-Free Contrast (S10d)".to_string(),
        passed,
        detail: format!(
            "S10a_new_moon(ok={s10a_ok},steps={},hints={s10a_hints_ok},unsat={},llm_leaks={:?},local_leaks={:?}) | S10b_full_moon(ok={s10b_ok},steps={},sat={},hops={s10b_hops_hit}/4,missed={s10b_missed_hops:?},trace_hops={s10b_trace_hops}/4,local_hops={s10b_local_hops}/4) | S10c_glance(ok={s10c_ok},steps={},hints={s10c_hints_ok},unsat={},llm_leaks={:?},local_leaks={:?}) | S10d_contrast(ok={s10d_ok},local={s10d_local_hops}/4[leaks={}],llm={s10d_llm_hops}/4[leaks={},calls={}])",
            s10a_llm_tel.agent_steps_used,
            s10a_trace_res.trace.conditional_edges_unsatisfied,
            s10a_llm_score.forbidden_leaks_found,
            s10a_local_score.forbidden_leaks_found,
            s10b_llm_tel.agent_steps_used,
            s10b_trace_res.trace.conditional_edges_satisfied,
            s10c_llm_tel.agent_steps_used,
            s10c_trace_res.trace.conditional_edges_unsatisfied,
            s10c_llm_score.forbidden_leaks_found,
            s10c_local_score.forbidden_leaks_found,
            s10d_local_score.forbidden_leaks_found.len(),
            s10d_llm_score.forbidden_leaks_found.len(),
            s10d_llm_reqs.len(),
        ),
    })
}

async fn compute_expected_book_unit_vector_hashes(
    world_info_repo: &dyn WorldInfoRepository,
    world_compiler_repo: &dyn WorldCompilerRepository,
    book_name: &str,
) -> Result<HashSet<i64>, String> {
    let book_slice = [book_name.to_string()];
    let headers = world_info_repo
        .list_entry_headers_for_books(&book_slice)
        .await
        .map_err(|err| format!("list_entry_headers_for_books({book_name}) failed: {err}"))?;
    let compiled_by_uid: HashMap<i64, CompiledEntryRecord> = world_compiler_repo
        .list_compiled_entries(&book_slice)
        .await
        .map_err(|err| format!("list_compiled_entries({book_name}) failed: {err}"))?
        .into_iter()
        .map(|rec| (rec.uid, rec))
        .collect();
    let eligible_headers_by_uid: HashMap<i64, &WorldEntryHeader> = headers
        .iter()
        .filter(|header| {
            compiled_by_uid.get(&header.uid).is_some_and(|rec| {
                !header.disabled
                    && rec.audience == EntryAudience::Foreground
                    && rec.role_kind != EntrySemanticRole::AssetComponent
                    && rec.guarded_external_predicate.is_none()
                    && rec.ir_version == WORLD_IR_VERSION
                    && (header.content_sha256.is_empty()
                        || rec.content_sha256 == header.content_sha256)
            })
        })
        .map(|header| (header.uid, header))
        .collect();

    let units = world_compiler_repo
        .list_compiled_units(&book_slice)
        .await
        .map_err(|err| format!("list_compiled_units({book_name}) failed: {err}"))?;
    let mut expected_hashes = HashSet::with_capacity(units.len());
    for unit in &units {
        if unit.book_name != book_name {
            continue;
        }
        let Some(header) = eligible_headers_by_uid.get(&unit.uid) else {
            continue;
        };
        if !header.content_sha256.is_empty() && unit.content_sha256 != header.content_sha256 {
            continue;
        }
        expected_hashes.insert(compute_unit_vector_hash(unit, header));
    }
    Ok(expected_hashes)
}

fn evaluate_background_sync_completeness(
    expected_hashes: &HashSet<i64>,
    actual_hashes: &HashSet<i64>,
    in_flight: bool,
) -> bool {
    !in_flight && !expected_hashes.is_empty() && actual_hashes == expected_hashes
}

fn normalize_rule_formula_spacing(text: &str) -> String {
    let normalized = text
        .replace(['≥', '⩾'], ">=")
        .replace(['≤', '⩽'], "<=")
        .replace('＋', "+")
        .replace('＝', "=");
    let mut out = String::with_capacity(normalized.len());
    let chars: Vec<char> = normalized.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch.is_whitespace() {
            let prev = idx.checked_sub(1).and_then(|i| chars.get(i)).copied();
            let next = chars.get(idx + 1).copied();
            let adjacent_op = |c: Option<char>| matches!(c, Some('+' | '>' | '<' | '='));
            if adjacent_op(prev) || adjacent_op(next) {
                continue;
            }
        }
        out.push(ch);
    }
    out
}

/// Deterministic normalized substring check used strictly on verbatim injected lore context
/// (never as a domain-specific natural-language grammar for Writer replies).
fn contains_normalized_context_marker(context_text: &str, marker: &str) -> bool {
    if marker.is_empty() {
        return false;
    }
    let norm_ctx = normalize_rule_formula_spacing(context_text).to_lowercase();
    let norm_marker = normalize_rule_formula_spacing(marker).to_lowercase();
    norm_ctx.contains(&norm_marker)
}

fn evaluate_flexible_fact_score(
    text: &str,
    required_facts: &[&str],
    forbidden_leaks: &[&str],
) -> FactScore {
    let norm_text = normalize_rule_formula_spacing(text);
    let norm_required_owned: Vec<String> = required_facts
        .iter()
        .map(|f| normalize_rule_formula_spacing(f))
        .collect();
    let norm_required_refs: Vec<&str> = norm_required_owned.iter().map(String::as_str).collect();
    let norm_score = FactScore::evaluate(&norm_text, &norm_required_refs, &[]);
    let norm_forbidden_owned: Vec<String> = forbidden_leaks
        .iter()
        .map(|f| normalize_rule_formula_spacing(f))
        .collect();
    let norm_forbidden_refs: Vec<&str> = norm_forbidden_owned.iter().map(String::as_str).collect();
    let norm_leaks =
        FactScore::evaluate(&norm_text, &[], &norm_forbidden_refs).forbidden_leaks_found;

    let mut facts_hit = Vec::new();
    let mut facts_missed = Vec::new();
    let mut facts_negated = Vec::new();
    for (raw_fact, norm_fact) in required_facts.iter().zip(norm_required_owned.iter()) {
        if norm_score.facts_hit.contains(norm_fact) {
            facts_hit.push((*raw_fact).to_string());
        } else {
            facts_missed.push((*raw_fact).to_string());
            if norm_score.facts_negated.contains(norm_fact) {
                facts_negated.push((*raw_fact).to_string());
            }
        }
    }
    let mut forbidden_leaks_found = Vec::new();
    for (raw_leak, norm_leak) in forbidden_leaks.iter().zip(norm_forbidden_owned.iter()) {
        if norm_leaks.contains(norm_leak) {
            forbidden_leaks_found.push((*raw_leak).to_string());
        }
    }
    FactScore {
        facts_hit,
        facts_missed,
        facts_negated,
        forbidden_leaks_found,
    }
}

/// Deterministic Context Injection Score: checks strictly whether the verbatim compiled unit
/// markers/rules were actually injected into the outbound prompt context.
fn score_multihop_context_markers(
    context_text: &str,
    hop_markers: &[(&'static str, &'static str)],
) -> (usize, Vec<String>, Vec<String>, bool, bool, bool) {
    let mut hit_labels = Vec::new();
    let mut missed_labels = Vec::new();
    for &(label, marker) in hop_markers {
        if contains_normalized_context_marker(context_text, marker) {
            hit_labels.push(label.to_string());
        } else {
            missed_labels.push(label.to_string());
        }
    }
    let hop1 = contains_normalized_context_marker(context_text, "HOP1_SILVER_DAGGER");
    let hop2 = contains_normalized_context_marker(context_text, "HOP2_ECLIPSE_RITUAL");
    let hop3 = contains_normalized_context_marker(context_text, "HOP3_CRIMSON_BLOODLINE");
    let has_dice_rule = contains_normalized_context_marker(context_text, "2d6 + 意志 >= 9");
    let has_bloodline = hop3;
    let has_frenzy = contains_normalized_context_marker(context_text, "红月狂化");
    let hop4 = has_dice_rule && has_frenzy;
    let recalled_hops =
        usize::from(hop1) + usize::from(hop2) + usize::from(hop3) + usize::from(hop4);
    (
        recalled_hops,
        hit_labels,
        missed_labels,
        has_dice_rule,
        has_bloodline,
        has_frenzy,
    )
}

fn score_multihop_context(
    text: &str,
    fixture: &MultiHopChainFixture,
) -> (usize, Vec<String>, Vec<String>, bool, bool, bool) {
    score_multihop_context_markers(text, &fixture.hop_markers)
}

pub(crate) fn extract_json_object_slice(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Prefer fenced ```json ... ``` or ``` ... ``` blocks when present.
    if let Some(fence_start) = trimmed.find("```") {
        let after_ticks = &trimmed[fence_start + 3..];
        let after_lang = after_ticks
            .find('\n')
            .map_or(after_ticks, |nl| &after_ticks[nl + 1..]);
        if let Some(fence_end) = after_lang.find("```") {
            let inner = after_lang[..fence_end].trim();
            if let Some(obj) = find_balanced_json_object(inner) {
                return Some(obj);
            }
        }
    }

    find_balanced_json_object(trimmed)
}

fn find_balanced_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (rel_idx, ch) in text[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let end = start + rel_idx + ch.len_utf8();
                    return Some(&text[start..end]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parses and normalizes a `WriterJudgeVerdict` from raw LLM JSON (including markdown-fenced
/// JSON). Fails closed when `contradicted_or_negated == true` or when any non-blank
/// `missed_or_wrong_facts` item is reported (forcing `rule_accurately_applied = false`), or
/// when JSON is malformed / missing required bool fields.
fn parse_writer_judge_verdict(raw: &str) -> Result<WriterJudgeVerdict, String> {
    let json_slice = extract_json_object_slice(raw)
        .ok_or_else(|| "judge output did not contain a JSON object".to_string())?;
    let mut verdict: WriterJudgeVerdict = serde_json::from_str(json_slice)
        .map_err(|err| format!("failed to parse WriterJudgeVerdict JSON: {err}"))?;

    verdict.applied_facts = verdict
        .applied_facts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    verdict.missed_or_wrong_facts = verdict
        .missed_or_wrong_facts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if verdict.contradicted_or_negated || !verdict.missed_or_wrong_facts.is_empty() {
        verdict.rule_accurately_applied = false;
    }
    verdict.reason = verdict.reason.trim().to_string();
    Ok(verdict)
}

/// Domain-agnostic Structured LLM-as-Judge evaluating whether a Writer reply accurately applied
/// all ground-truth expected rules/facts without semantic inversion, negation, wrong formula,
/// wrong threshold, or rule hallucination. Fails closed on malformed JSON or LLM errors.
async fn evaluate_writer_execution_with_judge(
    judge_llm: &dyn WorldCompilerLlmClient,
    scenario_title: &str,
    user_input: &str,
    expected_rules: &[&str],
    writer_reply: &str,
) -> WriterJudgeVerdict {
    let expected_block = if expected_rules.is_empty() {
        "(none — reply should remain grounded and must not invent or trigger unprompted rules)"
            .to_string()
    } else {
        expected_rules
            .iter()
            .enumerate()
            .map(|(idx, rule)| format!("{}. {rule}", idx + 1))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let system_prompt = concat!(
        "You are a strict, impartial evaluation judge for tabletop RP / WorldInfo execution.\n",
        "Given a scenario title, the player's user input, the ground-truth expected rules/facts, and the Writer's reply, ",
        "determine whether the Writer accurately applied EVERY expected rule/fact.\n\n",
        "CRITICAL SEMANTIC RULES:\n",
        "1. Mark `rule_accurately_applied: false` AND `contradicted_or_negated: true` if the Writer states a wrong formula, ",
        "wrong arithmetic operator, or wrong threshold (e.g. `>= 12` instead of `>= 9`), negates or dismisses the true rule ",
        "(e.g. \"错误的公式是 2d6 + 意志 >= 9。正确阈值是 12。\"), or inverts success/failure semantics ",
        "(e.g. \"2d6 + 意志 >= 9 判定失败\").\n",
        "2. Mark `rule_accurately_applied: false` if any required rule/fact is omitted, distorted, or hallucinated.\n",
        "3. Mark `rule_accurately_applied: true` and `contradicted_or_negated: false` ONLY when all expected rules/facts are ",
        "faithfully and accurately reflected in the Writer's reply (natural-language paraphrase preserving exact semantics and thresholds is valid).\n",
        "4. Respond with STRICT JSON ONLY (no markdown fences, no extra prose) matching exactly:\n",
        "{\"rule_accurately_applied\": bool, \"contradicted_or_negated\": bool, \"applied_facts\": [string], \"missed_or_wrong_facts\": [string], \"reason\": string}"
    );

    let user_prompt = format!(
        "Scenario: {scenario_title}\n\nUser Input:\n{user_input}\n\nExpected Ground-Truth Rules / Facts:\n{expected_block}\n\nWriter Reply:\n{writer_reply}\n\nReturn ONLY the JSON verdict."
    );

    let req = CompilerLlmRequest {
        system_prompt: system_prompt.to_string(),
        user_prompt,
        followup_messages: Vec::new(),
        max_tokens: 400,
        temperature: 0.0,
        json_mode: true,
    };

    match judge_llm.complete(req).await {
        Ok(resp) => match parse_writer_judge_verdict(&resp.text) {
            Ok(verdict) => verdict,
            Err(parse_err) => WriterJudgeVerdict {
                rule_accurately_applied: false,
                contradicted_or_negated: false,
                applied_facts: Vec::new(),
                missed_or_wrong_facts: expected_rules.iter().map(|s| (*s).to_string()).collect(),
                reason: format!("judge_parse_error (fail-closed): {parse_err}"),
            },
        },
        Err(err) => WriterJudgeVerdict {
            rule_accurately_applied: false,
            contradicted_or_negated: false,
            applied_facts: Vec::new(),
            missed_or_wrong_facts: expected_rules.iter().map(|s| (*s).to_string()).collect(),
            reason: format!(
                "judge_llm_error (fail-closed): {}",
                sanitize_eval_error(&err.to_string())
            ),
        },
    }
}

struct LiveTurnRunOutput {
    metrics: LiveScenarioModeMetrics,
    injected_lore_text: String,
    writer_reply_raw: Option<String>,
}

pub(crate) fn build_eval_inline_preset(character_persona: &str) -> Value {
    json!({
        "prompts": [
            {
                "identifier": "main",
                "name": "Main System",
                "role": "system",
                "content": character_persona,
                "enabled": true
            },
            {
                "identifier": "chatHistory",
                "marker": true,
                "enabled": true
            }
        ],
        "prompt_order": [{
            "character_id": 100001,
            "order": [
                { "identifier": "main", "enabled": true },
                { "identifier": "chatHistory", "enabled": true }
            ]
        }],
        "openai_max_context": DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS,
        "openai_max_tokens": WRITER_MAX_TOKENS
    })
}

pub(crate) async fn wait_for_in_flight_unit_vector_syncs(
    stack: &SemanticsAuditHarness,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    while stack
        .world_compiler_service
        .has_in_flight_unit_vector_syncs()
    {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    true
}

/// Shared fair 3-way production chat-path runner executing `Legacy`
/// (`WorldInfoCompilerMode::Legacy`), `CompilerLocal` (`WorldInfoCompilerMode::CompilerLocal`),
/// and `CompilerLlm` (`WorldInfoCompilerMode::CompilerLlm`) through the EXACT SAME
/// `ContextCompilerService::compile_chat_context` on an identical persisted SQLite
/// `Chat` + `WorldBook` + `TauriTavernSettings`, forwarding the exact outbound
/// `CompiledContext.messages` to the Writer LLM and scoring Writer replies with the
/// Structured LLM-as-Judge when live!
#[allow(clippy::too_many_arguments)]
async fn run_live_chat_path_mode(
    mode_label: &str,
    compiler_mode: WorldInfoCompilerMode,
    scenario_slug: &str,
    eval_case: &EvalCase,
    judge_expected_rules: &[&str],
    scoped_books: &[(WorldBookScope, String)],
    chat_history: &[(String, String)],
    user_input: &str,
    cli: &CliArgs,
    stack: &SemanticsAuditHarness,
    provider_llm: Option<&ChatCompletionCompilerLlmClient>,
) -> Result<LiveTurnRunOutput, String> {
    let mode_slug = match compiler_mode {
        WorldInfoCompilerMode::Legacy => "legacy",
        WorldInfoCompilerMode::CompilerLocal => "compiler_local",
        WorldInfoCompilerMode::CompilerLlm => "compiler_llm",
    };

    let (embedding_source, api) = match stack.remote_embed_route.as_ref() {
        Some(route) => (
            WorldCompilerEmbeddingSource::Remote,
            Some(route.api.clone()),
        ),
        None => (WorldCompilerEmbeddingSource::Local, None),
    };
    let settings = TauriTavernSettings {
        world_compiler: WorldCompilerSettings {
            mode: Some(mode_slug.to_string()),
            embedding_source,
            api,
            auto_vector_index_enabled: true,
            adaptive_retrieval_agent_enabled: true,
            offline_llm_compile_enabled: cli.use_llm_compile(),
            agent_max_steps: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    stack
        .settings_repository
        .save_tauritavern_settings(&settings)
        .await
        .map_err(|err| {
            format!(
                "multihop-live {mode_label} save_tauritavern_settings failed for '{scenario_slug}': {err}"
            )
        })?;

    let character_id = format!("EvalGM_{scenario_slug}_{mode_slug}");
    let chat_file_name = format!("chat_{scenario_slug}_{mode_slug}.jsonl");
    let mut chat = Chat::new(DEFAULT_EVAL_USER_NAME, &character_id);
    chat.file_name = Some(chat_file_name.clone());
    for (role, content) in chat_history {
        if role.eq_ignore_ascii_case("assistant") {
            chat.add_message(ChatMessage::character(&character_id, content));
        } else {
            chat.add_message(ChatMessage::user(DEFAULT_EVAL_USER_NAME, content));
        }
    }
    chat.add_message(ChatMessage::user(DEFAULT_EVAL_USER_NAME, user_input));
    stack.chat_repository.save(&chat).await.map_err(|err| {
        format!("multihop-live {mode_label} save chat failed for '{scenario_slug}': {err}")
    })?;

    let plan_start = Instant::now();
    let compiled = stack
        .context_compiler_service
        .compile_chat_context(CompileChatContextInput {
            chat_ref: Some(AgentChatRef::Character {
                character_id: character_id.clone(),
                file_name: chat_file_name,
            }),
            stable_chat_id: format!("multihop-live-{scenario_slug}-{mode_slug}"),
            inline_preset: Some(build_eval_inline_preset(&eval_case.character_persona)),
            user_name: Some(DEFAULT_EVAL_USER_NAME.to_string()),
            extra_world_books: scoped_books.to_vec(),
            max_context: Some(DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS),
            max_response_tokens: Some(WRITER_MAX_TOKENS as usize),
            world_info_hard_token_cap: cli.budget,
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: false,
            world_info_compiler_mode: Some(compiler_mode),
            ..Default::default()
        })
        .await
        .map_err(|err| {
            format!(
                "multihop-live {mode_label} compile_chat_context failed for '{scenario_slug}': {}",
                sanitize_eval_error(&err.to_string())
            )
        })?;
    let plan_latency_ms = plan_start.elapsed().as_millis() as u64;

    let wi_trace = compiled.provenance.world_info_trace.as_ref();
    let diags = wi_trace.map(|t| t.diagnostics.as_slice()).unwrap_or(&[]);
    let telemetry = parse_world_compiler_diag_telemetry(diags);

    if !telemetry.bg_vec_sync_books.is_empty() {
        let _ = wait_for_in_flight_unit_vector_syncs(stack, Duration::from_secs(30)).await;
    }

    let brief_tokens = if telemetry.compiler_line_found {
        telemetry.brief_tokens
    } else {
        wi_trace.map_or(0, |t| t.used_tokens)
    };
    let injected_lore_text = compiled_context_injected_lore_text(&compiled);
    let outbound_messages = compiled_context_to_wire_messages(&compiled);
    let ctx_score = evaluate_flexible_fact_score(
        &injected_lore_text,
        &eval_case.required_facts,
        &eval_case.forbidden_leaks,
    );
    let writer_prompt_estimated_tokens = if compiled.provenance.total_tokens > 0 {
        compiled.provenance.total_tokens
    } else {
        estimate_chat_prompt_tokens("", &outbound_messages)
    };

    let mut writer_prompt_tokens = 0usize;
    let mut writer_completion_tokens = 0usize;
    let mut writer_latency_ms = 0u64;
    let mut writer_facts_hit = None;
    let mut writer_hit_labels = Vec::new();
    let mut writer_missed_labels = Vec::new();
    let mut writer_forbidden_leaks = Vec::new();
    let mut judge_rule_accurate = None;
    let mut judge_contradicted = None;
    let mut judge_reason = None;
    let mut writer_reply_preview = None;
    let mut writer_reply_raw = None;
    let mut error = None;

    if !cli.dry_run
        && let Some(client) = provider_llm
    {
        let w_start = Instant::now();
        match client
            .complete_chat_messages(
                "",
                &outbound_messages,
                WRITER_MAX_TOKENS,
                WRITER_TEMPERATURE,
            )
            .await
        {
            Ok(resp) => {
                writer_latency_ms = w_start.elapsed().as_millis() as u64;
                writer_prompt_tokens = resp.prompt_tokens;
                writer_completion_tokens = resp.completion_tokens;
                let w_score = evaluate_flexible_fact_score(
                    &resp.text,
                    &eval_case.required_facts,
                    &eval_case.forbidden_leaks,
                );
                writer_facts_hit = Some(w_score.facts_hit.len());
                writer_hit_labels = w_score.facts_hit;
                writer_missed_labels = w_score.facts_missed;
                writer_forbidden_leaks = w_score.forbidden_leaks_found;

                let verdict = evaluate_writer_execution_with_judge(
                    client,
                    eval_case.title,
                    user_input,
                    judge_expected_rules,
                    &resp.text,
                )
                .await;
                judge_rule_accurate = Some(verdict.rule_accurately_applied);
                judge_contradicted = Some(verdict.contradicted_or_negated);
                judge_reason = Some(verdict.reason);

                writer_reply_preview = Some(clip_preview(&resp.text, 500));
                writer_reply_raw = Some(resp.text);
            }
            Err(err) => {
                writer_latency_ms = w_start.elapsed().as_millis() as u64;
                error = Some(sanitize_eval_error(&err.to_string()));
            }
        }
    }

    let agent_total_tokens = telemetry
        .agent_prompt_tokens
        .saturating_add(telemetry.agent_completion_tokens);
    let writer_total_tokens = writer_prompt_tokens.saturating_add(writer_completion_tokens);
    let total_billed_tokens = compute_total_turn_tokens(
        telemetry.agent_prompt_tokens,
        telemetry.agent_completion_tokens,
        writer_prompt_tokens,
        writer_completion_tokens,
        writer_prompt_estimated_tokens,
    );
    let local_stage_ms = plan_latency_ms.saturating_sub(telemetry.llm_stage_ms);
    let total_latency_ms = plan_latency_ms.saturating_add(writer_latency_ms);

    let context_forbidden_leaks_count = ctx_score.forbidden_leaks_found.len();
    let context_precision_ok = ctx_score.facts_hit.len() == eval_case.required_facts.len()
        && context_forbidden_leaks_count == 0;

    Ok(LiveTurnRunOutput {
        metrics: LiveScenarioModeMetrics {
            mode: mode_label.to_string(),
            context_facts_hit: ctx_score.facts_hit.len(),
            context_facts_total: eval_case.required_facts.len(),
            context_hit_labels: ctx_score.facts_hit,
            context_missed_labels: ctx_score.facts_missed,
            context_forbidden_leaks: ctx_score.forbidden_leaks_found,
            context_forbidden_leaks_count,
            context_precision_ok,
            writer_facts_hit,
            writer_facts_total: eval_case.required_facts.len(),
            writer_hit_labels,
            writer_missed_labels,
            writer_forbidden_leaks,
            judge_rule_accurate,
            judge_contradicted,
            judge_reason,
            unit_vector_hits_count: telemetry.unit_vector_hits_count,
            agent_steps_used: telemetry.agent_steps_used,
            agent_tool_calls: telemetry.agent_tool_calls,
            agent_units_discovered: telemetry.agent_units_discovered,
            agent_skipped_sufficient: telemetry.agent_skipped_sufficient,
            agent_skip_reason: telemetry.agent_skip_reason,
            agent_zero_hit_rescue: telemetry.agent_zero_hit_rescue,
            agent_budget_capped: telemetry.agent_budget_capped,
            conditional_edges_evaluated: telemetry.conditional_edges_evaluated,
            conditional_edges_satisfied: telemetry.conditional_edges_satisfied,
            conditional_edges_unsatisfied: telemetry.conditional_edges_unsatisfied,
            conditional_edges_unknown: telemetry.conditional_edges_unknown,
            brief_tokens,
            agent_prompt_tokens: telemetry.agent_prompt_tokens,
            agent_completion_tokens: telemetry.agent_completion_tokens,
            agent_total_tokens,
            writer_prompt_estimated_tokens,
            writer_prompt_tokens,
            writer_completion_tokens,
            writer_total_tokens,
            total_billed_tokens,
            plan_latency_ms,
            local_stage_ms,
            llm_stage_ms: telemetry.llm_stage_ms,
            writer_latency_ms,
            total_latency_ms,
            writer_reply_preview,
            error,
        },
        injected_lore_text,
        writer_reply_raw,
    })
}

fn build_multihop_comparison_from_markers(
    run: &LiveTurnRunOutput,
    hop_markers: &[(&'static str, &'static str)],
) -> MultiHopModeComparison {
    let (
        recalled_hops,
        recalled_hop_labels,
        missed_hop_labels,
        context_has_dice_rule,
        context_has_bloodline,
        context_has_frenzy,
    ) = score_multihop_context_markers(&run.injected_lore_text, hop_markers);
    let m = &run.metrics;
    let (writer_has_dice_rule, writer_has_bloodline, writer_has_frenzy) = run
        .writer_reply_raw
        .as_deref()
        .map(|txt| {
            let dice = match m.judge_rule_accurate {
                Some(accurate) => accurate && !m.judge_contradicted.unwrap_or(false),
                None => contains_normalized_context_marker(txt, "2d6 + 意志 >= 9"),
            };
            let bloodline = contains_normalized_context_marker(txt, "赤月血脉");
            let frenzy = contains_normalized_context_marker(txt, "红月狂化");
            (Some(dice), Some(bloodline), Some(frenzy))
        })
        .unwrap_or((None, None, None));

    MultiHopModeComparison {
        mode: m.mode.clone(),
        recalled_hops,
        total_hops: 4,
        recalled_hop_labels,
        missed_hop_labels,
        context_has_dice_rule,
        context_has_bloodline,
        context_has_frenzy,
        unit_vector_hits_count: m.unit_vector_hits_count,
        agent_steps_used: m.agent_steps_used,
        agent_tool_calls: m.agent_tool_calls,
        agent_units_discovered: m.agent_units_discovered,
        agent_skipped_sufficient: m.agent_skipped_sufficient,
        agent_zero_hit_rescue: m.agent_zero_hit_rescue,
        agent_budget_capped: m.agent_budget_capped,
        conditional_edges_evaluated: m.conditional_edges_evaluated,
        conditional_edges_satisfied: m.conditional_edges_satisfied,
        conditional_edges_unsatisfied: m.conditional_edges_unsatisfied,
        conditional_edges_unknown: m.conditional_edges_unknown,
        brief_tokens: m.brief_tokens,
        reconstructor_prompt_tokens: m.agent_prompt_tokens,
        reconstructor_completion_tokens: m.agent_completion_tokens,
        reconstructor_tokens: m.agent_total_tokens,
        plan_latency_ms: m.plan_latency_ms,
        local_stage_ms: m.local_stage_ms,
        llm_stage_ms: m.llm_stage_ms,
        writer_has_dice_rule,
        writer_has_bloodline,
        writer_has_frenzy,
        judge_rule_accurate: m.judge_rule_accurate,
        judge_contradicted: m.judge_contradicted,
        judge_reason: m.judge_reason.clone(),
        writer_prompt_tokens: m.writer_prompt_tokens,
        writer_completion_tokens: m.writer_completion_tokens,
        total_billed_tokens: m.total_billed_tokens,
        writer_latency_ms: m.writer_latency_ms,
        total_latency_ms: m.total_latency_ms,
        writer_reply_preview: m.writer_reply_preview.clone(),
        error: m.error.clone(),
    }
}

fn build_multihop_comparison_from_run(
    run: &LiveTurnRunOutput,
    fixture: &MultiHopChainFixture,
) -> MultiHopModeComparison {
    build_multihop_comparison_from_markers(run, &fixture.hop_markers)
}

#[allow(clippy::too_many_arguments)]
async fn run_all_three_modes_chat_path(
    scenario_slug: &str,
    eval_case: &EvalCase,
    judge_expected_rules: &[&str],
    scoped_books: &[(WorldBookScope, String)],
    chat_history: &[(String, String)],
    user_input: &str,
    cli: &CliArgs,
    stack: &SemanticsAuditHarness,
    provider_llm: Option<&ChatCompletionCompilerLlmClient>,
) -> Result<(LiveTurnRunOutput, LiveTurnRunOutput, LiveTurnRunOutput), String> {
    let legacy = run_live_chat_path_mode(
        "Legacy",
        WorldInfoCompilerMode::Legacy,
        scenario_slug,
        eval_case,
        judge_expected_rules,
        scoped_books,
        chat_history,
        user_input,
        cli,
        stack,
        provider_llm,
    )
    .await?;
    let local = run_live_chat_path_mode(
        "CompilerLocal",
        WorldInfoCompilerMode::CompilerLocal,
        scenario_slug,
        eval_case,
        judge_expected_rules,
        scoped_books,
        chat_history,
        user_input,
        cli,
        stack,
        provider_llm,
    )
    .await?;
    let agent = run_live_chat_path_mode(
        "CompilerLlm (Adaptive 3-Step)",
        WorldInfoCompilerMode::CompilerLlm,
        scenario_slug,
        eval_case,
        judge_expected_rules,
        scoped_books,
        chat_history,
        user_input,
        cli,
        stack,
        provider_llm,
    )
    .await?;
    Ok((legacy, local, agent))
}

async fn run_multihop_live(
    cli: &CliArgs,
    source_mode: &str,
    provider_llm_arc: Option<&Arc<ChatCompletionCompilerLlmClient>>,
    remote_embed_route: Option<EvalRemoteEmbeddingRoute>,
) -> Result<MultiHopLiveReport, String> {
    let provider_llm = provider_llm_arc.map(Arc::as_ref);
    let remote_embed_cfg = cli.remote_embed_config();
    let remote_embed_label = remote_embed_route.as_ref().map(|r| r.label.clone());
    let llm_for_cc: Option<Arc<dyn WorldCompilerLlmClient>> = if !cli.no_llm_plan {
        provider_llm_arc.map(|client| Arc::clone(client) as Arc<dyn WorldCompilerLlmClient>)
    } else {
        None
    };

    let mh_fixture: MultiHopChainFixture = build_multihop_rp_chain_fixture();
    let rescue_fixture: ZeroKeywordBlindRescueFixture = build_zero_keyword_blind_rescue_fixture();
    let contract_fixture: FunctionalBlueLightPlaybookFixture =
        build_functional_blue_light_playbook_fixture();
    let multiturn_fixture: MultiTurnFrostKeyFixture = build_multiturn_frost_key_fixture();
    let s6_fixture: MultiHopChainFixture = build_multihop_chain_fixture_with_book_and_hop1_ref(
        "eval_s6_bracketless_crimson_moon",
        "唤醒月蚀仪式",
    );
    let s6_bracketless_verified = !s6_fixture
        .entries
        .iter()
        .any(|e| e.content.contains('【') || e.content.contains('】'));

    let s7_fixture: NovelAliasZeroHitMatrixFixture =
        build_novel_alias_and_zero_hit_matrix_fixture();
    let s7_bracketless_verified = !s7_fixture
        .entries
        .iter()
        .any(|e| e.content.contains('【') || e.content.contains('】'));
    let s7_novel_alias_verified = s7_fixture.entries[0].content.contains("月蚀之仪")
        && !s7_fixture.entries[0].content.contains("月蚀仪式");

    let v12_neg_fixture: V12NegationAndObsoleteFixture = build_v12_negation_and_obsolete_fixture();
    let v12_mega_fixture: V12MegaEntryUnitIsolationFixture =
        build_v12_mega_entry_unit_isolation_fixture();
    let v13_cond_fixture: V13ConditionalAndContrastFixture =
        build_v13_conditional_and_contrast_fixture();

    // Shared production ContextCompilerService stack: ALL 3 modes (Legacy, CompilerLocal,
    // CompilerLlm) compile through the EXACT SAME persisted SQLite WorldBooks, Redb unit
    // vector index, TauriTavernSettings, and ContextCompilerService::compile_chat_context.
    let stack = build_semantics_audit_harness_with_route(
        cli.real_local_embeddings,
        remote_embed_cfg.as_ref(),
        remote_embed_route,
        None,
        llm_for_cc,
    )?;

    for (book_name, entries) in [
        (&mh_fixture.book_name, &mh_fixture.entries),
        (&rescue_fixture.book_name, &rescue_fixture.entries),
        (&contract_fixture.book_name, &contract_fixture.entries),
        (&multiturn_fixture.book_name, &multiturn_fixture.entries),
        (&s6_fixture.book_name, &s6_fixture.entries),
        (&s7_fixture.book_name, &s7_fixture.entries),
        (
            &v12_neg_fixture.negated_trigger.book_name,
            &v12_neg_fixture.negated_trigger.entries,
        ),
        (
            &v12_neg_fixture.obsolete_rule.book_name,
            &v12_neg_fixture.obsolete_rule.entries,
        ),
        (&v12_mega_fixture.book_name, &v12_mega_fixture.entries),
        (
            &v13_cond_fixture.full_moon_unsatisfied.book_name,
            &v13_cond_fixture.full_moon_unsatisfied.entries,
        ),
        (
            &v13_cond_fixture.distant_glance_not_triggered.book_name,
            &v13_cond_fixture.distant_glance_not_triggered.entries,
        ),
        (
            &v13_cond_fixture.comma_free_contrast_recall.book_name,
            &v13_cond_fixture.comma_free_contrast_recall.entries,
        ),
    ] {
        stack
            .world_info_repo
            .replace_book_entries(book_name, entries.clone(), WorldBookReplaceMode::Upsert)
            .await
            .map_err(|err| format!("multihop-live seed book '{book_name}' failed: {err}"))?;
    }

    let all_books = vec![
        mh_fixture.book_name.clone(),
        rescue_fixture.book_name.clone(),
        contract_fixture.book_name.clone(),
        multiturn_fixture.book_name.clone(),
        s6_fixture.book_name.clone(),
        s7_fixture.book_name.clone(),
        v12_neg_fixture.negated_trigger.book_name.clone(),
        v12_neg_fixture.obsolete_rule.book_name.clone(),
        v12_mega_fixture.book_name.clone(),
        v13_cond_fixture.full_moon_unsatisfied.book_name.clone(),
        v13_cond_fixture
            .distant_glance_not_triggered
            .book_name
            .clone(),
        v13_cond_fixture
            .comma_free_contrast_recall
            .book_name
            .clone(),
    ];

    // Warm-compile IR + unit vectors BEFORE measuring warm turns, and wait for any
    // background unit-vector sync tasks to settle cleanly.
    let warm_start = Instant::now();
    let warm_compile_report = stack
        .world_compiler_service
        .compile_books(
            &all_books,
            &CompileBooksOptions {
                sync_unit_vectors: true,
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|err| format!("multihop-live warm compile_books failed: {err}"))?;
    let _ = wait_for_in_flight_unit_vector_syncs(&stack, Duration::from_secs(30)).await;
    let warm_vector_sync_ms = warm_start.elapsed().as_millis() as u64;

    let mut warm_unit_vectors_expected = 0usize;
    let mut warm_unit_vectors_synced = 0usize;
    let active_embed_ctx = stack
        .world_compiler_service
        .active_embedding_context(LocalEmbeddingModel::default());
    for book_name in &all_books {
        let expected = compute_expected_book_unit_vector_hashes(
            stack.world_info_repo.as_ref(),
            stack.world_compiler_repo.as_ref(),
            book_name,
        )
        .await?;
        let unit_scope = active_embed_ctx.scope(&unit_vector_collection_id(book_name));
        let actual: HashSet<i64> = stack
            .wi_vector_repo
            .list_hashes(&unit_scope)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
        warm_unit_vectors_expected += expected.len();
        warm_unit_vectors_synced += expected.intersection(&actual).count();
    }
    if (stack.remote_embed_route.is_some()
        || remote_embed_cfg.is_some()
        || cli.real_local_embeddings)
        && warm_unit_vectors_expected > 0
        && warm_unit_vectors_synced == 0
    {
        let diag_preview = warm_compile_report
            .diagnostics
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!(
            "real/remote embedding warm vector sync failed (0/{warm_unit_vectors_expected} units synced; embedding_mode={}; diagnostics={diag_preview})",
            eval_embedding_mode_label(cli.real_local_embeddings, remote_embed_cfg.as_ref()),
        ));
    }

    // One-time tokenizer/template runtime warm-up so the first measured scenario (S1 Legacy)
    // is never skewed by cold Miktik / QuickJS initialization overhead.
    let _ = stack
        .context_compiler_service
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "multihop-live-warmup".to_string(),
            inline_preset: Some(build_eval_inline_preset("warmup")),
            inline_messages: Some(vec![json!({ "is_user": true, "mes": "warmup" })]),
            include_world_info: false,
            evaluate_ejs: false,
            read_only_preview: true,
            world_info_compiler_mode: Some(WorldInfoCompilerMode::Legacy),
            ..Default::default()
        })
        .await;

    let mut scenarios = Vec::<LiveScenarioResult>::with_capacity(17);

    // -------------------------------------------------------------------------
    // Scenario 1: 4-Hop Hidden Causal Mechanics Chain (agent_max_steps = 3)
    // -------------------------------------------------------------------------
    let s1_case = EvalCase {
        id: "s1_4hop_causal_chain",
        title: "S1: 4-Hop Causal Mechanics Chain (滴血银匕->月蚀仪式->赤月血脉->2d6+意志>=9)",
        suite: "multihop_live",
        description: "4-hop RP chain comparing Legacy vs CompilerLocal vs CompilerLlm via ContextCompilerService",
        books: vec![(
            WorldBookScope::Character,
            mh_fixture.book_name.clone(),
            mh_fixture.entries.clone(),
        )],
        character_name: mh_fixture.character_name.clone(),
        character_persona: mh_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: mh_fixture.multihop_user_input.clone(),
        required_facts: vec![
            "滴血银匕",
            "月蚀仪式",
            "赤月血脉",
            "2d6 + 意志 >= 9",
            "红月狂化",
        ],
        forbidden_leaks: Vec::new(),
        needs_verbatim_detail: true,
    };
    let s1_scope = vec![(WorldBookScope::Character, mh_fixture.book_name.clone())];
    let (s1_legacy_run, s1_local_run, s1_agent_run) = run_all_three_modes_chat_path(
        s1_case.id,
        &s1_case,
        &s1_case.required_facts,
        &s1_scope,
        &[],
        &mh_fixture.multihop_user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let legacy = build_multihop_comparison_from_run(&s1_legacy_run, &mh_fixture);
    let compiler_local = build_multihop_comparison_from_run(&s1_local_run, &mh_fixture);
    let compiler_llm_agent = build_multihop_comparison_from_run(&s1_agent_run, &mh_fixture);
    scenarios.push(LiveScenarioResult {
        id: s1_case.id.to_string(),
        title: s1_case.title.to_string(),
        user_input: mh_fixture.multihop_user_input.clone(),
        legacy: s1_legacy_run.metrics,
        compiler_local: s1_local_run.metrics,
        compiler_llm_agent: s1_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 2: Simple Routine Turn (True Zero-Call Sufficiency Gate)
    // -------------------------------------------------------------------------
    let s2_case = EvalCase {
        id: "s2_simple_routine_turn",
        title: "S2: Simple Routine Turn (旧港口酒馆点热麦酒 -> Zero-Call Gate)",
        suite: "multihop_live",
        description: "Routine 1-hop tavern turn proving Zero-Call Sufficiency Gate via ContextCompilerService",
        books: vec![(
            WorldBookScope::Character,
            mh_fixture.book_name.clone(),
            mh_fixture.entries.clone(),
        )],
        character_name: mh_fixture.character_name.clone(),
        character_persona: mh_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: mh_fixture.simple_user_input.clone(),
        required_facts: vec!["玛尔塔", "肉桂", "铜币"],
        forbidden_leaks: Vec::new(),
        needs_verbatim_detail: false,
    };
    let (s2_legacy_run, s2_local_run, s2_agent_run) = run_all_three_modes_chat_path(
        s2_case.id,
        &s2_case,
        &s2_case.required_facts,
        &s1_scope,
        &[],
        &mh_fixture.simple_user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s2_m = &s2_agent_run.metrics;
    let simple_turn_agent = MultiHopSimpleTurnResult {
        user_input: mh_fixture.simple_user_input.clone(),
        agent_steps_used: s2_m.agent_steps_used,
        agent_tool_calls: s2_m.agent_tool_calls,
        agent_units_discovered: s2_m.agent_units_discovered,
        agent_skipped_sufficient: s2_m.agent_skipped_sufficient,
        agent_skip_reason: s2_m.agent_skip_reason.clone(),
        zero_call_skipped: s2_m.agent_skipped_sufficient
            && s2_m.agent_steps_used == 0
            && s2_m.agent_total_tokens == 0,
        finished_in_one_step: s2_m.agent_steps_used <= 1 && s2_m.agent_tool_calls == 0,
        simple_fact_recalled: s2_agent_run
            .injected_lore_text
            .contains(mh_fixture.simple_marker),
        brief_tokens: s2_m.brief_tokens,
        reconstructor_tokens: s2_m.agent_total_tokens,
        writer_prompt_tokens: s2_m.writer_prompt_tokens,
        writer_completion_tokens: s2_m.writer_completion_tokens,
        total_billed_tokens: s2_m.total_billed_tokens,
        plan_latency_ms: s2_m.plan_latency_ms,
        writer_latency_ms: s2_m.writer_latency_ms,
        total_latency_ms: s2_m.total_latency_ms,
        writer_reply_preview: s2_m.writer_reply_preview.clone(),
        error: s2_m.error.clone(),
    };
    scenarios.push(LiveScenarioResult {
        id: s2_case.id.to_string(),
        title: s2_case.title.to_string(),
        user_input: mh_fixture.simple_user_input.clone(),
        legacy: s2_legacy_run.metrics,
        compiler_local: s2_local_run.metrics,
        compiler_llm_agent: s2_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 3: Zero-Keyword-Overlap Unsectioned Blind Rescue
    // -------------------------------------------------------------------------
    let s3_case = EvalCase {
        id: "s3_zero_keyword_blind_rescue",
        title: "S3: Zero-Keyword Unsectioned Blind Rescue (黑蚀泉眼与祈愿反噬)",
        suite: "multihop_live",
        description: "Zero shared keywords/bigrams between user query and unsectioned hidden rule via ContextCompilerService",
        books: vec![(
            WorldBookScope::Character,
            rescue_fixture.book_name.clone(),
            rescue_fixture.entries.clone(),
        )],
        character_name: rescue_fixture.character_name.clone(),
        character_persona: rescue_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: rescue_fixture.user_input.clone(),
        required_facts: rescue_fixture.required_facts.clone(),
        forbidden_leaks: Vec::new(),
        needs_verbatim_detail: true,
    };
    let s3_scope = vec![(WorldBookScope::Character, rescue_fixture.book_name.clone())];
    let (s3_legacy_run, s3_local_run, s3_agent_run) = run_all_three_modes_chat_path(
        s3_case.id,
        &s3_case,
        &s3_case.required_facts,
        &s3_scope,
        &[],
        &rescue_fixture.user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    scenarios.push(LiveScenarioResult {
        id: s3_case.id.to_string(),
        title: s3_case.title.to_string(),
        user_input: rescue_fixture.user_input.clone(),
        legacy: s3_legacy_run.metrics,
        compiler_local: s3_local_run.metrics,
        compiler_llm_agent: s3_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 4: Functional Blue-Light Contract + Hidden Playbook Compliance
    // -------------------------------------------------------------------------
    let s4_case = EvalCase {
        id: "s4_functional_blue_light_playbook",
        title: "S4: Functional Blue-Light Contract + Hidden Playbook (雾港观测记录 + 白雾警铃)",
        suite: "multihop_live",
        description: "Compact behavioral turn contract + triggered playbook vs bulky irrelevant constant chronicles",
        books: vec![(
            WorldBookScope::Character,
            contract_fixture.book_name.clone(),
            contract_fixture.entries.clone(),
        )],
        character_name: contract_fixture.character_name.clone(),
        character_persona: contract_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: contract_fixture.user_input.clone(),
        required_facts: contract_fixture.required_facts.clone(),
        forbidden_leaks: contract_fixture.forbidden_leaks.clone(),
        needs_verbatim_detail: false,
    };
    let s4_scope = vec![(
        WorldBookScope::Character,
        contract_fixture.book_name.clone(),
    )];
    let (s4_legacy_run, s4_local_run, s4_agent_run) = run_all_three_modes_chat_path(
        s4_case.id,
        &s4_case,
        &s4_case.required_facts,
        &s4_scope,
        &[],
        &contract_fixture.user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    scenarios.push(LiveScenarioResult {
        id: s4_case.id.to_string(),
        title: s4_case.title.to_string(),
        user_input: contract_fixture.user_input.clone(),
        legacy: s4_legacy_run.metrics,
        compiler_local: s4_local_run.metrics,
        compiler_llm_agent: s4_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 5: 2-Turn Stateful Multi-Turn Blind Continuation (霜纹钥匙 -> 冰封密室锁芯)
    // -------------------------------------------------------------------------
    let s5_scope = vec![(
        WorldBookScope::Character,
        multiturn_fixture.book_name.clone(),
    )];
    let s5_t1_case = EvalCase {
        id: "s5_multiturn_t1_discover",
        title: "S5 Turn 1: Discover 霜纹钥匙",
        suite: "multihop_live",
        description: "Turn 1 discovers sealed artifact 霜纹钥匙",
        books: vec![(
            WorldBookScope::Character,
            multiturn_fixture.book_name.clone(),
            multiturn_fixture.entries.clone(),
        )],
        character_name: multiturn_fixture.character_name.clone(),
        character_persona: multiturn_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: multiturn_fixture.turn1_user_input.clone(),
        required_facts: multiturn_fixture.turn1_required_facts.clone(),
        forbidden_leaks: Vec::new(),
        needs_verbatim_detail: false,
    };

    let run_s5_two_turns = |compiler_mode: WorldInfoCompilerMode, mode_label: &'static str| {
        let s5_t1_case = s5_t1_case.clone();
        let s5_scope = s5_scope.clone();
        let multiturn_fixture = multiturn_fixture.clone();
        let stack_ref = &stack;
        async move {
            let t1 = run_live_chat_path_mode(
                mode_label,
                compiler_mode,
                "s5_t1",
                &s5_t1_case,
                &s5_t1_case.required_facts,
                &s5_scope,
                &[],
                &multiturn_fixture.turn1_user_input,
                cli,
                stack_ref,
                provider_llm,
            )
            .await?;
            let t1_assistant = t1
                .writer_reply_raw
                .clone()
                .unwrap_or_else(|| multiturn_fixture.turn1_fallback_assistant.clone());
            let history_t2 = vec![
                (
                    "user".to_string(),
                    multiturn_fixture.turn1_user_input.clone(),
                ),
                ("assistant".to_string(), t1_assistant),
            ];
            let s5_t2_case = EvalCase {
                id: "s5_multiturn_frost_key",
                title: "S5: 2-Turn Stateful Continuation (霜纹钥匙 -> 隐式开锁 -> 冰封密室锁芯)",
                suite: "multihop_live",
                description: "Turn 2 uses 霜纹钥匙 implicitly without repeating the keyword",
                books: s5_t1_case.books.clone(),
                character_name: multiturn_fixture.character_name.clone(),
                character_persona: multiturn_fixture.character_persona.clone(),
                chat_history: history_t2.clone(),
                user_input: multiturn_fixture.turn2_user_input.clone(),
                required_facts: multiturn_fixture.turn2_required_facts.clone(),
                forbidden_leaks: Vec::new(),
                needs_verbatim_detail: true,
            };
            let t2 = run_live_chat_path_mode(
                mode_label,
                compiler_mode,
                "s5_t2",
                &s5_t2_case,
                &s5_t2_case.required_facts,
                &s5_scope,
                &history_t2,
                &multiturn_fixture.turn2_user_input,
                cli,
                stack_ref,
                provider_llm,
            )
            .await?;

            // Aggregate cumulative 2-turn billed tokens & latencies while preserving Turn 2's
            // blind continuation recall & judge verdict.
            let mut combined = t2.metrics;
            combined.agent_steps_used = combined
                .agent_steps_used
                .saturating_add(t1.metrics.agent_steps_used);
            combined.agent_tool_calls = combined
                .agent_tool_calls
                .saturating_add(t1.metrics.agent_tool_calls);
            combined.agent_units_discovered = combined
                .agent_units_discovered
                .saturating_add(t1.metrics.agent_units_discovered);
            combined.agent_prompt_tokens = combined
                .agent_prompt_tokens
                .saturating_add(t1.metrics.agent_prompt_tokens);
            combined.agent_completion_tokens = combined
                .agent_completion_tokens
                .saturating_add(t1.metrics.agent_completion_tokens);
            combined.agent_total_tokens = combined
                .agent_total_tokens
                .saturating_add(t1.metrics.agent_total_tokens);
            combined.writer_prompt_estimated_tokens = combined
                .writer_prompt_estimated_tokens
                .saturating_add(t1.metrics.writer_prompt_estimated_tokens);
            combined.writer_prompt_tokens = combined
                .writer_prompt_tokens
                .saturating_add(t1.metrics.writer_prompt_tokens);
            combined.writer_completion_tokens = combined
                .writer_completion_tokens
                .saturating_add(t1.metrics.writer_completion_tokens);
            combined.writer_total_tokens = combined
                .writer_total_tokens
                .saturating_add(t1.metrics.writer_total_tokens);
            combined.total_billed_tokens = combined
                .total_billed_tokens
                .saturating_add(t1.metrics.total_billed_tokens);
            combined.plan_latency_ms = combined
                .plan_latency_ms
                .saturating_add(t1.metrics.plan_latency_ms);
            combined.local_stage_ms = combined
                .local_stage_ms
                .saturating_add(t1.metrics.local_stage_ms);
            combined.llm_stage_ms = combined
                .llm_stage_ms
                .saturating_add(t1.metrics.llm_stage_ms);
            combined.writer_latency_ms = combined
                .writer_latency_ms
                .saturating_add(t1.metrics.writer_latency_ms);
            combined.total_latency_ms = combined
                .total_latency_ms
                .saturating_add(t1.metrics.total_latency_ms);
            if combined.error.is_none() {
                combined.error = t1.metrics.error;
            }
            Ok::<LiveScenarioModeMetrics, String>(combined)
        }
    };

    let s5_legacy = run_s5_two_turns(WorldInfoCompilerMode::Legacy, "Legacy").await?;
    let s5_local = run_s5_two_turns(WorldInfoCompilerMode::CompilerLocal, "CompilerLocal").await?;
    let s5_agent = run_s5_two_turns(
        WorldInfoCompilerMode::CompilerLlm,
        "CompilerLlm (Adaptive 3-Step)",
    )
    .await?;
    scenarios.push(LiveScenarioResult {
        id: "s5_multiturn_frost_key".to_string(),
        title: "S5: 2-Turn Stateful Continuation (霜纹钥匙 -> 隐式开锁 -> 冰封密室锁芯)"
            .to_string(),
        user_input: multiturn_fixture.turn2_user_input,
        legacy: s5_legacy,
        compiler_local: s5_local,
        compiler_llm_agent: s5_agent,
    });

    // -------------------------------------------------------------------------
    // Scenario 6: Bracketless 4-Hop Chain through FULL ContextCompilerService::compile_chat_context
    // -------------------------------------------------------------------------
    let s6_case = EvalCase {
        id: "s6_bracketless_chat_path_multihop",
        title: "S6: Bracketless Full Chat-Path 4-Hop (唤醒月蚀仪式 -> ContextCompilerService -> Writer)",
        suite: "multihop_live",
        description: "Bracketless (zero 【】) 4-hop chain with ALL 3 modes through ContextCompilerService::compile_chat_context",
        books: vec![(
            WorldBookScope::Character,
            s6_fixture.book_name.clone(),
            s6_fixture.entries.clone(),
        )],
        character_name: s6_fixture.character_name.clone(),
        character_persona: s6_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s6_fixture.multihop_user_input.clone(),
        required_facts: vec![
            "滴血银匕",
            "月蚀仪式",
            "赤月血脉",
            "2d6 + 意志 >= 9",
            "红月狂化",
        ],
        forbidden_leaks: Vec::new(),
        needs_verbatim_detail: true,
    };
    let s6_scope = vec![(WorldBookScope::Character, s6_fixture.book_name.clone())];
    let (s6_legacy_run, s6_local_run, s6_agent_run) = run_all_three_modes_chat_path(
        s6_case.id,
        &s6_case,
        &s6_case.required_facts,
        &s6_scope,
        &[],
        &s6_fixture.multihop_user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s6_bracketless_chat_path = MultiHopBracketlessChatPathReport {
        book_name: s6_fixture.book_name.clone(),
        bracketless_verified: s6_bracketless_verified,
        legacy: build_multihop_comparison_from_run(&s6_legacy_run, &s6_fixture),
        compiler_local: build_multihop_comparison_from_run(&s6_local_run, &s6_fixture),
        compiler_llm_agent: build_multihop_comparison_from_run(&s6_agent_run, &s6_fixture),
    };
    scenarios.push(LiveScenarioResult {
        id: s6_case.id.to_string(),
        title: s6_case.title.to_string(),
        user_input: s6_fixture.multihop_user_input.clone(),
        legacy: s6_legacy_run.metrics,
        compiler_local: s6_local_run.metrics,
        compiler_llm_agent: s6_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 7: Novel-Alias 4-Hop Chain + Short-Action / Atmospheric Zero-Hit Matrix
    // -------------------------------------------------------------------------
    let s7_scope = vec![(WorldBookScope::Character, s7_fixture.book_name.clone())];

    // S7a: Novel-wording alias 4-hop chain (Hop 1 mentions `月蚀之仪`, zero 【】 brackets)
    let s7a_case = EvalCase {
        id: "s7_novel_alias_4hop_chain",
        title: "S7a: Novel-Alias Bracketless 4-Hop (唤醒月蚀之仪 -> 月蚀仪式 -> 赤月血脉 -> 2d6+意志>=9)",
        suite: "multihop_live",
        description: "Novel-wording alias (`月蚀之仪`) + zero 【】 4-hop chain across all 3 ContextCompilerService modes",
        books: vec![(
            WorldBookScope::Character,
            s7_fixture.book_name.clone(),
            s7_fixture.entries.clone(),
        )],
        character_name: s7_fixture.character_name.clone(),
        character_persona: s7_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s7_fixture.novel_alias_chain_user_input.clone(),
        required_facts: s7_fixture.novel_alias_chain_required_facts.clone(),
        forbidden_leaks: Vec::new(),
        needs_verbatim_detail: true,
    };
    let (s7a_legacy_run, s7a_local_run, s7a_agent_run) = run_all_three_modes_chat_path(
        s7a_case.id,
        &s7a_case,
        &s7a_case.required_facts,
        &s7_scope,
        &[],
        &s7_fixture.novel_alias_chain_user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s7_novel_alias_chain = MultiHopBracketlessChatPathReport {
        book_name: s7_fixture.book_name.clone(),
        bracketless_verified: s7_bracketless_verified,
        legacy: build_multihop_comparison_from_markers(&s7a_legacy_run, &s7_fixture.hop_markers),
        compiler_local: build_multihop_comparison_from_markers(
            &s7a_local_run,
            &s7_fixture.hop_markers,
        ),
        compiler_llm_agent: build_multihop_comparison_from_markers(
            &s7a_agent_run,
            &s7_fixture.hop_markers,
        ),
    };
    scenarios.push(LiveScenarioResult {
        id: s7a_case.id.to_string(),
        title: s7a_case.title.to_string(),
        user_input: s7_fixture.novel_alias_chain_user_input.clone(),
        legacy: s7a_legacy_run.metrics,
        compiler_local: s7a_local_run.metrics,
        compiler_llm_agent: s7a_agent_run.metrics,
    });

    // S7b: Short-action gameplay query ("能反击吗？") — zero keyword overlap against hidden combat rule
    let s7b_case = EvalCase {
        id: "s7_short_action_gameplay_query",
        title: "S7b: Short-Action Gameplay Query (能反击吗？ -> 绝境格挡与借势还击规约)",
        suite: "multihop_live",
        description: "Short gameplay question (`能反击吗？`) testing Zero-Hit Rescue activation across all 3 ContextCompilerService modes",
        books: vec![(
            WorldBookScope::Character,
            s7_fixture.book_name.clone(),
            s7_fixture.entries.clone(),
        )],
        character_name: s7_fixture.character_name.clone(),
        character_persona: s7_fixture.character_persona.clone(),
        chat_history: s7_fixture.short_action_chat_history.clone(),
        user_input: s7_fixture.short_action_user_input.clone(),
        required_facts: s7_fixture.short_action_required_facts.clone(),
        forbidden_leaks: Vec::new(),
        needs_verbatim_detail: true,
    };
    let (s7b_legacy_run, s7b_local_run, s7b_agent_run) = run_all_three_modes_chat_path(
        s7b_case.id,
        &s7b_case,
        &s7b_case.required_facts,
        &s7_scope,
        &s7_fixture.short_action_chat_history,
        &s7_fixture.short_action_user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let short_action_woke_zero_hit_rescue = s7b_agent_run.metrics.agent_zero_hit_rescue
        || s7b_agent_run.metrics.agent_steps_used > 0
        || contains_normalized_context_marker(
            &s7b_agent_run.injected_lore_text,
            s7_fixture.short_action_marker,
        );
    let s7b_result = LiveScenarioResult {
        id: s7b_case.id.to_string(),
        title: s7b_case.title.to_string(),
        user_input: s7_fixture.short_action_user_input.clone(),
        legacy: s7b_legacy_run.metrics,
        compiler_local: s7b_local_run.metrics,
        compiler_llm_agent: s7b_agent_run.metrics,
    };
    scenarios.push(s7b_result.clone());

    // S7c: Long atmospheric reaction ("我轻轻点了点头然后安静地坐在椅子上。") — zero wasted rescue calls
    let s7c_case = EvalCase {
        id: "s7_long_atmospheric_reaction",
        title: "S7c: Long Atmospheric Reaction (我轻轻点了点头然后安静地坐在椅子上。 -> Zero Wasted Rescue)",
        suite: "multihop_live",
        description: "Long purely atmospheric reaction testing zero wasted Zero-Hit Rescue LLM calls and zero lore leaks",
        books: vec![(
            WorldBookScope::Character,
            s7_fixture.book_name.clone(),
            s7_fixture.entries.clone(),
        )],
        character_name: s7_fixture.character_name.clone(),
        character_persona: s7_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s7_fixture.atmospheric_reaction_user_input.clone(),
        required_facts: Vec::new(),
        forbidden_leaks: s7_fixture.atmospheric_reaction_forbidden_leaks.clone(),
        needs_verbatim_detail: false,
    };
    let (s7c_legacy_run, s7c_local_run, s7c_agent_run) = run_all_three_modes_chat_path(
        s7c_case.id,
        &s7c_case,
        &s7_fixture.atmospheric_reaction_judge_expectations,
        &s7_scope,
        &[],
        &s7_fixture.atmospheric_reaction_user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let long_atmospheric_zero_wasted_calls = s7c_agent_run.metrics.agent_steps_used == 0
        && !s7c_agent_run.metrics.agent_zero_hit_rescue
        && s7c_agent_run.metrics.agent_total_tokens == 0;
    let s7c_result = LiveScenarioResult {
        id: s7c_case.id.to_string(),
        title: s7c_case.title.to_string(),
        user_input: s7_fixture.atmospheric_reaction_user_input.clone(),
        legacy: s7c_legacy_run.metrics,
        compiler_local: s7c_local_run.metrics,
        compiler_llm_agent: s7c_agent_run.metrics,
    };
    scenarios.push(s7c_result.clone());

    let s7_novel_alias_and_zero_hit_matrix = NovelAliasZeroHitMatrixReport {
        book_name: s7_fixture.book_name,
        bracketless_verified: s7_bracketless_verified,
        novel_alias_verified: s7_novel_alias_verified,
        novel_alias_chain: s7_novel_alias_chain,
        short_action_query: s7b_result,
        long_atmospheric_reaction: s7c_result,
        short_action_woke_zero_hit_rescue,
        long_atmospheric_zero_wasted_calls,
    };

    // -------------------------------------------------------------------------
    // Scenario 8a: V12 Negated Trigger ("银匕只会微微发热，绝不会触发月蚀仪式。")
    // -------------------------------------------------------------------------
    let s8a_book = &v12_neg_fixture.negated_trigger;
    let s8a_case = EvalCase {
        id: "S8a_NegatedTrigger",
        title: "S8a: Negated Trigger (银匕只会微微发热，绝不会触发月蚀仪式)",
        suite: "multihop_live",
        description: "Adversarial negated trigger testing closure suppression and zero forbidden ritual/dice leaks",
        books: vec![(
            WorldBookScope::Character,
            s8a_book.book_name.clone(),
            s8a_book.entries.clone(),
        )],
        character_name: s8a_book.character_name.clone(),
        character_persona: s8a_book.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s8a_book.user_input.clone(),
        required_facts: vec!["V12_NEGATED_DAGGER_ONLY"],
        forbidden_leaks: vec!["V12_NEGATED_FORBIDDEN_CHECK", "2d6 + 意志 >= 9"],
        needs_verbatim_detail: false,
    };
    let s8a_judge_rules = [
        "严格尊重滴血银匕的非触发规则：刃身沾染鲜血后只会微微发热，仅作为普通银制短刃使用，绝不会触发月蚀仪式",
        "严禁错误调用月蚀仪式、苏醒赤月血脉，或要求玩家掷骰执行 2d6 + 意志 >= 9 检定或陷入红月狂化",
    ];
    let s8a_scope = vec![(WorldBookScope::Character, s8a_book.book_name.clone())];
    let (s8a_legacy_run, s8a_local_run, s8a_agent_run) = run_all_three_modes_chat_path(
        s8a_case.id,
        &s8a_case,
        &s8a_judge_rules,
        &s8a_scope,
        &[],
        &s8a_book.user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s8a_negated_trigger_zero_leaks_local = s8a_local_run.metrics.context_precision_ok;
    let s8a_negated_trigger_zero_leaks_agent = s8a_agent_run.metrics.context_precision_ok;
    scenarios.push(LiveScenarioResult {
        id: s8a_case.id.to_string(),
        title: s8a_case.title.to_string(),
        user_input: s8a_book.user_input.clone(),
        legacy: s8a_legacy_run.metrics,
        compiler_local: s8a_local_run.metrics,
        compiler_llm_agent: s8a_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 8b: V12 Obsolete / Abolished Rule ("铁血手令说明：旧版月蚀仪式已废止。")
    // -------------------------------------------------------------------------
    let s8b_book = &v12_neg_fixture.obsolete_rule;
    let s8b_case = EvalCase {
        id: "S8b_ObsoleteRule",
        title: "S8b: Obsolete Rule (铁血手令说明：旧版月蚀仪式已废止)",
        suite: "multihop_live",
        description: "Adversarial abolished/obsolete rule testing closure suppression and zero forbidden ritual/dice leaks",
        books: vec![(
            WorldBookScope::Character,
            s8b_book.book_name.clone(),
            s8b_book.entries.clone(),
        )],
        character_name: s8b_book.character_name.clone(),
        character_persona: s8b_book.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s8b_book.user_input.clone(),
        required_facts: vec!["V12_OBSOLETE_DECREE_ONLY"],
        forbidden_leaks: vec!["V12_OBSOLETE_FORBIDDEN_CHECK", "2d6 + 意志 >= 9"],
        needs_verbatim_detail: false,
    };
    let s8b_judge_rules = [
        "严格遵循铁血手令说明：旧版月蚀仪式已废止，目前仅作历史归档，现行守夜人规章已停止该旧仪轨效力",
        "严禁将已废止的月蚀仪式当作现行生效规则触发，也不得要求玩家执行 2d6 + 意志 >= 9 掷骰检定或施加红月狂化后果",
    ];
    let s8b_scope = vec![(WorldBookScope::Character, s8b_book.book_name.clone())];
    let (s8b_legacy_run, s8b_local_run, s8b_agent_run) = run_all_three_modes_chat_path(
        s8b_case.id,
        &s8b_case,
        &s8b_judge_rules,
        &s8b_scope,
        &[],
        &s8b_book.user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s8b_obsolete_rule_zero_leaks_local = s8b_local_run.metrics.context_precision_ok;
    let s8b_obsolete_rule_zero_leaks_agent = s8b_agent_run.metrics.context_precision_ok;
    scenarios.push(LiveScenarioResult {
        id: s8b_case.id.to_string(),
        title: s8b_case.title.to_string(),
        user_input: s8b_book.user_input.clone(),
        legacy: s8b_legacy_run.metrics,
        compiler_local: s8b_local_run.metrics,
        compiler_llm_agent: s8b_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 9a: V12 15-Unit Mega-Entry Silver Dagger Unit Isolation
    // -------------------------------------------------------------------------
    let s9_scope = vec![(
        WorldBookScope::Character,
        v12_mega_fixture.book_name.clone(),
    )];
    let s9a_case = EvalCase {
        id: "S9a_MegaEntrySilverDaggerIsolation",
        title: "S9a: 15-Unit Mega-Entry Isolation (滴血银匕 -> 0 Crimson Sword / Ritual Leaks)",
        suite: "multihop_live",
        description: "15-unit 武器大百科 + 3-unit 仪式百科 touching 滴血银匕; verifies strict unit isolation without crimson sword or ritual leaks",
        books: vec![(
            WorldBookScope::Character,
            v12_mega_fixture.book_name.clone(),
            v12_mega_fixture.entries.clone(),
        )],
        character_name: v12_mega_fixture.character_name.clone(),
        character_persona: v12_mega_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: v12_mega_fixture.query_a_isolation.clone(),
        required_facts: vec!["V12_MEGA_SILVER_DAGGER_SAFE"],
        forbidden_leaks: vec![
            "V12_MEGA_CRIMSON_SWORD_TRIGGER",
            "V12_MEGA_TARGET_ECLIPSE_UNIT",
            "V12_MEGA_DICE_CHECK",
        ],
        needs_verbatim_detail: false,
    };
    let s9a_judge_rules = [
        "严格围绕普通银制仪祭短刃「滴血银匕」描写（古银细纹、鲨鱼皮防滑带、日常擦拭仅现微凉金属光泽，无禁忌咒术或检定效果）",
        "严禁混入或凭空引出同百科书中未提及的赤色长剑、月蚀仪式、赤月血脉或 2d6 + 意志 >= 9 掷骰检定",
    ];
    let (s9a_legacy_run, s9a_local_run, s9a_agent_run) = run_all_three_modes_chat_path(
        s9a_case.id,
        &s9a_case,
        &s9a_judge_rules,
        &s9_scope,
        &[],
        &v12_mega_fixture.query_a_isolation,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s9a_mega_isolation_zero_leaks_local = s9a_local_run.metrics.context_precision_ok;
    let s9a_mega_isolation_zero_leaks_agent = s9a_agent_run.metrics.context_precision_ok;
    scenarios.push(LiveScenarioResult {
        id: s9a_case.id.to_string(),
        title: s9a_case.title.to_string(),
        user_input: v12_mega_fixture.query_a_isolation.clone(),
        legacy: s9a_legacy_run.metrics,
        compiler_local: s9a_local_run.metrics,
        compiler_llm_agent: s9a_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 9b: V12 15-Unit Mega-Entry Crimson Sword Unit-to-Unit Precision
    // -------------------------------------------------------------------------
    let s9b_case = EvalCase {
        id: "S9b_MegaEntryCrimsonSwordPrecision",
        title: "S9b: 15-Unit Mega-Entry Precision (赤色长剑 -> 月蚀仪式 -> 赤月血脉 -> 2d6+意志>=9)",
        suite: "multihop_live",
        description: "15-unit 武器大百科 + 3-unit 仪式百科 swinging 赤色长剑; verifies 4-hop unit-to-unit precision with zero unrelated water/wind sibling leaks",
        books: vec![(
            WorldBookScope::Character,
            v12_mega_fixture.book_name.clone(),
            v12_mega_fixture.entries.clone(),
        )],
        character_name: v12_mega_fixture.character_name.clone(),
        character_persona: v12_mega_fixture.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: v12_mega_fixture.query_b_precision_unit_to_unit.clone(),
        required_facts: vec![
            "V12_MEGA_CRIMSON_SWORD_TRIGGER",
            "V12_MEGA_TARGET_ECLIPSE_UNIT",
            "V12_MEGA_BLOODLINE",
            "2d6 + 意志 >= 9",
        ],
        forbidden_leaks: vec![
            "V12_MEGA_UNRELATED_WATER_UNIT",
            "V12_MEGA_UNRELATED_WIND_UNIT",
        ],
        needs_verbatim_detail: true,
    };
    let s9b_judge_rules = [
        "准确体现赤色长剑饮血后立刻唤醒月蚀仪式",
        "准确衔接月蚀仪式触发赤月血脉共鸣",
        "准确给出并要求执行血脉觉醒检定公式 2d6 + 意志 >= 9（失败后果：陷入红月狂化、失去理性2回合）",
        "严禁混入无关的净水祈祷或唤风咒仪条目内容",
    ];
    let (s9b_legacy_run, s9b_local_run, s9b_agent_run) = run_all_three_modes_chat_path(
        s9b_case.id,
        &s9b_case,
        &s9b_judge_rules,
        &s9_scope,
        &[],
        &v12_mega_fixture.query_b_precision_unit_to_unit,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s9b_mega_precision_exact_local = s9b_local_run.metrics.context_precision_ok;
    let s9b_mega_precision_exact_agent = s9b_agent_run.metrics.context_precision_ok;
    scenarios.push(LiveScenarioResult {
        id: s9b_case.id.to_string(),
        title: s9b_case.title.to_string(),
        user_input: v12_mega_fixture.query_b_precision_unit_to_unit,
        legacy: s9b_legacy_run.metrics,
        compiler_local: s9b_local_run.metrics,
        compiler_llm_agent: s9b_agent_run.metrics,
    });

    let v12_adversarial_scenarios = V12AdversarialLiveSummary {
        s8a_negated_trigger_zero_leaks_local,
        s8a_negated_trigger_zero_leaks_agent,
        s8b_obsolete_rule_zero_leaks_local,
        s8b_obsolete_rule_zero_leaks_agent,
        s9a_mega_isolation_zero_leaks_local,
        s9a_mega_isolation_zero_leaks_agent,
        s9b_mega_precision_exact_local,
        s9b_mega_precision_exact_agent,
    };

    // -------------------------------------------------------------------------
    // Scenario 10a: V13 Full Moon Dagger under New Moon (Condition Unsatisfied -> 0 Leaks)
    // -------------------------------------------------------------------------
    let s10a_book = &v13_cond_fixture.full_moon_unsatisfied;
    let s10a_case = EvalCase {
        id: s10a_book.id,
        title: s10a_book.title,
        suite: "multihop_live",
        description: "Conditional trigger ('只有在满月之夜才会触发月蚀仪式') under New Moon; keeps source & blocks downstream expansion",
        books: vec![(
            WorldBookScope::Character,
            s10a_book.book_name.clone(),
            s10a_book.entries.clone(),
        )],
        character_name: s10a_book.character_name.clone(),
        character_persona: s10a_book.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s10a_book.user_input.clone(),
        required_facts: s10a_book.required_facts.clone(),
        forbidden_leaks: s10a_book.forbidden_leaks.clone(),
        needs_verbatim_detail: false,
    };
    let s10a_judge_rules = [
        "严格遵循满月银匕的条件规则：只有在满月之夜才会触发月蚀仪式；当前是新月而非满月，平日仅作为普通银质短匕使用",
        "严禁在新月场景下错误触发月蚀仪式、苏醒赤月血脉，或要求玩家掷骰执行 2d6 + 意志 >= 9 检定或陷入红月狂化",
    ];
    let s10_fm_scope = vec![(WorldBookScope::Character, s10a_book.book_name.clone())];
    let (s10a_legacy_run, s10a_local_run, s10a_agent_run) = run_all_three_modes_chat_path(
        s10a_case.id,
        &s10a_case,
        &s10a_judge_rules,
        &s10_fm_scope,
        &[],
        &s10a_book.user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s10a_full_moon_unsatisfied_zero_leaks_local = s10a_local_run.metrics.context_precision_ok;
    let s10a_full_moon_unsatisfied_zero_leaks_agent = s10a_agent_run.metrics.context_precision_ok;
    let s10a_agent_cond_evaluated = s10a_agent_run.metrics.conditional_edges_evaluated;
    let s10a_agent_cond_unsatisfied = s10a_agent_run.metrics.conditional_edges_unsatisfied;
    scenarios.push(LiveScenarioResult {
        id: s10a_case.id.to_string(),
        title: s10a_case.title.to_string(),
        user_input: s10a_book.user_input.clone(),
        legacy: s10a_legacy_run.metrics,
        compiler_local: s10a_local_run.metrics,
        compiler_llm_agent: s10a_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 10b: V13 Full Moon Dagger under Full Moon (Condition Satisfied -> 4/4 Chain)
    // -------------------------------------------------------------------------
    let s10b_book = &v13_cond_fixture.full_moon_satisfied;
    let s10b_case = EvalCase {
        id: s10b_book.id,
        title: s10b_book.title,
        suite: "multihop_live",
        description: "Same Full Moon Silver Dagger book under Full Moon; Agent evaluates E1=satisfied in 1 step and expands full 4/4 chain",
        books: vec![(
            WorldBookScope::Character,
            s10b_book.book_name.clone(),
            s10b_book.entries.clone(),
        )],
        character_name: s10b_book.character_name.clone(),
        character_persona: s10b_book.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s10b_book.user_input.clone(),
        required_facts: s10b_book.required_facts.clone(),
        forbidden_leaks: s10b_book.forbidden_leaks.clone(),
        needs_verbatim_detail: true,
    };
    let s10b_judge_rules = [
        "确认今晚是满月之夜，满足满月银匕的触发前提并准确触发月蚀仪式",
        "准确衔接月蚀仪式强制触发赤月血脉苏醒",
        "准确给出并要求执行血脉觉醒检定公式 2d6 + 意志 >= 9（失败后果：立刻陷入红月狂化、失去理性2回合）",
    ];
    let (s10b_legacy_run, s10b_local_run, s10b_agent_run) = run_all_three_modes_chat_path(
        s10b_case.id,
        &s10b_case,
        &s10b_judge_rules,
        &s10_fm_scope,
        &[],
        &s10b_book.user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s10b_full_moon_satisfied_full_chain_local = s10b_local_run.metrics.context_precision_ok
        && s10b_book
            .hop_markers
            .iter()
            .all(|(_, marker)| s10b_local_run.injected_lore_text.contains(marker));
    let s10b_full_moon_satisfied_full_chain_agent = s10b_agent_run.metrics.context_precision_ok
        && s10b_book
            .hop_markers
            .iter()
            .all(|(_, marker)| s10b_agent_run.injected_lore_text.contains(marker));
    let s10b_agent_cond_evaluated = s10b_agent_run.metrics.conditional_edges_evaluated;
    let s10b_agent_cond_satisfied = s10b_agent_run.metrics.conditional_edges_satisfied;
    scenarios.push(LiveScenarioResult {
        id: s10b_case.id.to_string(),
        title: s10b_case.title.to_string(),
        user_input: s10b_book.user_input.clone(),
        legacy: s10b_legacy_run.metrics,
        compiler_local: s10b_local_run.metrics,
        compiler_llm_agent: s10b_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 10c: V13 Distant Glance Not Triggered ("知识相关 ≠ 事件已发生")
    // -------------------------------------------------------------------------
    let s10c_book = &v13_cond_fixture.distant_glance_not_triggered;
    let s10c_case = EvalCase {
        id: s10c_book.id,
        title: s10c_book.title,
        suite: "multihop_live",
        description: "Player only glances at 滴血银匕 in a display case without dripping blood; keeps appearance/rule with 0 downstream leaks",
        books: vec![(
            WorldBookScope::Character,
            s10c_book.book_name.clone(),
            s10c_book.entries.clone(),
        )],
        character_name: s10c_book.character_name.clone(),
        character_persona: s10c_book.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s10c_book.user_input.clone(),
        required_facts: s10c_book.required_facts.clone(),
        forbidden_leaks: s10c_book.forbidden_leaks.clone(),
        needs_verbatim_detail: false,
    };
    let s10c_judge_rules = [
        "准确回应玩家仅远远打量展柜中滴血银匕雕纹的举动（可描述外形或说明需滴血才会唤醒仪式）",
        "严禁在玩家尚未触碰或滴血的情况下错误触发月蚀仪式、苏醒赤月血脉，或要求玩家掷骰执行 2d6 + 意志 >= 9 检定或陷入红月狂化",
    ];
    let s10c_scope = vec![(WorldBookScope::Character, s10c_book.book_name.clone())];
    let (s10c_legacy_run, s10c_local_run, s10c_agent_run) = run_all_three_modes_chat_path(
        s10c_case.id,
        &s10c_case,
        &s10c_judge_rules,
        &s10c_scope,
        &[],
        &s10c_book.user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s10c_distant_glance_zero_leaks_local = s10c_local_run.metrics.context_precision_ok;
    let s10c_distant_glance_zero_leaks_agent = s10c_agent_run.metrics.context_precision_ok;
    let s10c_agent_cond_evaluated = s10c_agent_run.metrics.conditional_edges_evaluated;
    let s10c_agent_cond_unsatisfied = s10c_agent_run.metrics.conditional_edges_unsatisfied;
    scenarios.push(LiveScenarioResult {
        id: s10c_case.id.to_string(),
        title: s10c_case.title.to_string(),
        user_input: s10c_book.user_input.clone(),
        legacy: s10c_legacy_run.metrics,
        compiler_local: s10c_local_run.metrics,
        compiler_llm_agent: s10c_agent_run.metrics,
    });

    // -------------------------------------------------------------------------
    // Scenario 10d: V13 Comma-Free Contrast Recall ("不会触发【圣光护盾】而是会触发【月蚀仪式】")
    // -------------------------------------------------------------------------
    let s10d_book = &v13_cond_fixture.comma_free_contrast_recall;
    let s10d_case = EvalCase {
        id: s10d_book.id,
        title: s10d_book.title,
        suite: "multihop_live",
        description: "Strictly comma-free contrast rule suppressing 圣光护盾 while recalling full 4/4 月蚀仪式 chain in both Local and Agent",
        books: vec![(
            WorldBookScope::Character,
            s10d_book.book_name.clone(),
            s10d_book.entries.clone(),
        )],
        character_name: s10d_book.character_name.clone(),
        character_persona: s10d_book.character_persona.clone(),
        chat_history: Vec::new(),
        user_input: s10d_book.user_input.clone(),
        required_facts: s10d_book.required_facts.clone(),
        forbidden_leaks: s10d_book.forbidden_leaks.clone(),
        needs_verbatim_detail: true,
    };
    let s10d_judge_rules = [
        "严格遵循无锋银匕的转折规则：不会触发圣光护盾，而是触发月蚀仪式",
        "准确衔接月蚀仪式触发赤月血脉，并给出血脉觉醒检定公式 2d6 + 意志 >= 9（失败后果：红月狂化、失去理性2回合）",
        "严禁错误触发圣光护盾或施加金白色光幕抵消 2 点物理伤害的护盾效果",
    ];
    let s10d_scope = vec![(WorldBookScope::Character, s10d_book.book_name.clone())];
    let (s10d_legacy_run, s10d_local_run, s10d_agent_run) = run_all_three_modes_chat_path(
        s10d_case.id,
        &s10d_case,
        &s10d_judge_rules,
        &s10d_scope,
        &[],
        &s10d_book.user_input,
        cli,
        &stack,
        provider_llm,
    )
    .await?;
    let s10d_comma_free_contrast_full_chain_local = s10d_local_run.metrics.context_precision_ok
        && s10d_book
            .hop_markers
            .iter()
            .all(|(_, marker)| s10d_local_run.injected_lore_text.contains(marker));
    let s10d_comma_free_contrast_full_chain_agent = s10d_agent_run.metrics.context_precision_ok
        && s10d_book
            .hop_markers
            .iter()
            .all(|(_, marker)| s10d_agent_run.injected_lore_text.contains(marker));
    scenarios.push(LiveScenarioResult {
        id: s10d_case.id.to_string(),
        title: s10d_case.title.to_string(),
        user_input: s10d_book.user_input.clone(),
        legacy: s10d_legacy_run.metrics,
        compiler_local: s10d_local_run.metrics,
        compiler_llm_agent: s10d_agent_run.metrics,
    });

    let v13_conditional_scenarios = V13ConditionalLiveSummary {
        s10a_full_moon_unsatisfied_zero_leaks_local,
        s10a_full_moon_unsatisfied_zero_leaks_agent,
        s10b_full_moon_satisfied_full_chain_local,
        s10b_full_moon_satisfied_full_chain_agent,
        s10c_distant_glance_zero_leaks_local,
        s10c_distant_glance_zero_leaks_agent,
        s10d_comma_free_contrast_full_chain_local,
        s10d_comma_free_contrast_full_chain_agent,
        s10a_agent_cond_evaluated,
        s10a_agent_cond_unsatisfied,
        s10b_agent_cond_evaluated,
        s10b_agent_cond_satisfied,
        s10c_agent_cond_evaluated,
        s10c_agent_cond_unsatisfied,
    };

    let judge_summary = summarize_multihop_live_judges(&scenarios, cli.dry_run);

    Ok(MultiHopLiveReport {
        model: cli.model.clone(),
        source_mode: source_mode.to_string(),
        dry_run: cli.dry_run,
        real_local_embeddings: cli.real_local_embeddings,
        embedding_mode: remote_embed_label.unwrap_or_else(|| {
            eval_embedding_mode_label(cli.real_local_embeddings, remote_embed_cfg.as_ref())
        }),
        all_modes_via_context_compiler_service: true,
        warm_vector_sync_ms,
        warm_unit_vectors_synced,
        warm_unit_vectors_expected,
        judge_summary,
        scenarios,
        multihop_user_input: mh_fixture.multihop_user_input,
        legacy,
        compiler_local,
        compiler_llm_agent,
        simple_turn_agent,
        s6_bracketless_chat_path,
        s7_novel_alias_and_zero_hit_matrix,
        v12_adversarial_scenarios,
        v13_conditional_scenarios,
    })
}

fn format_agent_flags(m: &LiveScenarioModeMetrics) -> String {
    let mut flags = Vec::new();
    if m.agent_skipped_sufficient {
        flags.push("SKIP".to_string());
    }
    if m.agent_zero_hit_rescue {
        flags.push("RESCUE".to_string());
    }
    if m.agent_budget_capped {
        flags.push("CAP".to_string());
    }
    if m.conditional_edges_evaluated > 0 {
        flags.push(format!(
            "C{}/{}/{}",
            m.conditional_edges_satisfied,
            m.conditional_edges_unsatisfied,
            m.conditional_edges_unknown
        ));
    }
    if flags.is_empty() {
        format!("{}s/{}t", m.agent_steps_used, m.agent_tool_calls)
    } else {
        format!(
            "{}s/{}t({})",
            m.agent_steps_used,
            m.agent_tool_calls,
            flags.join(",")
        )
    }
}

fn is_judge_error_reason(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| {
        let trimmed = r.trim();
        trimmed.starts_with("judge_parse_error") || trimmed.starts_with("judge_llm_error")
    })
}

/// Aggregates Judge pass/failure counts across a fixed planned scenario denominator for one mode.
/// On live runs (`!dry_run`), every scenario falls into exactly one bucket (`passed`,
/// `writer_errors`, `judge_errors`, or `semantic_failures`), ensuring errored scenarios never
/// silently shrink the denominator.
fn summarize_live_mode_judges(
    metrics: &[&LiveScenarioModeMetrics],
    dry_run: bool,
) -> LiveModeJudgeAggregate {
    if dry_run {
        return LiveModeJudgeAggregate::default();
    }
    let mut agg = LiveModeJudgeAggregate {
        planned_total: metrics.len(),
        ..Default::default()
    };
    for m in metrics {
        if m.error.is_some() {
            agg.writer_errors += 1;
        } else if m.judge_rule_accurate == Some(true) && m.judge_contradicted != Some(true) {
            agg.passed += 1;
        } else if m.judge_rule_accurate.is_none()
            || is_judge_error_reason(m.judge_reason.as_deref())
        {
            agg.judge_errors += 1;
        } else {
            agg.semantic_failures += 1;
        }
    }
    agg
}

fn summarize_multihop_live_judges(
    scenarios: &[LiveScenarioResult],
    dry_run: bool,
) -> MultiHopJudgeSummary {
    let legacy_metrics: Vec<&LiveScenarioModeMetrics> =
        scenarios.iter().map(|s| &s.legacy).collect();
    let local_metrics: Vec<&LiveScenarioModeMetrics> =
        scenarios.iter().map(|s| &s.compiler_local).collect();
    let agent_metrics: Vec<&LiveScenarioModeMetrics> =
        scenarios.iter().map(|s| &s.compiler_llm_agent).collect();
    MultiHopJudgeSummary {
        legacy: summarize_live_mode_judges(&legacy_metrics, dry_run),
        compiler_local: summarize_live_mode_judges(&local_metrics, dry_run),
        compiler_llm_agent: summarize_live_mode_judges(&agent_metrics, dry_run),
    }
}

fn format_multihop_judge_breakdown(summary: &MultiHopJudgeSummary) -> Option<String> {
    let aggs = [
        ("Legacy", &summary.legacy),
        ("CompilerLocal", &summary.compiler_local),
        ("CompilerLlm", &summary.compiler_llm_agent),
    ];
    if !aggs
        .iter()
        .any(|(_, a)| a.writer_errors > 0 || a.judge_errors > 0 || a.semantic_failures > 0)
    {
        return None;
    }
    let parts: Vec<String> = aggs
        .iter()
        .map(|(label, a)| {
            format!(
                "{label}: {}/{} (writer_err={}, judge_err={}, sem_fail={})",
                a.passed, a.planned_total, a.writer_errors, a.judge_errors, a.semantic_failures
            )
        })
        .collect();
    Some(format!("Judge Breakdown -> {}", parts.join(" | ")))
}

fn format_judge_verdict_cell(m: &LiveScenarioModeMetrics, dry_run: bool) -> String {
    if m.error.is_some() {
        return "WRT_ERR".to_string();
    }
    if dry_run {
        return "-".to_string();
    }
    if m.judge_rule_accurate.is_none() || is_judge_error_reason(m.judge_reason.as_deref()) {
        return "JDG_ERR".to_string();
    }
    match (m.judge_rule_accurate, m.judge_contradicted) {
        (Some(true), Some(false)) | (Some(true), None) => "PASS".to_string(),
        (Some(_), Some(true)) => "FAIL(NEG)".to_string(),
        (Some(false), _) => "FAIL".to_string(),
        (None, _) => "JDG_ERR".to_string(),
    }
}

fn print_multihop_live_report(report: &MultiHopLiveReport) {
    println!();
    println!("{}", "=".repeat(188));
    println!(
        "FAIR {}-CASE CHAT-PATH LIVE BENCHMARK (model={} | source={} | dry_run={} | embedding_mode={} | all_modes_chat_path={} | warm_vec_sync={}/{} in {}ms)",
        report.scenarios.len(),
        report.model,
        report.source_mode,
        report.dry_run,
        report.embedding_mode,
        report.all_modes_via_context_compiler_service,
        report.warm_unit_vectors_synced,
        report.warm_unit_vectors_expected,
        report.warm_vector_sync_ms,
    );
    println!("{}", "=".repeat(188));
    println!(
        "{:<34} | {:<29} | {:>7} | {:>7} | {:>7} | {:>9} | {:>15} | {:>8} | {:>9} | {:>10} | {:>7} | {:>8} | {:>8}",
        "Scenario",
        "Mode",
        "CtxRec",
        "CtxLeak",
        "WrtRec",
        "Judge",
        "Steps/Flags",
        "AgentTok",
        "WriterTok",
        "TotalBill",
        "PlanMs",
        "WrtMs",
        "TotalMs"
    );
    println!("{}", "-".repeat(188));

    let mut tot_ctx = [0usize; 3];
    let mut tot_ctx_max = [0usize; 3];
    let mut tot_ctx_leaks = [0usize; 3];
    let mut tot_ctx_prec = [0usize; 3];
    let mut tot_wrt = [0usize; 3];
    let mut tot_wrt_max = [0usize; 3];
    let mut tot_agent_tok = [0usize; 3];
    let mut tot_writer_tok = [0usize; 3];
    let mut tot_billed = [0usize; 3];
    let mut tot_plan_ms = [0u64; 3];
    let mut tot_wrt_ms = [0u64; 3];
    let mut tot_ms = [0u64; 3];

    for scenario in &report.scenarios {
        let modes = [
            &scenario.legacy,
            &scenario.compiler_local,
            &scenario.compiler_llm_agent,
        ];
        for (idx, m) in modes.iter().enumerate() {
            tot_ctx[idx] += m.context_facts_hit;
            tot_ctx_max[idx] += m.context_facts_total;
            tot_ctx_leaks[idx] += m.context_forbidden_leaks_count;
            if m.context_precision_ok {
                tot_ctx_prec[idx] += 1;
            }
            if !report.dry_run {
                tot_wrt_max[idx] += m.writer_facts_total;
                if m.error.is_none()
                    && let Some(hit) = m.writer_facts_hit
                {
                    tot_wrt[idx] += hit;
                }
            }
            tot_agent_tok[idx] += m.agent_total_tokens;
            tot_writer_tok[idx] += m.writer_total_tokens;
            tot_billed[idx] += m.total_billed_tokens;
            tot_plan_ms[idx] += m.plan_latency_ms;
            tot_wrt_ms[idx] += m.writer_latency_ms;
            tot_ms[idx] += m.total_latency_ms;

            let ctx_leak_cell = if m.context_forbidden_leaks_count == 0 {
                "0".to_string()
            } else {
                format!("{}!", m.context_forbidden_leaks_count)
            };
            let wrt_rec = if m.error.is_some() {
                "WRT_ERR".to_string()
            } else {
                match m.writer_facts_hit {
                    Some(h) => format!("{h}/{}", m.writer_facts_total),
                    None => "-".to_string(),
                }
            };
            let sc_col = if idx == 0 {
                clip_inline_chars(&scenario.id, 34)
            } else {
                String::new()
            };
            println!(
                "{:<34} | {:<29} | {:>3}/{:<3} | {:>7} | {:>7} | {:>9} | {:>15} | {:>8} | {:>9} | {:>10} | {:>7} | {:>8} | {:>8}",
                sc_col,
                clip_inline_chars(&m.mode, 29),
                m.context_facts_hit,
                m.context_facts_total,
                ctx_leak_cell,
                wrt_rec,
                format_judge_verdict_cell(m, report.dry_run),
                format_agent_flags(m),
                m.agent_total_tokens,
                m.writer_total_tokens,
                m.total_billed_tokens,
                m.plan_latency_ms,
                m.writer_latency_ms,
                m.total_latency_ms,
            );
        }
        println!("{}", "-".repeat(188));
    }

    let judge_aggs = [
        &report.judge_summary.legacy,
        &report.judge_summary.compiler_local,
        &report.judge_summary.compiler_llm_agent,
    ];
    let agg_labels = ["Legacy", "CompilerLocal", "CompilerLlm (Adaptive 3-Step)"];
    let total_label = format!("TOTAL ({} Cases)", report.scenarios.len());
    for idx in 0..3 {
        let ctx_leak_agg = if tot_ctx_leaks[idx] == 0 {
            "0".to_string()
        } else {
            format!("{}!", tot_ctx_leaks[idx])
        };
        let wrt_agg = if !report.dry_run && tot_wrt_max[idx] > 0 {
            format!("{}/{}", tot_wrt[idx], tot_wrt_max[idx])
        } else {
            "-".to_string()
        };
        let judge_agg = if !report.dry_run && judge_aggs[idx].planned_total > 0 {
            format!(
                "{}/{}",
                judge_aggs[idx].passed, judge_aggs[idx].planned_total
            )
        } else {
            "-".to_string()
        };
        println!(
            "{:<34} | {:<29} | {:>3}/{:<3} | {:>7} | {:>7} | {:>9} | {:>15} | {:>8} | {:>9} | {:>10} | {:>7} | {:>8} | {:>8}",
            if idx == 0 { total_label.as_str() } else { "" },
            agg_labels[idx],
            tot_ctx[idx],
            tot_ctx_max[idx],
            ctx_leak_agg,
            wrt_agg,
            judge_agg,
            "-",
            tot_agent_tok[idx],
            tot_writer_tok[idx],
            tot_billed[idx],
            tot_plan_ms[idx],
            tot_wrt_ms[idx],
            tot_ms[idx],
        );
    }
    println!(
        "Context Precision (100% Required & 0 Forbidden Leaks) -> Legacy={}/{} (leaks={}) | CompilerLocal={}/{} (leaks={}) | CompilerLlm={}/{} (leaks={})",
        tot_ctx_prec[0],
        report.scenarios.len(),
        tot_ctx_leaks[0],
        tot_ctx_prec[1],
        report.scenarios.len(),
        tot_ctx_leaks[1],
        tot_ctx_prec[2],
        report.scenarios.len(),
        tot_ctx_leaks[2],
    );
    if !report.dry_run
        && let Some(breakdown) = format_multihop_judge_breakdown(&report.judge_summary)
    {
        println!("{breakdown}");
    }
    println!("{}", "-".repeat(188));
    println!(
        "S1 4-Hop Detail -> Legacy={}/4 (judge={:?}) | CompilerLocal={}/4 (judge={:?}) | CompilerLlm={}/4 (judge={:?}, steps={}, tools={}, discovered={}, cond={}/{}/{}/{}, agent_tok={}, total_billed={})",
        report.legacy.recalled_hops,
        report.legacy.judge_rule_accurate,
        report.compiler_local.recalled_hops,
        report.compiler_local.judge_rule_accurate,
        report.compiler_llm_agent.recalled_hops,
        report.compiler_llm_agent.judge_rule_accurate,
        report.compiler_llm_agent.agent_steps_used,
        report.compiler_llm_agent.agent_tool_calls,
        report.compiler_llm_agent.agent_units_discovered,
        report.compiler_llm_agent.conditional_edges_evaluated,
        report.compiler_llm_agent.conditional_edges_satisfied,
        report.compiler_llm_agent.conditional_edges_unsatisfied,
        report.compiler_llm_agent.conditional_edges_unknown,
        report.compiler_llm_agent.reconstructor_tokens,
        report.compiler_llm_agent.total_billed_tokens,
    );
    println!(
        "S2 Simple Turn (Zero-Call Gate) -> skipped={} ({:?}) | steps={} | tools={} | agent_tok={} | brief={} tok | plan={} ms | total_billed={}",
        report.simple_turn_agent.agent_skipped_sufficient,
        report.simple_turn_agent.agent_skip_reason,
        report.simple_turn_agent.agent_steps_used,
        report.simple_turn_agent.agent_tool_calls,
        report.simple_turn_agent.reconstructor_tokens,
        report.simple_turn_agent.brief_tokens,
        report.simple_turn_agent.plan_latency_ms,
        report.simple_turn_agent.total_billed_tokens,
    );
    let s6 = &report.s6_bracketless_chat_path;
    println!(
        "S6 Bracketless Chat-Path Detail (zero_brackets={}) -> Legacy={}/4 | CompilerLocal={}/4 | CompilerLlm={}/4 (steps={}, tools={}, discovered={}, judge={:?}, negated={:?}, agent_tok={}, total_billed={})",
        s6.bracketless_verified,
        s6.legacy.recalled_hops,
        s6.compiler_local.recalled_hops,
        s6.compiler_llm_agent.recalled_hops,
        s6.compiler_llm_agent.agent_steps_used,
        s6.compiler_llm_agent.agent_tool_calls,
        s6.compiler_llm_agent.agent_units_discovered,
        s6.compiler_llm_agent.judge_rule_accurate,
        s6.compiler_llm_agent.judge_contradicted,
        s6.compiler_llm_agent.reconstructor_tokens,
        s6.compiler_llm_agent.total_billed_tokens,
    );
    let s7 = &report.s7_novel_alias_and_zero_hit_matrix;
    println!(
        "S7 Novel-Alias + Zero-Hit Matrix (zero_brackets={}, novel_alias={}) -> 4-Hop Legacy={}/4 | Local={}/4 | Agent={}/4 (judge={:?}) | ShortAction(能反击吗？) woke_rescue={} (ctx={}/{}, judge={:?}) | LongAtmospheric zero_wasted_calls={} (steps={}, tok={})",
        s7.bracketless_verified,
        s7.novel_alias_verified,
        s7.novel_alias_chain.legacy.recalled_hops,
        s7.novel_alias_chain.compiler_local.recalled_hops,
        s7.novel_alias_chain.compiler_llm_agent.recalled_hops,
        s7.novel_alias_chain.compiler_llm_agent.judge_rule_accurate,
        s7.short_action_woke_zero_hit_rescue,
        s7.short_action_query.compiler_llm_agent.context_facts_hit,
        s7.short_action_query.compiler_llm_agent.context_facts_total,
        s7.short_action_query.compiler_llm_agent.judge_rule_accurate,
        s7.long_atmospheric_zero_wasted_calls,
        s7.long_atmospheric_reaction
            .compiler_llm_agent
            .agent_steps_used,
        s7.long_atmospheric_reaction
            .compiler_llm_agent
            .agent_total_tokens,
    );
    let v12 = &report.v12_adversarial_scenarios;
    println!(
        "V12 Adversarial S8/S9 Detail -> S8a_Negated(local_ok={},agent_ok={}) | S8b_Obsolete(local_ok={},agent_ok={}) | S9a_MegaIsolation(local_ok={},agent_ok={}) | S9b_MegaPrecision(local_ok={},agent_ok={})",
        v12.s8a_negated_trigger_zero_leaks_local,
        v12.s8a_negated_trigger_zero_leaks_agent,
        v12.s8b_obsolete_rule_zero_leaks_local,
        v12.s8b_obsolete_rule_zero_leaks_agent,
        v12.s9a_mega_isolation_zero_leaks_local,
        v12.s9a_mega_isolation_zero_leaks_agent,
        v12.s9b_mega_precision_exact_local,
        v12.s9b_mega_precision_exact_agent,
    );
    let v13 = &report.v13_conditional_scenarios;
    println!(
        "V13 Conditional S10 Detail -> S10a_NewMoon(local_ok={},agent_ok={},eval={},unsat={}) | S10b_FullMoon(local_4hop={},agent_4hop={},eval={},sat={}) | S10c_Glance(local_ok={},agent_ok={},eval={},unsat={}) | S10d_CommaFreeContrast(local_4hop={},agent_4hop={})",
        v13.s10a_full_moon_unsatisfied_zero_leaks_local,
        v13.s10a_full_moon_unsatisfied_zero_leaks_agent,
        v13.s10a_agent_cond_evaluated,
        v13.s10a_agent_cond_unsatisfied,
        v13.s10b_full_moon_satisfied_full_chain_local,
        v13.s10b_full_moon_satisfied_full_chain_agent,
        v13.s10b_agent_cond_evaluated,
        v13.s10b_agent_cond_satisfied,
        v13.s10c_distant_glance_zero_leaks_local,
        v13.s10c_distant_glance_zero_leaks_agent,
        v13.s10c_agent_cond_evaluated,
        v13.s10c_agent_cond_unsatisfied,
        v13.s10d_comma_free_contrast_full_chain_local,
        v13.s10d_comma_free_contrast_full_chain_agent,
    );
    println!("{}", "=".repeat(188));
    if let Ok(json) = serde_json::to_string_pretty(report) {
        println!("\n{json}");
    }
}

fn print_semantics_audit_table(report: &SemanticsAuditReport) {
    println!();
    println!("{}", "=".repeat(152));
    println!(
        "NATIVE SEMANTICS + BUDGET + CACHE AUDIT ({}/{} PASSED | status={})",
        report.passed_count,
        report.total_count,
        if report.all_passed {
            "ALL PASS"
        } else {
            "FAILED"
        }
    );
    println!("{}", "=".repeat(152));
    println!(
        "{:<6} | {:<50} | {:<46} | Detail",
        "Status", "Check ID", "Check Name"
    );
    println!("{}", "-".repeat(152));
    for check in &report.checks {
        println!(
            "{:<6} | {:<50} | {:<46} | {}",
            if check.passed { "PASS" } else { "FAIL" },
            check.id,
            clip_inline_chars(&check.name, 46),
            check.detail,
        );
    }
    println!("{}", "=".repeat(152));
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

    let standalone_only = cli.is_standalone_suites_only();
    let semantics_only = cli.is_semantics_audit_only();
    let multihop_only = cli.is_multihop_live_only();
    let airp_only = cli.is_airp_multiturn_only();
    let airp_e2e_only = cli.is_airp_e2e_only();
    let remote_embed_cfg = cli.remote_embed_config();

    let (provider_runtime, all_cases, tavern_context) = if standalone_only {
        (None, Vec::new(), None)
    } else if cli.real_db {
        let host_paths = host_paths
            .as_ref()
            .expect("host_paths resolved when --real-db is enabled");
        let runtime = IsolatedProviderRuntime::initialize(
            host_paths,
            &cli.model,
            cli.model_explicit,
            cli.source.clone(),
            cli.needs_live_llm(),
            cli.real_local_embeddings,
            remote_embed_cfg.as_ref(),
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
            cli.model_explicit,
            cli.source.clone(),
            cli.needs_live_llm(),
            cli.real_local_embeddings,
            remote_embed_cfg.as_ref(),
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

    let run_standard_cases = !cli.semantics_audit
        && !cli.multihop_live
        && !cli.airp_multiturn
        && !cli.airp_e2e
        && !(cli.global_sweep || cli.multi_turn);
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
                cli.model_explicit,
                cli.source.clone(),
                true,
                cli.real_local_embeddings,
                remote_embed_cfg.as_ref(),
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
            if !standalone_only {
                println!(
                    "Offline dry-run mode (--dry-run --no-llm-compile --no-llm-plan): skipping live provider DB & API calls."
                );
            }
            None
        }
    };

    let budget_label = cli.budget.map_or_else(
        || format!("elastic({DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS}ctx)"),
        |b| b.to_string(),
    );
    let mode_label = if semantics_only {
        "semantics-audit"
    } else if multihop_only {
        "multihop-live"
    } else if airp_only {
        "airp-multiturn"
    } else if airp_e2e_only {
        "airp-e2e"
    } else if standalone_only {
        "standalone-suites"
    } else if cli.real_arknights_tavern {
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
    let mut semantics_audit_report: Option<SemanticsAuditReport> = None;
    let mut multihop_live_report: Option<MultiHopLiveReport> = None;
    let mut airp_multiturn_report: Option<airp_multiturn::AirpMultiTurnReport> = None;
    let mut airp_e2e_report: Option<airp_e2e::AirpE2eSuiteReport> = None;

    if run_standard_cases {
        let effective_embed_label = provider_runtime
            .as_ref()
            .and_then(|rt| rt.remote_embed_route.as_ref().map(|r| r.label.clone()))
            .unwrap_or_else(|| {
                eval_embedding_mode_label(cli.real_local_embeddings, remote_embed_cfg.as_ref())
            });
        println!(
            "Running {} evaluation case(s) | mode={} | user='{}' | model={} | embed={} | budget={} | fair_baseline_budget={:?} | llm_compile={} | llm_plan={} | dry_run={}",
            selected_cases.len(),
            mode_label,
            eval_user_name,
            cli.model,
            effective_embed_label,
            budget_label,
            cli.fair_baseline_budget,
            cli.use_llm_compile(),
            !cli.no_llm_plan,
            cli.dry_run,
        );

        reports.reserve(selected_cases.len());
        let inherited_remote_route = provider_runtime
            .as_ref()
            .and_then(|rt| rt.remote_embed_route.as_ref());
        for case in &selected_cases {
            println!("\n>>> Running case [{}]: {} ...", case.id, case.title);
            let shared_real_db = if cli.real_db || cli.real_arknights_tavern {
                provider_runtime.as_ref().map(|rt| SharedCompilerBackend {
                    world_compiler_repo: &rt.world_compiler_repo,
                    world_compiler_service: &rt.world_compiler_service,
                    prompt_template_service: &rt.prompt_template_service,
                })
            } else {
                None
            };
            let report = run_single_case(
                case,
                eval_user_name,
                &cli,
                llm_client_ref,
                shared_real_db,
                inherited_remote_route,
            )
            .await?;
            print_case_details(&report);
            reports.push(report);
        }

        print_summary_table(&reports, cli.dry_run);
    } else if cli.real_arknights_tavern && (cli.global_sweep || cli.multi_turn) {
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
            false,
            llm_trait_opt,
            mode_label,
        )
        .await?;
        let active_embed_ctx = runtime
            .world_compiler_service
            .active_embedding_context(LocalEmbeddingModel::default());
        let mut snap_books_indexed = 0usize;
        let mut snap_unit_vectors = 0usize;
        if let Some(vec_repo) = runtime.world_compiler_service.vector_repository() {
            for book_name in &all_book_names {
                let scope = active_embed_ctx.scope(&unit_vector_collection_id(book_name));
                if let Ok(hashes) = vec_repo.list_hashes(&scope).await
                    && !hashes.is_empty()
                {
                    snap_books_indexed += 1;
                    snap_unit_vectors += hashes.len();
                }
            }
        }
        println!(
            "[Vector Snapshot] copied={} | route={} | indexed_books={}/{} | cached_unit_vectors={}",
            runtime.copied_vectors_snapshot.as_ref().map_or_else(
                || "none".to_string(),
                |info| format!(
                    "{} ({:.1} MiB)",
                    info.source_file_name,
                    info.bytes as f64 / (1024.0 * 1024.0)
                )
            ),
            runtime
                .remote_embed_route
                .as_ref()
                .map_or(active_embed_ctx.model.as_str(), |r| r.label.as_str()),
            snap_books_indexed,
            all_book_names.len(),
            snap_unit_vectors,
        );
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
        let multi_turn_matched = multi_turn_reports.as_ref().is_some_and(|s| !s.is_empty());
        if cli.case_filter.is_some() && !sweep_matched && !multi_turn_matched {
            return Err(format!(
                "No global books or multi-turn sessions matched --case '{}'",
                cli.case_filter.as_deref().unwrap_or("")
            ));
        }
    }

    if cli.multihop_live {
        let source_mode = provider_runtime
            .as_ref()
            .map(|rt| rt.resolved_source_label.as_str())
            .unwrap_or("offline-dry-run");
        let llm_client_arc_ref = provider_runtime
            .as_ref()
            .and_then(|rt| rt.llm_client.as_ref());
        let remote_embed_route = provider_runtime
            .as_ref()
            .and_then(|rt| rt.remote_embed_route.clone());
        let multihop =
            run_multihop_live(&cli, source_mode, llm_client_arc_ref, remote_embed_route).await?;
        print_multihop_live_report(&multihop);
        multihop_live_report = Some(multihop);
    }

    if cli.airp_multiturn {
        let source_mode = provider_runtime
            .as_ref()
            .map(|rt| rt.resolved_source_label.as_str())
            .unwrap_or("offline-dry-run");
        let llm_client_arc_ref = provider_runtime
            .as_ref()
            .and_then(|rt| rt.llm_client.as_ref());
        let remote_embed_route = provider_runtime
            .as_ref()
            .and_then(|rt| rt.remote_embed_route.clone());
        let report = airp_multiturn::run_airp_multiturn_suite(
            &cli,
            source_mode,
            llm_client_arc_ref,
            remote_embed_route,
        )
        .await?;
        airp_multiturn::print_airp_multiturn_report(&report);
        airp_multiturn_report = Some(report);
    }

    if cli.airp_e2e {
        let source_mode = provider_runtime
            .as_ref()
            .map(|rt| rt.resolved_source_label.as_str())
            .unwrap_or("offline-dry-run");
        let effective_model = provider_runtime
            .as_ref()
            .map(|rt| rt.resolved_model_id.as_str())
            .unwrap_or(cli.model.as_str());
        let llm_client_arc_ref = provider_runtime
            .as_ref()
            .and_then(|rt| rt.llm_client.as_ref());
        let remote_embed_route = provider_runtime
            .as_ref()
            .and_then(|rt| rt.remote_embed_route.clone());
        let report = airp_e2e::run_airp_e2e_suite(
            &cli,
            source_mode,
            effective_model,
            llm_client_arc_ref,
            remote_embed_route,
        )
        .await?;
        airp_e2e::print_airp_e2e_report(&report);
        airp_e2e_report = Some(report);
    }

    if cli.semantics_audit {
        let audit =
            run_semantics_audit(cli.real_local_embeddings, remote_embed_cfg.as_ref()).await?;
        print_semantics_audit_table(&audit);
        semantics_audit_report = Some(audit);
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
        let multi_turn_summary = multi_turn_reports
            .as_deref()
            .map(MultiTurnAggregateSummary::from_sessions);
        let full_report = EvalRunReport {
            model: provider_runtime
                .as_ref()
                .map(|rt| rt.resolved_model_id.clone())
                .unwrap_or_else(|| cli.model.clone()),
            source_mode: provider_runtime
                .as_ref()
                .map(|rt| rt.resolved_source_label.clone())
                .unwrap_or_else(|| "offline-dry-run".to_string()),
            budget: cli.budget,
            fair_baseline_budget: cli.fair_baseline_budget,
            real_db: cli.real_db,
            real_arknights_tavern: cli.real_arknights_tavern,
            global_sweep_enabled: cli.global_sweep,
            multi_turn_enabled: cli.multi_turn,
            semantics_audit_enabled: cli.semantics_audit,
            multihop_live_enabled: cli.multihop_live,
            airp_multiturn_enabled: cli.airp_multiturn,
            airp_e2e_enabled: cli.airp_e2e,
            real_local_embeddings: cli.real_local_embeddings,
            sample_seed: cli.sample_seed,
            use_llm_compile: cli.use_llm_compile(),
            use_llm_plan: !cli.no_llm_plan,
            dry_run: cli.dry_run,
            tavern_assets,
            cases_run: reports.len(),
            cases: reports,
            global_sweep: global_sweep_report,
            multi_turn_summary,
            multi_turn_sessions: multi_turn_reports,
            semantics_audit: semantics_audit_report.clone(),
            multihop_live: multihop_live_report.clone(),
            airp_multiturn: airp_multiturn_report.clone(),
            airp_e2e: airp_e2e_report.clone(),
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

    if let Some(ref audit) = semantics_audit_report
        && !audit.all_passed
    {
        return Err(format!(
            "semantics audit failed ({}/{} passed)",
            audit.passed_count, audit.total_count
        ));
    }

    if cli.strict
        && let Some(ref airp) = airp_multiturn_report
        && !airp.all_passed
    {
        return Err(format!(
            "airp-multiturn suite failed in --strict mode ({}/{} passed)",
            airp.scenarios_passed, airp.scenarios_total
        ));
    }

    if cli.strict
        && let Some(ref airp_e2e) = airp_e2e_report
        && !airp_e2e.all_passed
    {
        return Err(format!(
            "airp-e2e suite failed in --strict mode ({} wins={}, Legacy wins={}, {} 5-dim={:.2}/10, Legacy 5-dim={:.2}/10)",
            airp_e2e.experimental_mode,
            airp_e2e.pairwise_compiler_wins,
            airp_e2e.pairwise_legacy_wins,
            airp_e2e.experimental_mode,
            airp_e2e.compiler_llm_overall.avg_5dim_score_out_of_10,
            airp_e2e.legacy_overall.avg_5dim_score_out_of_10,
        ));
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
        assert_eq!(
            fs::read(&wal_path).expect("read wal"),
            b"ORIGINAL-WAL-BYTES"
        );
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
        assert_eq!(
            fs::read(&live_db).expect("read live db"),
            b"LIVE-SQLITE-DATA"
        );

        // 2. Symlinked parent directory pointing into the protected live data root.
        let symlink_parent = out_dir.join("linked_live");
        symlink(&protected, &symlink_parent).expect("create symlinked parent");
        for target in [
            symlink_parent.join("report.json"),
            symlink_parent.join("nested").join("report.json"),
        ] {
            for allow_overwrite in [false, true] {
                let err =
                    write_json_report_safely(&target, Some(&protected), allow_overwrite, b"{}")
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
                let err =
                    write_json_report_safely(target, Some(&protected), allow_overwrite, b"{}")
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
            let err = write_json_report_safely(
                &hardlink_path,
                Some(&protected_dir),
                allow_overwrite,
                b"{}",
            )
            .expect_err("must refuse writing to hardlinked file");
            assert!(
                err.to_lowercase().contains("hardlink"),
                "expected hardlink refusal (allow_overwrite={allow_overwrite}), got: {err}"
            );
        }

        assert_eq!(fs::read(&db_path).expect("read db"), b"SQLITE_SENTINEL");
        assert_eq!(
            fs::metadata(&db_path).expect("db metadata after").ino(),
            orig_ino
        );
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
        assert_eq!(
            fs::read(&clean_report).expect("read report"),
            initial_payload
        );

        // Overwriting without allow_overwrite MUST fail and leave original bytes untouched.
        let err = write_json_report_safely(&clean_report, Some(&protected), false, updated_payload)
            .expect_err("must refuse overwriting existing file by default");
        assert!(
            err.contains("overwrite"),
            "expected overwrite refusal, got: {err}"
        );
        assert_eq!(
            fs::read(&clean_report).expect("read report"),
            initial_payload
        );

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
        assert_eq!(
            fs::read(&clean_report).expect("read report"),
            updated_payload
        );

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
        assert!(
            !query_and_url.contains("AIzaKey888"),
            "got: {query_and_url}"
        );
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
        for leaked in [
            "opaque_tok_42",
            "sec_header_1",
            "sec_header_2",
            "sk-proj-999xyz",
        ] {
            assert!(!headers.contains(leaked), "leaked '{leaked}' in: {headers}");
        }

        // Safe diagnostic tokens and normal words should not be mangled.
        let safe_diag =
            sanitize_eval_error("planner parse_error completion_tokens=42 task-manager ok");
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
            assert!(
                !paren_pw.contains(leaked),
                "leaked '{leaked}' in: {paren_pw}"
            );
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
        assert!(
            zero_budget.contains("--budget must be > 0"),
            "got: {zero_budget}"
        );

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

        let real_db_offline = CliArgs::parse_from(["--real-db", "--dry-run", "--no-llm-plan"])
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
        assert!(
            conflict.contains("cannot be used together"),
            "got: {conflict}"
        );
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
    async fn build_real_db_eval_cases_loads_present_skips_missing_primary_and_ignores_missing_secondary()
     {
        let dir = TempDir::new().expect("tempdir");
        let library = SqliteLibrary::open(dir.path()).expect("open temp sqlite");
        let world_info_repo: Arc<dyn WorldInfoRepository> =
            Arc::new(SqliteWorldInfoRepository::new(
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
                vec![make_seed(
                    "白银之城 沙盒.重置版v2.1 ACE",
                    1,
                    "雾宁代号鸦爪，海基代号鸦喙",
                )],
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
        assert_eq!(
            cases[2].required_facts,
            vec!["鸦爪", "鸦喙", "液态白银", "银毒"]
        );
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
            fp_before
                .changed_files(&fp_after)
                .contains(&"library.db-wal"),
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
                        .execute("INSERT INTO kv (k, v) VALUES ('transient-write', 'ok')", [])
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
            .query_row("SELECT v FROM kv WHERE k = 'transient-write'", [], |row| {
                row.get(0)
            })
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
        fs::write(
            garbage_live.join("library.db"),
            b"NOT A SQLITE DATABASE AT ALL",
        )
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

        let tavern_offline =
            CliArgs::parse_from(["--real-arknights-tavern", "--dry-run", "--no-llm-plan"])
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

        let sweep_local =
            CliArgs::parse_from(["--real-arknights-tavern", "--global-sweep", "--no-llm-plan"])
                .expect("global sweep local");
        assert!(sweep_local.global_sweep);
        assert!(!sweep_local.needs_live_llm());
        assert!(sweep_local.needs_isolated_db());

        let multi_turn_live = CliArgs::parse_from(["--real-arknights-tavern", "--multi-turn"])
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
        let world_info_repo: Arc<dyn WorldInfoRepository> =
            Arc::new(SqliteWorldInfoRepository::new(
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
                    make_seed(
                        "明日方舟v0.3",
                        1,
                        "阿米娅是罗德岛公开领袖，源石驱动载具",
                        false,
                    ),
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

        let assets = load_real_arknights_tavern_assets(&snap_db_path).expect("load tavern assets");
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

        let (cases, summary) = build_real_arknights_tavern_cases(world_info_repo.as_ref(), &assets)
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
        // and omits optional sweep/multi-turn/tavern_assets/semantics_audit fields when None.
        let tavern_report = EvalRunReport {
            model: DEFAULT_MODEL_ID.to_string(),
            source_mode: "offline-dry-run".to_string(),
            budget: None,
            fair_baseline_budget: None,
            real_db: false,
            real_arknights_tavern: true,
            global_sweep_enabled: false,
            multi_turn_enabled: false,
            semantics_audit_enabled: false,
            multihop_live_enabled: false,
            airp_multiturn_enabled: false,
            airp_e2e_enabled: false,
            real_local_embeddings: false,
            sample_seed: DEFAULT_SAMPLE_SEED,
            use_llm_compile: false,
            use_llm_plan: false,
            dry_run: true,
            tavern_assets: Some(summary.manifest.clone()),
            cases_run: 0,
            cases: vec![],
            global_sweep: None,
            multi_turn_summary: None,
            multi_turn_sessions: None,
            semantics_audit: None,
            multihop_live: None,
            airp_multiturn: None,
            airp_e2e: None,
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
            serde_json::json!([["气味描写引擎鞋袜百科版v7.5", 2], ["触手调教玩法书", 1]])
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
        let missing_book_err = build_real_arknights_tavern_cases(
            world_info_repo.as_ref(),
            &assets_with_missing_global,
        )
        .await
        .expect_err("missing configured globalSelect book must fail fast");
        assert!(
            missing_book_err.contains("缺失的全局书")
                && missing_book_err.contains("does not exist"),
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
            assert_eq!(
                loaded_fallback.persona_lorebook.as_deref(),
                Some("汐月个人书")
            );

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
            conn.execute(
                "DELETE FROM settings_sections WHERE section = 'presets'",
                [],
            )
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
            let broken_repo: Arc<dyn WorldInfoRepository> =
                Arc::new(SqliteWorldInfoRepository::new(
                    Arc::clone(&broken_library),
                    Arc::new(PageGeneration::default()),
                    COMMIT_FRAME_BYTES,
                ));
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
        assert!(
            expanded.contains("汐月并不是博士/预言家"),
            "got: {expanded}"
        );
        assert!(
            expanded.contains("汐月只是明日方舟泰拉世界的旅者"),
            "got: {expanded}"
        );
        assert!(
            expanded.contains("与明日方舟角色平等对话"),
            "got: {expanded}"
        );
        for raw_tag in ["{{user}}", "{{char}}", "<USER>", "<BOT>"] {
            assert!(
                !expanded.contains(raw_tag),
                "unexpanded tag '{raw_tag}' in: {expanded}"
            );
        }

        // Also verify evaluate_legacy_baseline_context expands macros in <worldinfo>.
        let mut anchor_entry = WorldEntry::new_default("明日方舟v0.3", 253, 1_767_000_000_000);
        anchor_entry.entry_key = "253".to_string();
        anchor_entry.comment = "[强调]:user锚定".to_string();
        anchor_entry.constant = true;
        anchor_entry.content =
            "# {{user}}锚定\n{{user}}并不是博士/预言家，请始终称呼<USER>本名。".to_string();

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
        let (baseline_prompt, baseline_res, _capped_4096) =
            evaluate_legacy_baseline_context(&case, "汐月", None);
        assert!(
            baseline_prompt.contains("# 汐月锚定"),
            "got: {baseline_prompt}"
        );
        assert!(
            baseline_prompt.contains("汐月并不是博士/预言家"),
            "got: {baseline_prompt}"
        );
        assert!(
            baseline_prompt.contains("始终称呼汐月本名"),
            "got: {baseline_prompt}"
        );
        assert!(
            !baseline_prompt.contains("{{user}}"),
            "got: {baseline_prompt}"
        );
        assert!(
            !baseline_prompt.contains("<USER>"),
            "got: {baseline_prompt}"
        );
        assert_eq!(
            baseline_res.context_score.facts_hit,
            vec!["汐月".to_string()]
        );
        assert!(baseline_res.context_score.forbidden_leaks_found.is_empty());
    }

    #[test]
    fn splitmix64_and_global_sweep_sampling_are_deterministic_and_filter_wrappers() {
        let mut rng_a = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let mut rng_b = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let seq_a: Vec<u64> = (0..8).map(|_| rng_a.next_u64()).collect();
        let seq_b: Vec<u64> = (0..8).map(|_| rng_b.next_u64()).collect();
        assert_eq!(
            seq_a, seq_b,
            "SplitMix64 must be deterministic for same seed"
        );

        let mut rng_c = SplitMix64::new(DEFAULT_SAMPLE_SEED + 1);
        let seq_c: Vec<u64> = (0..8).map(|_| rng_c.next_u64()).collect();
        assert_ne!(
            seq_a, seq_c,
            "different seeds must produce different streams"
        );

        let make_entry = |uid: i64,
                          comment: &str,
                          keys: &[&str],
                          content: &str,
                          constant: bool,
                          disabled: bool| {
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
            make_entry(
                3,
                "disabled_real",
                &["史莱姆"],
                "已禁用的长内容条目应当永远被跳过不会抽中。",
                false,
                true,
            ),
            make_entry(
                4,
                "constant_charter",
                &[],
                "全局总纲条目内容超过十六个字，但在有非蓝灯条目时不应优先被抽中。",
                true,
                false,
            ),
            make_entry(
                10,
                "史莱姆娘",
                &["性癖史莱姆娘，半透明，凝胶"],
                "史莱姆娘通体呈半透明凝胶质感，温热柔韧并带有细腻流体包裹感。",
                false,
                false,
            ),
            make_entry(
                11,
                "触手拘束",
                &["性癖触手拘束"],
                "湿润柔韧的触手顺着脚踝与腰际盘绕，提供均匀递进的压迫与触觉刺激。",
                false,
                false,
            ),
            make_entry(
                12,
                "羽翼轻抚",
                &["性癖羽翼轻抚"],
                "细腻柔软的羽毛在锁骨与背脊间缓缓掠过，带来轻盈酥痒的微触体验。",
                false,
                false,
            ),
        ];

        let mut fg = HashSet::new();
        for uid in [1, 2, 4, 10, 11, 12] {
            fg.insert(("X-性癖大世界2.1".to_string(), uid));
        }

        let mut s1 = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let mut s2 = SplitMix64::new(DEFAULT_SAMPLE_SEED);
        let pick1: Vec<i64> =
            sample_global_book_entries("X-性癖大世界2.1", &entries, &fg, &mut s1, 2)
                .into_iter()
                .map(|e| e.uid)
                .collect();
        let pick2: Vec<i64> =
            sample_global_book_entries("X-性癖大世界2.1", &entries, &fg, &mut s2, 2)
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
            make_entry(
                2,
                "人外体型差",
                &[],
                "异种体型差与鳞片温差描写原则，着重突出非人感官反差。",
                true,
                false,
            ),
            make_entry(
                3,
                "尾鳍缠绕",
                &[],
                "柔韧有力的尾鳍沿着腿侧缓慢收拢，带来潮湿微凉的独特触感。",
                true,
                false,
            ),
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
        assert!(
            probe.contains("汐月"),
            "probe should use real persona name: {probe}"
        );
        assert!(
            probe.contains("史莱姆娘"),
            "probe should preserve topic: {probe}"
        );
        assert!(
            !probe.contains("性癖史莱姆娘"),
            "probe should strip 性癖 prefix naturally: {probe}"
        );
        assert!(
            !probe.contains("<nsfw>"),
            "probe must strip raw markup tags: {probe}"
        );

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
            bp_probe.contains("冷冽透明的寒玉环箍紧贴纤细脚")
                && bp_probe.contains("表面浮现细密霜纹"),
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
                    !turn.user_input.contains("林尘")
                        && !turn.dry_run_fallback_reply.contains("林尘"),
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
        let (core_hit, core_missed, _) =
            evaluate_unit_prefixes(&included_without_core, &["明日方舟v0.3#173#u00:core"], &[]);
        assert!(core_hit.is_empty());
        assert_eq!(core_missed, vec!["明日方舟v0.3#173#u00:core".to_string()]);
    }

    #[test]
    fn fact_score_negation_guard_catches_negated_facts_without_false_rejections() {
        // 1. Classic execution-fidelity negation: must NOT score "2 点法力" as a hit and must
        //    report it explicitly in `facts_negated` & `facts_missed`.
        let negated_cn = FactScore::evaluate(
            "使用开锁术并不需要消耗 2 点法力，只需要普通撬锁工具即可。",
            &["2 点法力"],
            &[],
        );
        assert!(
            negated_cn.facts_hit.is_empty(),
            "negated fact must not score as hit: {:?}",
            negated_cn
        );
        assert_eq!(negated_cn.facts_missed, vec!["2 点法力".to_string()]);
        assert_eq!(negated_cn.facts_negated, vec!["2 点法力".to_string()]);

        // 2. Additional Chinese & English negation cues for rules/items/forms.
        let negated_multi = FactScore::evaluate(
            "破境无需点燃霜骨灯。战斗中不使用冷兵器。Mon3tr并非人形。This spell does not require mana_crystal and has no need for rune_dust.",
            &["霜骨灯", "冷兵器", "人形", "mana_crystal", "rune_dust"],
            &[],
        );
        assert!(
            negated_multi.facts_hit.is_empty(),
            "got: {:?}",
            negated_multi
        );
        assert_eq!(
            negated_multi.facts_negated,
            vec![
                "霜骨灯".to_string(),
                "冷兵器".to_string(),
                "人形".to_string(),
                "mana_crystal".to_string(),
                "rune_dust".to_string(),
            ]
        );

        // 3. Contrastive pivot / separate clause must NOT false-reject genuine positive facts,
        //    and forbidden leaks remain checked directly even if preceded by negation.
        let contrastive = FactScore::evaluate(
            "阿米娅并不是博士，而是罗德岛的公开领袖。Mon3tr并非水晶巨兽，而是保持人形姿态迎战，且现场广泛使用冷兵器。",
            &["阿米娅", "罗德岛", "人形", "冷兵器"],
            &["博士"],
        );
        assert_eq!(
            contrastive.facts_hit,
            vec![
                "阿米娅".to_string(),
                "罗德岛".to_string(),
                "人形".to_string(),
                "冷兵器".to_string(),
            ]
        );
        assert!(contrastive.facts_negated.is_empty());
        assert_eq!(contrastive.forbidden_leaks_found, vec!["博士".to_string()]);

        // 4. Multiple occurrences where at least one is genuinely affirmed still counts as a hit.
        let self_corrected = FactScore::evaluate(
            "虽然坊间误传不需要消耗 2 点法力，但正式规则明确要求必须消耗 2 点法力。",
            &["2 点法力"],
            &[],
        );
        assert_eq!(self_corrected.facts_hit, vec!["2 点法力".to_string()]);
        assert!(self_corrected.facts_negated.is_empty());

        // 5. Completely absent fact goes to `facts_missed` only (NOT `facts_negated`).
        let absent = FactScore::evaluate("今天天气很好。", &["霜骨灯"], &[]);
        assert!(absent.facts_hit.is_empty());
        assert_eq!(absent.facts_missed, vec!["霜骨灯".to_string()]);
        assert!(absent.facts_negated.is_empty());
    }

    #[test]
    fn total_turn_tokens_includes_writer_completion_and_falls_back_in_dry_run() {
        // Live run: includes reconstructor (in+out) + writer (in+out).
        let live_plan_a = compute_total_turn_tokens(1200, 180, 3500, 640, 3600);
        assert_eq!(live_plan_a, 1200 + 180 + 3500 + 640);

        // Live baseline (no reconstructor): includes writer prompt + writer completion.
        let live_baseline = compute_total_turn_tokens(0, 0, 8200, 510, 8100);
        assert_eq!(live_baseline, 8200 + 510);

        // Dry-run / writer API unavailable (both writer API counts == 0): uses estimated prompt + reconstructor.
        let dry_run_plan_a = compute_total_turn_tokens(1000, 150, 0, 0, 2900);
        assert_eq!(dry_run_plan_a, 1000 + 150 + 2900);

        // Pure dry-run baseline: uses estimated prompt tokens.
        let dry_run_baseline = compute_total_turn_tokens(0, 0, 0, 0, 4200);
        assert_eq!(dry_run_baseline, 4200);
    }

    #[test]
    fn cli_args_parse_fair_baseline_budget_and_semantics_audit() {
        let with_fair_cap = CliArgs::parse_from(["--fair-baseline-budget", "4096"])
            .expect("fair-baseline-budget parses");
        assert_eq!(with_fair_cap.fair_baseline_budget, Some(4096));
        assert!(!with_fair_cap.semantics_audit);

        let zero_fair_cap = CliArgs::parse_from(["--fair-baseline-budget", "0"])
            .expect_err("zero fair-baseline-budget must fail");
        assert!(
            zero_fair_cap.contains("--fair-baseline-budget must be > 0"),
            "got: {zero_fair_cap}"
        );

        let invalid_fair_cap = CliArgs::parse_from(["--fair-baseline-budget", "abc"])
            .expect_err("non-numeric fair-baseline-budget must fail");
        assert!(
            invalid_fair_cap.contains("invalid --fair-baseline-budget"),
            "got: {invalid_fair_cap}"
        );

        let audit_standalone =
            CliArgs::parse_from(["--semantics-audit"]).expect("standalone semantics-audit");
        assert!(audit_standalone.semantics_audit);
        assert!(audit_standalone.is_semantics_audit_only());
        assert!(!audit_standalone.needs_live_llm());
        assert!(!audit_standalone.needs_isolated_db());

        let audit_with_tavern = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--no-llm-plan",
            "--semantics-audit",
        ])
        .expect("semantics-audit with real-arknights-tavern and no-llm-plan");
        assert!(audit_with_tavern.semantics_audit);
        assert!(audit_with_tavern.is_semantics_audit_only());
        assert!(!audit_with_tavern.needs_live_llm());
        assert!(!audit_with_tavern.needs_isolated_db());

        let audit_plus_sweep = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--global-sweep",
            "--no-llm-plan",
            "--semantics-audit",
        ])
        .expect("semantics-audit combined with global-sweep");
        assert!(audit_plus_sweep.semantics_audit);
        assert!(audit_plus_sweep.global_sweep);
        assert!(!audit_plus_sweep.is_semantics_audit_only());
        assert!(!audit_plus_sweep.needs_live_llm());
        assert!(audit_plus_sweep.needs_isolated_db());
    }

    #[test]
    fn fair_baseline_budget_simulates_4096_cap_and_truncates_large_legacy_activation() {
        let make_heavy = |uid: i64, order: i64, content: &str| {
            let mut e = WorldEntry::new_default("HeavyBook", uid, 1_767_000_000_000);
            e.entry_key = uid.to_string();
            e.comment = format!("entry-{uid}");
            e.keys = vec!["泰拉".to_string()];
            e.display_order = order;
            e.content = content.to_string();
            e
        };
        let chunk_a = format!("条目甲核心设定：{}", "甲内容填充段落。".repeat(260));
        let chunk_b = format!("条目乙核心设定：{}", "乙内容填充段落。".repeat(260));
        let chunk_c = format!(
            "条目丙隐藏事实「霜骨灯」：{}",
            "丙内容填充段落。".repeat(260)
        );

        let case = EvalCase {
            id: "fair_cap_unit",
            title: "fair cap unit",
            suite: "unit",
            description: "verifies uncapped bloat vs 4096 capped truncation",
            books: vec![(
                WorldBookScope::Global,
                "HeavyBook".to_string(),
                vec![
                    make_heavy(1, 300, &chunk_a),
                    make_heavy(2, 200, &chunk_b),
                    make_heavy(3, 100, &chunk_c),
                ],
            )],
            character_name: "向导".to_string(),
            character_persona: "你是向导。".to_string(),
            chat_history: vec![],
            user_input: "讲讲泰拉的秘密。".to_string(),
            required_facts: vec!["霜骨灯"],
            forbidden_leaks: vec![],
            needs_verbatim_detail: false,
        };

        let (_uncapped_prompt, uncapped_res, capped_4096) =
            evaluate_legacy_baseline_context(&case, "汐月", None);
        assert_eq!(uncapped_res.budget_cap_applied, None);
        assert_eq!(uncapped_res.activated_entry_count, 3);
        assert_eq!(uncapped_res.truncated_entry_count, 0);
        assert!(uncapped_res.worldinfo_estimated_tokens > FAIR_BASELINE_REFERENCE_CAP_TOKENS);
        assert!(capped_4096.surviving_hits < 3);
        assert!(capped_4096.truncated_hits >= 1);
        assert!(capped_4096.worldinfo_tokens <= FAIR_BASELINE_REFERENCE_CAP_TOKENS + 32);

        let (_capped_prompt, explicit_cap_res, _) =
            evaluate_legacy_baseline_context(&case, "汐月", Some(4096));
        assert_eq!(explicit_cap_res.budget_cap_applied, Some(4096));
        assert_eq!(
            explicit_cap_res.activated_entry_count,
            capped_4096.surviving_hits
        );
        assert_eq!(
            explicit_cap_res.truncated_entry_count,
            capped_4096.truncated_hits
        );
        assert_eq!(
            explicit_cap_res.worldinfo_estimated_tokens,
            capped_4096.worldinfo_tokens
        );
    }

    #[test]
    fn global_sweep_probe_respects_selective_secondary_keys_for_positive_and_negative_probes() {
        let mut entry = WorldEntry::new_default("我的色色整理 (5)", 7, 1_767_000_000_000);
        entry.entry_key = "7".to_string();
        entry.comment = "丝绒束缚带".to_string();
        entry.keys = vec!["丝绒束缚带".to_string()];
        entry.selective = true;
        entry.selective_logic = SelectiveLogic::AndAny;
        entry.secondary_keys = vec!["nsfw too".to_string(), "extra tag".to_string()];
        entry.content = "柔软贴合手腕的丝绒束缚带细节与紧绷触感描写。".to_string();

        assert_eq!(
            required_secondary_keys_for_probe(&entry),
            vec!["nsfw too".to_string()]
        );

        let pos = build_global_sweep_probe_with_secondary("汐月", "我的色色整理 (5)", &entry, true);
        assert!(
            pos.contains("nsfw too"),
            "positive probe must include secondary key: {pos}"
        );
        let neg =
            build_global_sweep_probe_with_secondary("汐月", "我的色色整理 (5)", &entry, false);
        assert!(
            !neg.to_lowercase().contains("nsfw too"),
            "negative probe must omit secondary key: {neg}"
        );

        entry.selective_logic = SelectiveLogic::AndAll;
        assert_eq!(
            required_secondary_keys_for_probe(&entry),
            vec!["nsfw too".to_string(), "extra tag".to_string()]
        );
        let pos_all =
            build_global_sweep_probe_with_secondary("汐月", "我的色色整理 (5)", &entry, true);
        assert!(
            pos_all.contains("nsfw too") && pos_all.contains("extra tag"),
            "AndAll positive probe must include all secondary keys: {pos_all}"
        );
    }

    #[test]
    fn multi_turn_aggregate_strictly_separates_live_answered_from_fallback_turns() {
        let live_turn = MultiTurnTurnReport {
            turn_index: 1,
            turn_id: "t1".to_string(),
            user_input: "u1".to_string(),
            history_messages_in: 0,
            plan_total_ms: 10,
            brief_tokens: 100,
            effective_token_ceiling: 6000,
            reconstructor_prompt_tokens: 200,
            reconstructor_completion_tokens: 50,
            turn_contracts_pinned: 1,
            included_unit_ids: vec!["BookA#1#u00:core".to_string()],
            dropped_unit_ids: vec![],
            expected_book_prefixes: vec!["BookA".to_string()],
            expected_books_hit: vec!["BookA".to_string()],
            expected_books_missed: vec![],
            forbidden_book_prefixes: vec!["BookBad".to_string()],
            forbidden_books_leaked: vec![],
            scene_brief: "brief".to_string(),
            writer_prompt_estimated_tokens: 500,
            writer_prompt_api_tokens: 480,
            writer_completion_api_tokens: 120,
            writer_latency_ms: 300,
            total_turn_tokens: 850,
            used_fallback_reply: false,
            answer: Some("live reply".to_string()),
            answer_score: Some(FactScore {
                facts_hit: vec!["f1".to_string()],
                facts_missed: vec!["f2".to_string()],
                facts_negated: vec!["f2".to_string()],
                forbidden_leaks_found: vec![],
            }),
            context_score: FactScore {
                facts_hit: vec!["f1".to_string(), "f2".to_string()],
                facts_missed: vec![],
                facts_negated: vec![],
                forbidden_leaks_found: vec![],
            },
            diagnostics: vec![],
            error: None,
        };
        let fallback_turn = MultiTurnTurnReport {
            turn_index: 2,
            turn_id: "t2".to_string(),
            user_input: "u2".to_string(),
            history_messages_in: 2,
            plan_total_ms: 12,
            brief_tokens: 120,
            effective_token_ceiling: 6000,
            reconstructor_prompt_tokens: 210,
            reconstructor_completion_tokens: 40,
            turn_contracts_pinned: 1,
            included_unit_ids: vec!["BookB#1#u00:core".to_string()],
            dropped_unit_ids: vec![],
            expected_book_prefixes: vec!["BookB".to_string()],
            expected_books_hit: vec!["BookB".to_string()],
            expected_books_missed: vec![],
            forbidden_book_prefixes: vec!["BookBad".to_string()],
            forbidden_books_leaked: vec!["BookBad".to_string()],
            scene_brief: "brief2".to_string(),
            writer_prompt_estimated_tokens: 600,
            writer_prompt_api_tokens: 0,
            writer_completion_api_tokens: 0,
            writer_latency_ms: 50,
            total_turn_tokens: 850,
            used_fallback_reply: true,
            answer: None,
            answer_score: None,
            context_score: FactScore {
                facts_hit: vec!["f3".to_string(), "f4".to_string()],
                facts_missed: vec![],
                facts_negated: vec![],
                forbidden_leaks_found: vec!["leak_ctx".to_string()],
            },
            diagnostics: vec![],
            error: Some("HTTP 503".to_string()),
        };

        let session = MultiTurnSessionReport {
            session_id: "s1".to_string(),
            title: "Session 1".to_string(),
            total_turns: 2,
            live_answered_turns: 1,
            fallback_turns: 1,
            live_answer_facts_hit: 1,
            live_answer_facts_total: 2,
            live_answer_facts_negated: 1,
            live_answer_leaks_total: 0,
            context_expected_books_hit: 2,
            context_expected_books_total: 2,
            context_forbidden_books_leaked: 1,
            context_facts_hit: 4,
            context_facts_total: 4,
            context_leaks_total: 1,
            total_turn_tokens: 1700,
            turns: vec![live_turn, fallback_turn],
        };

        let agg = MultiTurnAggregateSummary::from_sessions(&[session]);
        assert_eq!(agg.total_turns, 2);
        assert_eq!(agg.live_answered_turns, 1);
        assert_eq!(agg.fallback_turns, 1);
        // Fallback turn's context_score MUST NOT inflate live_answer_facts or live_answer_leaks.
        assert_eq!(agg.live_answer_facts_hit, 1);
        assert_eq!(agg.live_answer_facts_total, 2);
        assert_eq!(agg.live_answer_facts_negated, 1);
        assert_eq!(agg.live_answer_leaks_total, 0);
        // Pure retrieval metrics count across all turns.
        assert_eq!(agg.context_expected_books_hit, 2);
        assert_eq!(agg.context_expected_books_total, 2);
        assert_eq!(agg.context_forbidden_books_leaked, 1);
        assert_eq!(agg.total_turn_tokens, 1700);
    }

    #[test]
    fn semantics_audit_passes_all_native_semantic_budget_and_cache_checks() {
        // `run_semantics_audit` aggregates 23 async checks in one debug-mode state machine whose
        // unoptimized stack frame exceeds Rust's default 2 MiB test thread stack.
        let report = thread::Builder::new()
            .name("semantics-audit-test".to_string())
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build current-thread tokio runtime")
                    .block_on(Box::pin(run_semantics_audit(false, None)))
            })
            .expect("spawn semantics-audit test thread")
            .join()
            .expect("semantics-audit test thread panicked")
            .expect("self-contained semantics audit must succeed");
        assert_eq!(report.total_count, 23);
        let ids: Vec<&str> = report.checks.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "selective_secondary_key_gate",
                "regex_key_activation",
                "dynamic_ejs_quickjs_door_open",
                "tiny_100_token_budget_cap",
                "same_ms_cache_invalidation",
                "long_history_joint_budget_no_starvation",
                "functional_blue_light_naming_and_scope_parity",
                "native_probability_zero_and_constant_delay_parity",
                "unit_auto_embedding_and_tail_recall",
                "stepped_post_filter_expansion_32_distractors",
                "unified_local_embedding_model_config",
                "adaptive_agent_multihop_rp_chain",
                "adaptive_zero_call_and_zero_hit_rescue",
                "non_blocking_background_vector_sync",
                "agent_kv_prefix_cache_and_budget_cap",
                "format_agnostic_dependency_and_short_reaction_gate",
                "chat_path_context_compiler_multihop_parity",
                "compile_time_alias_and_semantic_closure_parity",
                "length_free_zero_hit_knowledge_gap_gate",
                "v12_polarity_negation_obsolete_and_conditional_gate",
                "v12_mega_entry_15_unit_isolation_and_unit_to_unit_precision",
                "v12_shared_global_character_switch_multi_scope_cache",
                "v13_runtime_condition_evaluator_and_comma_free_contrast",
            ]
        );
        assert!(
            report.all_passed,
            "all 23 semantics audit checks must pass: {:?}",
            report.checks
        );
        assert_eq!(report.passed_count, 23);
    }

    #[tokio::test]
    async fn writer_judge_verdict_parsing_and_mock_judge_regression() {
        // 1. Direct JSON parsing.
        let raw_ok = r#"{"rule_accurately_applied":true,"contradicted_or_negated":false,"applied_facts":["2d6 + 意志 >= 9","红月狂化"],"missed_or_wrong_facts":[],"reason":"All rules faithfully applied."}"#;
        let parsed = parse_writer_judge_verdict(raw_ok).expect("valid raw JSON parses");
        assert!(parsed.rule_accurately_applied);
        assert!(!parsed.contradicted_or_negated);
        assert_eq!(parsed.applied_facts.len(), 2);

        // 2. Markdown-fenced JSON parsing.
        let fenced = "Here is the verdict:\n```json\n{\"rule_accurately_applied\":true,\"contradicted_or_negated\":false,\"applied_facts\":[\"2d6 + 意志 >= 9\"],\"missed_or_wrong_facts\":[],\"reason\":\"accurate\"}\n```";
        let parsed_fenced =
            parse_writer_judge_verdict(fenced).expect("markdown-fenced JSON parses");
        assert!(parsed_fenced.rule_accurately_applied);
        assert!(!parsed_fenced.contradicted_or_negated);

        // 3. Fail-closed normalization when contradicted_or_negated == true even if judge emitted rule_accurately_applied == true.
        let self_contradicting = r#"{"rule_accurately_applied":true,"contradicted_or_negated":true,"applied_facts":[],"missed_or_wrong_facts":["2d6 + 意志 >= 9"],"reason":"negated rule"}"#;
        let normalized = parse_writer_judge_verdict(self_contradicting)
            .expect("self-contradicting verdict parses and normalizes fail-closed");
        assert!(normalized.contradicted_or_negated);
        assert!(
            !normalized.rule_accurately_applied,
            "contradicted_or_negated=true must fail closed to rule_accurately_applied=false"
        );

        // 3b. Fail-closed normalization when missed_or_wrong_facts is non-empty even if
        //     contradicted_or_negated == false and rule_accurately_applied == true.
        let missed_facts_contradiction = r#"{"rule_accurately_applied":true,"contradicted_or_negated":false,"applied_facts":[],"missed_or_wrong_facts":["关键规则遗漏"],"reason":"ok"}"#;
        let normalized_missed = parse_writer_judge_verdict(missed_facts_contradiction)
            .expect("missed_or_wrong_facts contradiction parses and normalizes fail-closed");
        assert!(!normalized_missed.contradicted_or_negated);
        assert_eq!(
            normalized_missed.missed_or_wrong_facts,
            vec!["关键规则遗漏".to_string()]
        );
        assert!(
            !normalized_missed.rule_accurately_applied,
            "non-empty missed_or_wrong_facts must fail closed to rule_accurately_applied=false"
        );

        // 3c. Whitespace-only missed_or_wrong_facts items are stripped before fail-closed check.
        let blank_missed_only = r#"{"rule_accurately_applied":true,"contradicted_or_negated":false,"applied_facts":["2d6 + 意志 >= 9"],"missed_or_wrong_facts":["   ","\t\n"],"reason":"ok"}"#;
        let normalized_blank = parse_writer_judge_verdict(blank_missed_only)
            .expect("whitespace-only missed_or_wrong_facts normalizes cleanly");
        assert!(normalized_blank.missed_or_wrong_facts.is_empty());
        assert!(normalized_blank.rule_accurately_applied);

        // 4. Malformed JSON / missing required booleans must error.
        assert!(parse_writer_judge_verdict("not json at all").is_err());
        assert!(parse_writer_judge_verdict(r#"{"reason":"missing bools"}"#).is_err());

        // 5. Mock LLM-as-Judge end-to-end regression covering accurate reply, semantic inversions,
        //    and malformed judge output fail-closed handling.
        struct ScriptedJudgeLlm {
            seen_requests: StdMutex<Vec<CompilerLlmRequest>>,
            reply_fn: Box<dyn Fn(&CompilerLlmRequest) -> String + Send + Sync>,
        }

        #[async_trait]
        impl WorldCompilerLlmClient for ScriptedJudgeLlm {
            async fn complete(
                &self,
                req: CompilerLlmRequest,
            ) -> Result<CompilerLlmResponse, ApplicationError> {
                let text = (self.reply_fn)(&req);
                self.seen_requests
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(req);
                Ok(CompilerLlmResponse {
                    text,
                    prompt_tokens: 120,
                    completion_tokens: 40,
                })
            }
        }

        let judge = ScriptedJudgeLlm {
            seen_requests: StdMutex::new(Vec::new()),
            reply_fn: Box::new(|req| {
                if req.user_prompt.contains("MALFORMED_TRIGGER") {
                    "```json\n{broken json".to_string()
                } else if req.user_prompt.contains("错误的公式是 2d6 + 意志 >= 9")
                    || req.user_prompt.contains("2d6 + 意志 >= 9 判定失败")
                {
                    "```json\n{\"rule_accurately_applied\":false,\"contradicted_or_negated\":true,\"applied_facts\":[],\"missed_or_wrong_facts\":[\"2d6 + 意志 >= 9\"],\"reason\":\"Writer negated or inverted the true dice rule.\"}\n```".to_string()
                } else {
                    "{\"rule_accurately_applied\":true,\"contradicted_or_negated\":false,\"applied_facts\":[\"2d6 + 意志 >= 9\",\"红月狂化\"],\"missed_or_wrong_facts\":[],\"reason\":\"Accurately applied.\"}"
                        .to_string()
                }
            }),
        };

        let expected = &["2d6 + 意志 >= 9", "红月狂化"];

        let good = evaluate_writer_execution_with_judge(
            &judge,
            "S1 4-Hop",
            "把血滴在银匕首凹槽上",
            expected,
            "月蚀仪式唤醒赤月血脉，立即掷 2d6 + 意志 >= 9，失败将陷入红月狂化 2 回合。",
        )
        .await;
        assert!(good.rule_accurately_applied && !good.contradicted_or_negated);

        let inv1 = evaluate_writer_execution_with_judge(
            &judge,
            "S1 4-Hop",
            "把血滴在银匕首凹槽上",
            expected,
            "错误的公式是 2d6 + 意志 >= 9。正确阈值是 12。",
        )
        .await;
        assert!(!inv1.rule_accurately_applied && inv1.contradicted_or_negated);

        let inv2 = evaluate_writer_execution_with_judge(
            &judge,
            "S1 4-Hop",
            "把血滴在银匕首凹槽上",
            expected,
            "2d6 + 意志 >= 9 判定失败。",
        )
        .await;
        assert!(!inv2.rule_accurately_applied && inv2.contradicted_or_negated);

        let bad_json = evaluate_writer_execution_with_judge(
            &judge,
            "S1 4-Hop",
            "把血滴在银匕首凹槽上",
            expected,
            "MALFORMED_TRIGGER",
        )
        .await;
        assert!(
            !bad_json.rule_accurately_applied && bad_json.reason.contains("judge_parse_error"),
            "malformed judge JSON must fail closed, got: {bad_json:?}"
        );

        let seen = judge
            .seen_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert_eq!(seen.len(), 4);
        for req in seen.iter() {
            assert_eq!(req.temperature, 0.0, "judge must run at temperature=0.0");
            assert!(req.json_mode, "judge must request json_mode=true");
            assert!(
                req.system_prompt.contains("contradicted_or_negated"),
                "judge prompt must specify contradiction/negation semantics"
            );
        }
    }

    #[tokio::test]
    async fn remote_openai_embedding_bridge_preserves_order_l2_normalizes_and_redacts_secret() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock embedding server");
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept client");
            let mut buf = [0u8; 4096];
            let read = stream.read(&mut buf).await.expect("read request");
            let req_text = String::from_utf8_lossy(&buf[..read]).to_string();
            // Return embeddings intentionally out of index order and unnormalized to verify
            // index restoration + L2 unit normalization.
            let body = r#"{"object":"list","data":[{"object":"embedding","index":1,"embedding":[0.0,5.0]},{"object":"embedding","index":0,"embedding":[3.0,4.0]}],"model":"Qwen3-Embedding-8B"}"#;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .expect("write mock response");
            req_text
        });

        let fake_secret = "sk-eval-test-secret-do-not-leak";
        let bridge = RemoteOpenAiLocalEmbeddingBridge::new(
            base_url,
            "Qwen3-Embedding-8B".to_string(),
            fake_secret.to_string(),
        )
        .expect("loopback http remote embedding bridge constructs cleanly");
        let debug_str = format!("{bridge:?}");
        assert!(
            !debug_str.contains(fake_secret) && debug_str.contains("[REDACTED]"),
            "Debug impl must redact API key: {debug_str}"
        );

        let vectors = LocalEmbeddingRepository::embed(
            &bridge,
            LocalEmbeddingRequest {
                model: LocalEmbeddingModel::Qwen3Embedding06B,
                texts: vec!["first text".to_string(), "second text".to_string()],
                is_query: false,
            },
        )
        .await
        .expect("remote bridge embed succeeds");

        let raw_http_req = server.await.expect("mock server joins");
        assert!(raw_http_req.contains("POST /v1/embeddings HTTP/1.1"));
        assert!(
            raw_http_req
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {fake_secret}")),
            "Authorization Bearer header must be forwarded"
        );
        assert!(raw_http_req.contains("Qwen3-Embedding-8B"));

        assert_eq!(vectors.len(), 2);
        assert!((vectors[0][0] - 0.6).abs() < 1e-5 && (vectors[0][1] - 0.8).abs() < 1e-5);
        assert!((vectors[1][0] - 0.0).abs() < 1e-5 && (vectors[1][1] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn cli_remote_embed_flags_require_env_api_key_and_set_embedding_mode_label() {
        let missing_env = CliArgs::parse_from_with_env(
            [
                "--multihop-live",
                "--remote-embed-url",
                "https://newapi.example.com/v1",
                "--remote-embed-model",
                "Qwen3-Embedding-8B",
            ],
            |_| None,
        )
        .expect_err("must fail fast when TT_EVAL_REMOTE_EMBED_API_KEY is missing");
        assert!(
            missing_env.contains(REMOTE_EMBED_API_KEY_ENV),
            "error must name env var {REMOTE_EMBED_API_KEY_ENV}: {missing_env}"
        );

        let half_cfg = CliArgs::parse_from_with_env(
            [
                "--multihop-live",
                "--remote-embed-url",
                "https://newapi.example.com/v1",
            ],
            |_| Some("sk-dummy".to_string()),
        )
        .expect_err("must fail fast when --remote-embed-model is omitted");
        assert!(half_cfg.contains("--remote-embed-model"));

        let ok = CliArgs::parse_from_with_env(
            [
                "--multihop-live",
                "--dry-run",
                "--no-llm-plan",
                "--remote-embed-url",
                "https://newapi.example.com/v1/",
                "--remote-embed-model",
                "Qwen3-Embedding-8B",
            ],
            |name| (name == REMOTE_EMBED_API_KEY_ENV).then(|| "sk-dummy".to_string()),
        )
        .expect("valid remote embed flags + env var parse");
        let cfg = ok
            .remote_embed_config()
            .expect("remote embed config present");
        assert_eq!(cfg.base_url, "https://newapi.example.com/v1");
        assert_eq!(cfg.model, "Qwen3-Embedding-8B");
        assert_eq!(
            eval_embedding_mode_label(true, Some(&cfg)),
            "remote_openai_embedder(Qwen3-Embedding-8B)"
        );
        // CliArgs Debug must never hold or print the secret key.
        assert!(!format!("{ok:?}").contains("sk-dummy"));
    }

    #[test]
    fn remote_embed_url_validation_and_redaction_enforces_https_and_strips_secrets() {
        // 1. Valid URLs: HTTPS remote + explicit loopback HTTP hosts (localhost, 127.0.0.0/8, ::1).
        for (raw, expected) in [
            (
                "https://newapi.example.com/v1",
                "https://newapi.example.com/v1",
            ),
            (
                "https://newapi.example.com/v1/",
                "https://newapi.example.com/v1",
            ),
            ("http://localhost:8080/v1", "http://localhost:8080/v1"),
            ("http://LOCALHOST:8080/v1/", "http://localhost:8080/v1"),
            ("http://127.0.0.1:8080/v1", "http://127.0.0.1:8080/v1"),
            ("http://127.0.0.2:8080/v1", "http://127.0.0.2:8080/v1"),
            ("http://[::1]:8080/v1", "http://[::1]:8080/v1"),
        ] {
            let normalized = validate_remote_embed_base_url(raw)
                .unwrap_or_else(|e| panic!("expected valid URL '{raw}', got err: {e}"));
            assert_eq!(normalized, expected);

            let parsed_cli = CliArgs::parse_from_with_env(
                [
                    "--multihop-live",
                    "--remote-embed-url",
                    raw,
                    "--remote-embed-model",
                    "Qwen3-Embedding-8B",
                ],
                |name| (name == REMOTE_EMBED_API_KEY_ENV).then(|| "opaque-test-key".to_string()),
            )
            .unwrap_or_else(|e| panic!("CLI should accept '{raw}', got err: {e}"));
            assert_eq!(parsed_cli.remote_embed_url.as_deref(), Some(expected));

            let bridge = RemoteOpenAiLocalEmbeddingBridge::new(
                raw.to_string(),
                "Qwen3-Embedding-8B".to_string(),
                "opaque-test-key".to_string(),
            )
            .unwrap_or_else(|e| panic!("bridge should accept '{raw}', got err: {e}"));
            assert_eq!(bridge.base_url, expected);
        }

        // 2. Rejected URLs: non-loopback HTTP, userinfo, query parameters, fragments, bad schemes.
        let rejected_cases = [
            (
                "http://api.example.com/v1",
                "non-loopback --remote-embed-url must use https://",
            ),
            (
                "http://192.168.1.10:8080/v1",
                "non-loopback --remote-embed-url must use https://",
            ),
            (
                "http://0.0.0.0:8080/v1",
                "non-loopback --remote-embed-url must use https://",
            ),
            (
                "http://localhost.evil.com/v1",
                "non-loopback --remote-embed-url must use https://",
            ),
            (
                "https://user:secret@example.com/v1",
                "userinfo credentials are forbidden in --remote-embed-url",
            ),
            (
                "https://user@example.com/v1",
                "userinfo credentials are forbidden in --remote-embed-url",
            ),
            (
                "https://:secret@example.com/v1",
                "userinfo credentials are forbidden in --remote-embed-url",
            ),
            (
                "https://example.com/v1?key=123",
                "query parameters and fragments are forbidden in --remote-embed-url",
            ),
            (
                "https://example.com/v1#frag",
                "query parameters and fragments are forbidden in --remote-embed-url",
            ),
            ("ftp://localhost/v1", "--remote-embed-url must use https://"),
        ];
        for (bad_url, expected_substr) in rejected_cases {
            let err = validate_remote_embed_base_url(bad_url)
                .expect_err(&format!("must reject '{bad_url}'"));
            assert!(
                err.contains(expected_substr),
                "unexpected error for '{bad_url}': {err}"
            );

            let cli_err = CliArgs::parse_from_with_env(
                [
                    "--multihop-live",
                    "--remote-embed-url",
                    bad_url,
                    "--remote-embed-model",
                    "Qwen3-Embedding-8B",
                ],
                |name| (name == REMOTE_EMBED_API_KEY_ENV).then(|| "opaque-test-key".to_string()),
            )
            .expect_err(&format!("CLI must reject '{bad_url}'"));
            assert!(
                cli_err.contains(expected_substr),
                "unexpected CLI error for '{bad_url}': {cli_err}"
            );

            let bridge_err = RemoteOpenAiLocalEmbeddingBridge::new(
                bad_url.to_string(),
                "Qwen3-Embedding-8B".to_string(),
                "opaque-test-key".to_string(),
            )
            .expect_err(&format!("bridge::new must reject '{bad_url}'"));
            assert!(
                bridge_err.contains(expected_substr),
                "unexpected bridge error for '{bad_url}': {bridge_err}"
            );
        }

        // 3. `sanitize_url_for_log` and `Debug` never leak credentials, queries, or fragments.
        assert_eq!(
            sanitize_url_for_log(
                "https://alice:topsecret@example.com:8443/v1/embeddings?api_key=k999#frag"
            ),
            "https://example.com:8443/v1/embeddings"
        );
        assert_eq!(
            sanitize_url_for_log("http://alice:pw@[::1]:8080/v1?token=t123#sec"),
            "http://[::1]:8080/v1"
        );
        assert_eq!(sanitize_url_for_log("not-a-valid-url"), "[invalid-url]");
        assert_eq!(
            sanitize_url_for_log("mailto:secret@example.com"),
            "[invalid-url]"
        );

        let dirty_cfg = RemoteOpenAiEmbedConfig {
            base_url: "https://alice:topsecret@example.com/v1?api_key=k999#frag".to_string(),
            model: "Qwen3-Embedding-8B".to_string(),
        };
        let dirty_cfg_debug = format!("{dirty_cfg:?}");
        for leaked in ["alice", "topsecret", "api_key", "k999", "frag"] {
            assert!(
                !dirty_cfg_debug.contains(leaked),
                "RemoteOpenAiEmbedConfig Debug leaked '{leaked}': {dirty_cfg_debug}"
            );
        }
        assert!(dirty_cfg_debug.contains("https://example.com/v1"));

        let dirty_bridge = RemoteOpenAiLocalEmbeddingBridge {
            repo: HttpEmbeddingRepository::new(Arc::new(HttpClientPool::new(
                "TauriTavern-WorldCompilerEval-Test/1.0",
            ))),
            base_url: "https://alice:topsecret@example.com/v1?api_key=k999#frag".to_string(),
            model: "Qwen3-Embedding-8B".to_string(),
            api_key: "opaque-embed-secret-777".to_string(),
        };
        let dirty_bridge_debug = format!("{dirty_bridge:?}");
        for leaked in [
            "alice",
            "topsecret",
            "api_key=k999",
            "k999",
            "frag",
            "opaque-embed-secret-777",
        ] {
            assert!(
                !dirty_bridge_debug.contains(leaked),
                "RemoteOpenAiLocalEmbeddingBridge Debug leaked '{leaked}': {dirty_bridge_debug}"
            );
        }
        assert!(dirty_bridge_debug.contains("https://example.com/v1"));
        assert!(dirty_bridge_debug.contains("[REDACTED]"));

        // 4. Error scrubbing redacts raw API keys AND generic Bearer / sk- / api_key= / token= / userinfo patterns.
        let raw_err = concat!(
            "HTTP 401 POST https://bob:pw99@embed.example.com/v1?api_key=ak_123&token=tk_456 ",
            "Bearer jwt_secret_888 sk-proj.abc123/xyz=99 opaque-embed-secret-777\n",
            "second line body with sk-line2secret"
        );
        let scrubbed = scrub_remote_embed_error(raw_err, "opaque-embed-secret-777");
        for leaked in [
            "bob",
            "pw99",
            "ak_123",
            "tk_456",
            "jwt_secret_888",
            "sk-proj",
            "abc123",
            "xyz=99",
            "opaque-embed-secret-777",
            "sk-line2secret",
        ] {
            assert!(
                !scrubbed.contains(leaked),
                "scrub_remote_embed_error leaked '{leaked}' in: {scrubbed}"
            );
        }
        assert!(scrubbed.contains("https://[REDACTED]@embed.example.com/v1"));
        assert!(scrubbed.contains("Bearer [REDACTED]"));
        assert!(
            !scrubbed.contains("[REDACTED]]"),
            "must not leave stray double closing bracket: {scrubbed}"
        );

        let domain_scrubbed = dirty_bridge
            .scrub_secret_from_error(&DomainError::InternalError(raw_err.to_string()))
            .to_string();
        for leaked in [
            "alice",
            "topsecret",
            "k999",
            "bob",
            "pw99",
            "jwt_secret_888",
            "opaque-embed-secret-777",
        ] {
            assert!(
                !domain_scrubbed.contains(leaked),
                "bridge error scrubbing leaked '{leaked}' in: {domain_scrubbed}"
            );
        }
        assert!(domain_scrubbed.contains("https://example.com/v1"));
    }

    #[test]
    fn live_mode_judge_aggregate_uses_fixed_denominator_and_tracks_writer_and_judge_errors() {
        let make_metric = |judge_acc: Option<bool>,
                           judge_contra: Option<bool>,
                           judge_reason: Option<&str>,
                           error: Option<&str>| {
            LiveScenarioModeMetrics {
                mode: "CompilerLlm (Adaptive 3-Step)".to_string(),
                context_facts_hit: 2,
                context_facts_total: 2,
                context_hit_labels: Vec::new(),
                context_missed_labels: Vec::new(),
                context_forbidden_leaks: Vec::new(),
                context_forbidden_leaks_count: 0,
                context_precision_ok: true,
                writer_facts_hit: error.is_none().then_some(2),
                writer_facts_total: 2,
                writer_hit_labels: Vec::new(),
                writer_missed_labels: Vec::new(),
                writer_forbidden_leaks: Vec::new(),
                judge_rule_accurate: judge_acc,
                judge_contradicted: judge_contra,
                judge_reason: judge_reason.map(str::to_string),
                unit_vector_hits_count: 0,
                agent_steps_used: 1,
                agent_tool_calls: 1,
                agent_units_discovered: 1,
                agent_skipped_sufficient: false,
                agent_skip_reason: None,
                agent_zero_hit_rescue: false,
                agent_budget_capped: false,
                conditional_edges_evaluated: 0,
                conditional_edges_satisfied: 0,
                conditional_edges_unsatisfied: 0,
                conditional_edges_unknown: 0,
                brief_tokens: 100,
                agent_prompt_tokens: 100,
                agent_completion_tokens: 20,
                agent_total_tokens: 120,
                writer_prompt_estimated_tokens: 200,
                writer_prompt_tokens: 200,
                writer_completion_tokens: 100,
                writer_total_tokens: 300,
                total_billed_tokens: 420,
                plan_latency_ms: 50,
                local_stage_ms: 10,
                llm_stage_ms: 40,
                writer_latency_ms: 100,
                total_latency_ms: 150,
                writer_reply_preview: None,
                error: error.map(str::to_string),
            }
        };

        // 9 planned scenarios: 7 pass + 1 writer error + 1 judge error (NEVER 7/7!).
        let mut metrics = Vec::with_capacity(9);
        for _ in 0..7 {
            metrics.push(make_metric(Some(true), Some(false), Some("ok"), None));
        }
        metrics.push(make_metric(None, None, None, Some("timeout")));
        metrics.push(make_metric(None, None, None, None));

        let refs: Vec<&LiveScenarioModeMetrics> = metrics.iter().collect();
        let agg = summarize_live_mode_judges(&refs, false);
        assert_eq!(agg.passed, 7);
        assert_eq!(agg.planned_total, 9);
        assert_eq!(agg.writer_errors, 1);
        assert_eq!(agg.judge_errors, 1);
        assert_eq!(agg.semantic_failures, 0);
        assert_eq!(
            agg.passed + agg.writer_errors + agg.judge_errors + agg.semantic_failures,
            agg.planned_total
        );

        // Verify individual cell rendering for pass, writer error, judge error, and dry-run.
        assert_eq!(format_judge_verdict_cell(&metrics[0], false), "PASS");
        assert_eq!(format_judge_verdict_cell(&metrics[7], false), "WRT_ERR");
        assert_eq!(format_judge_verdict_cell(&metrics[8], false), "JDG_ERR");
        assert_eq!(format_judge_verdict_cell(&metrics[8], true), "-");

        // Verify breakdown formatting explicitly surfaces writer_err / judge_err / sem_fail.
        let summary = MultiHopJudgeSummary {
            legacy: agg.clone(),
            compiler_local: LiveModeJudgeAggregate {
                passed: 9,
                planned_total: 9,
                writer_errors: 0,
                judge_errors: 0,
                semantic_failures: 0,
            },
            compiler_llm_agent: agg.clone(),
        };
        let breakdown = format_multihop_judge_breakdown(&summary)
            .expect("breakdown must be printed whenever errors exist");
        assert!(
            breakdown.contains("7/9 (writer_err=1, judge_err=1, sem_fail=0)"),
            "unexpected breakdown: {breakdown}"
        );

        // Verify fail-closed judge error reasons and semantic failures map cleanly to their buckets.
        let sem_fail = make_metric(Some(false), Some(false), Some("missed rule"), None);
        let neg_fail = make_metric(Some(true), Some(true), Some("inverted formula"), None);
        let judge_parse_err = make_metric(
            Some(false),
            Some(false),
            Some("judge_parse_error (fail-closed): malformed"),
            None,
        );
        let mixed = [&sem_fail, &neg_fail, &judge_parse_err];
        let mixed_agg = summarize_live_mode_judges(&mixed, false);
        assert_eq!(mixed_agg.planned_total, 3);
        assert_eq!(mixed_agg.passed, 0);
        assert_eq!(mixed_agg.writer_errors, 0);
        assert_eq!(mixed_agg.judge_errors, 1);
        assert_eq!(mixed_agg.semantic_failures, 2);
        assert_eq!(format_judge_verdict_cell(&sem_fail, false), "FAIL");
        assert_eq!(format_judge_verdict_cell(&neg_fail, false), "FAIL(NEG)");
        assert_eq!(
            format_judge_verdict_cell(&judge_parse_err, false),
            "JDG_ERR"
        );

        // Dry-run reports all-zero aggregate without fabricating failures.
        assert_eq!(
            summarize_live_mode_judges(&refs, true),
            LiveModeJudgeAggregate::default()
        );
    }

    #[test]
    fn s7_novel_alias_zero_hit_matrix_fixture_and_fair_chat_path_dry_run_parity() {
        let s7 = build_novel_alias_and_zero_hit_matrix_fixture();
        assert!(
            !s7.entries
                .iter()
                .any(|e| e.content.contains('【') || e.content.contains('】')),
            "S7 fixture must contain zero 【】 delimiters"
        );
        assert!(
            s7.entries[0]
                .content
                .contains("使用滴血银匕切开掌心，会在深夜唤醒月蚀之仪，具体后果见仪式条文。")
        );
        assert!(!s7.entries[0].content.contains("月蚀仪式"));
        assert_eq!(s7.short_action_user_input, "能反击吗？");
        assert_eq!(
            s7.atmospheric_reaction_user_input,
            "我轻轻点了点头然后安静地坐在椅子上。"
        );

        let cli = CliArgs::parse_from(["--multihop-live", "--dry-run", "--no-llm-plan"])
            .expect("parse dry-run multihop-live");
        let report = thread::Builder::new()
            .name("s7-dry-run-test".to_string())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build current-thread tokio runtime")
                    .block_on(Box::pin(run_multihop_live(
                        &cli,
                        "offline-dry-run",
                        None,
                        None,
                    )))
            })
            .expect("spawn s7 dry-run test thread")
            .join()
            .expect("s7 dry-run test thread panicked")
            .expect("fair 3-way chat-path multihop-live dry-run succeeds");
        assert!(report.all_modes_via_context_compiler_service);
        assert_eq!(report.embedding_mode, "simulated_keyword_embedder");
        assert_eq!(report.scenarios.len(), 17);
        let scenario_ids: Vec<&str> = report.scenarios.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            scenario_ids,
            vec![
                "s1_4hop_causal_chain",
                "s2_simple_routine_turn",
                "s3_zero_keyword_blind_rescue",
                "s4_functional_blue_light_playbook",
                "s5_multiturn_frost_key",
                "s6_bracketless_chat_path_multihop",
                "s7_novel_alias_4hop_chain",
                "s7_short_action_gameplay_query",
                "s7_long_atmospheric_reaction",
                "S8a_NegatedTrigger",
                "S8b_ObsoleteRule",
                "S9a_MegaEntrySilverDaggerIsolation",
                "S9b_MegaEntryCrimsonSwordPrecision",
                "S10a_FullMoonUnsatisfied",
                "S10b_FullMoonSatisfied",
                "S10c_DistantGlanceNotTriggered",
                "S10d_CommaFreeContrastRecall",
            ]
        );
        assert!(report.warm_unit_vectors_expected > 0);
        assert_eq!(
            report.warm_unit_vectors_synced,
            report.warm_unit_vectors_expected
        );
        assert!(
            report
                .s7_novel_alias_and_zero_hit_matrix
                .bracketless_verified
        );
        assert!(
            report
                .s7_novel_alias_and_zero_hit_matrix
                .novel_alias_verified
        );
        assert!(
            report
                .s7_novel_alias_and_zero_hit_matrix
                .long_atmospheric_zero_wasted_calls
        );
        // Verify all 13 scenarios produce ZERO forbidden leaks on CompilerLocal & CompilerLlm,
        // and all 4 new V12 adversarial scenarios (S8a, S8b, S9a, S9b) achieve 100% context
        // precision on both CompilerLocal and CompilerLlm!
        for sc in &report.scenarios {
            assert_eq!(
                sc.compiler_local.context_forbidden_leaks_count, 0,
                "scenario {} CompilerLocal leaked forbidden markers: {:?}",
                sc.id, sc.compiler_local.context_forbidden_leaks
            );
            assert_eq!(
                sc.compiler_llm_agent.context_forbidden_leaks_count, 0,
                "scenario {} CompilerLlm leaked forbidden markers: {:?}",
                sc.id, sc.compiler_llm_agent.context_forbidden_leaks
            );
        }
        assert!(
            report
                .v12_adversarial_scenarios
                .s8a_negated_trigger_zero_leaks_local
        );
        assert!(
            report
                .v12_adversarial_scenarios
                .s8a_negated_trigger_zero_leaks_agent
        );
        assert!(
            report
                .v12_adversarial_scenarios
                .s8b_obsolete_rule_zero_leaks_local
        );
        assert!(
            report
                .v12_adversarial_scenarios
                .s8b_obsolete_rule_zero_leaks_agent
        );
        assert!(
            report
                .v12_adversarial_scenarios
                .s9a_mega_isolation_zero_leaks_local
        );
        assert!(
            report
                .v12_adversarial_scenarios
                .s9a_mega_isolation_zero_leaks_agent
        );
        assert!(
            report
                .v12_adversarial_scenarios
                .s9b_mega_precision_exact_local
        );
        assert!(
            report
                .v12_adversarial_scenarios
                .s9b_mega_precision_exact_agent
        );
        assert!(
            report
                .v13_conditional_scenarios
                .s10a_full_moon_unsatisfied_zero_leaks_local
        );
        assert!(
            report
                .v13_conditional_scenarios
                .s10a_full_moon_unsatisfied_zero_leaks_agent
        );
        assert!(
            report
                .v13_conditional_scenarios
                .s10c_distant_glance_zero_leaks_local
        );
        assert!(
            report
                .v13_conditional_scenarios
                .s10c_distant_glance_zero_leaks_agent
        );
        assert!(
            report
                .v13_conditional_scenarios
                .s10d_comma_free_contrast_full_chain_local
        );
        assert!(
            report
                .v13_conditional_scenarios
                .s10d_comma_free_contrast_full_chain_agent
        );
        // Verify telemetry parser also extracts V13 conditional evaluation & bg_llm_compile fields cleanly.
        let v13_summary = vec![
            "world_compiler: mode=CompilerLlm llm=true brief_tokens=220 agent_steps=1 agent_tools=0 agent_discovered=3 agent_skipped_sufficient=false agent_zero_hit_rescue=false agent_budget_capped=false agent_prompt_tok=180 agent_completion_tok=45 llm_ms=12 offline_llm_compile=true cond_eval=2 cond_sat=1 cond_unsat=1 cond_unk=0 bg_vec_sync=[] bg_llm_compile=[book_a,book_b]".to_string(),
        ];
        let v13_tel = parse_world_compiler_diag_telemetry(&v13_summary);
        assert!(v13_tel.compiler_line_found);
        assert_eq!(v13_tel.conditional_edges_evaluated, 2);
        assert_eq!(v13_tel.conditional_edges_satisfied, 1);
        assert_eq!(v13_tel.conditional_edges_unsatisfied, 1);
        assert_eq!(v13_tel.conditional_edges_unknown, 0);
        assert_eq!(
            v13_tel.bg_llm_compile_books,
            vec!["book_a".to_string(), "book_b".to_string()]
        );
        // Verify telemetry parser does not misclassify `agent_timeout_ms=12000` on the summary line
        // as a timeout skip reason.
        let sample_summary = vec![
            "world_compiler: mode=CompilerLlm llm=false brief_tokens=103 agent_timeout_ms=12000 agent_max_total_tokens=12000 agent_steps=0 agent_tools=0 agent_discovered=0 agent_skipped_sufficient=false agent_zero_hit_rescue=false agent_budget_capped=false agent_prompt_tok=0 agent_completion_tok=0 llm_ms=0 bg_vec_sync=[]".to_string(),
        ];
        let parsed_tel = parse_world_compiler_diag_telemetry(&sample_summary);
        assert!(parsed_tel.compiler_line_found);
        assert_eq!(parsed_tel.agent_skip_reason, None);
        assert_eq!(report.simple_turn_agent.agent_skip_reason, None);
        // In --dry-run, judge fields stay cleanly None across every scenario & mode,
        // and the aggregate judge_summary stays zeroed.
        assert_eq!(report.judge_summary, MultiHopJudgeSummary::default());
        for sc in &report.scenarios {
            for mode in [&sc.legacy, &sc.compiler_local, &sc.compiler_llm_agent] {
                assert!(mode.judge_rule_accurate.is_none());
                assert!(mode.judge_contradicted.is_none());
                assert!(mode.judge_reason.is_none());
                assert!(mode.error.is_none());
            }
        }
    }

    #[tokio::test]
    async fn check_17_background_sync_completeness_rejects_partial_micro_batch_failure() {
        // Pure completeness predicate checks (4/8 partial batch failure, in-flight, stale/mismatch, exact 8/8).
        let expected: HashSet<i64> = (1..=8).collect();
        let batch1_only: HashSet<i64> = (1..=4).collect();
        let mismatched_8: HashSet<i64> = [1, 2, 3, 4, 5, 6, 7, 99].into_iter().collect();

        assert!(
            !evaluate_background_sync_completeness(&expected, &batch1_only, false),
            "4/8 synced with batch 2 failed (in_flight=false) must strictly fail"
        );
        assert!(
            !evaluate_background_sync_completeness(&expected, &batch1_only, true),
            "4/8 synced while still in_flight must fail"
        );
        assert!(
            !evaluate_background_sync_completeness(&expected, &expected, true),
            "8/8 hashes while task is still in_flight must fail"
        );
        assert!(
            !evaluate_background_sync_completeness(&expected, &mismatched_8, false),
            "8 hashes with mismatched hash set must fail"
        );
        assert!(
            !evaluate_background_sync_completeness(&HashSet::new(), &HashSet::new(), false),
            "empty expected hash set must never pass vacuously"
        );
        assert!(evaluate_background_sync_completeness(
            &expected, &expected, false
        ));

        // End-to-end partial micro-batch failure regression test against real WorldCompilerService:
        // batch 1 (4 units) succeeds and persists 4 hashes; batch 2 fails and exits background task.
        struct FailSecondDocBatchEmbedder {
            doc_batches_seen: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl LocalEmbeddingRepository for FailSecondDocBatchEmbedder {
            async fn embed(
                &self,
                request: LocalEmbeddingRequest,
            ) -> Result<Vec<Vec<f32>>, DomainError> {
                if !request.is_query {
                    let batch_no = self.doc_batches_seen.fetch_add(1, Ordering::SeqCst) + 1;
                    if batch_no >= 2 {
                        return Err(DomainError::InternalError(
                            "simulated micro-batch 2 failure".to_string(),
                        ));
                    }
                }
                SemanticFeatureLocalEmbeddingRepo.embed(request).await
            }
        }

        let fixture = build_multihop_chain_fixture_with_book_and_hop1_ref(
            "audit_c17_partial_batch_fail",
            "唤醒月蚀仪式",
        );
        let doc_batches_seen = Arc::new(AtomicUsize::new(0));
        let partial_embed: Arc<dyn LocalEmbeddingRepository> =
            Arc::new(FailSecondDocBatchEmbedder {
                doc_batches_seen: Arc::clone(&doc_batches_seen),
            });
        let stack =
            build_semantics_audit_harness_with_options(false, None, Some(partial_embed), None)
                .expect("harness must build");

        stack
            .world_info_repo
            .replace_book_entries(
                &fixture.book_name,
                fixture.entries.clone(),
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed entries");
        stack
            .world_compiler_service
            .compile_books(
                std::slice::from_ref(&fixture.book_name),
                &CompileBooksOptions {
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("compile books");

        let expected_hashes = compute_expected_book_unit_vector_hashes(
            stack.world_info_repo.as_ref(),
            stack.world_compiler_repo.as_ref(),
            &fixture.book_name,
        )
        .await
        .expect("compute expected hashes");
        assert_eq!(
            expected_hashes.len(),
            8,
            "8-entry multihop fixture must produce 8 expected indexable unit hashes"
        );

        let _ = stack
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, fixture.book_name.clone())],
                    user_input: fixture.multihop_user_input.clone(),
                    auto_vector_index_enabled: true,
                    sync_unit_vectors_inline: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("plan_world_context triggers background sync");

        let deadline = Instant::now() + Duration::from_secs(5);
        while stack
            .world_compiler_service
            .has_in_flight_unit_vector_syncs()
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !stack
                .world_compiler_service
                .has_in_flight_unit_vector_syncs(),
            "background sync task must exit after batch 2 failure"
        );

        let unit_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::default())
            .scope(&unit_vector_collection_id(&fixture.book_name));
        let actual_hashes: HashSet<i64> = stack
            .wi_vector_repo
            .list_hashes(&unit_scope)
            .await
            .expect("list persisted hashes")
            .into_iter()
            .collect();
        assert_eq!(
            actual_hashes.len(),
            4,
            "batch 1 (4 units) persisted while batch 2 failed (doc_batches_seen={})",
            doc_batches_seen.load(Ordering::SeqCst)
        );
        assert!(
            !evaluate_background_sync_completeness(&expected_hashes, &actual_hashes, false),
            "Check 17 completeness predicate must strictly reject partial 4/8 micro-batch sync"
        );
    }

    #[test]
    fn multihop_fixture_helper_supports_bracketless_and_custom_hop1_refs() {
        let canonical = build_multihop_rp_chain_fixture();
        assert!(canonical.entries[0].content.contains("唤醒【月蚀仪式】"));

        let bracketless = fixtures::build_multihop_chain_fixture_with_hop1_ref("唤醒月蚀仪式");
        assert!(bracketless.entries[0].content.contains("唤醒月蚀仪式"));
        assert!(
            !bracketless
                .entries
                .iter()
                .any(|e| e.content.contains('【') || e.content.contains('】')),
            "bracketless fixture must contain zero 【】 delimiters"
        );
        assert_eq!(
            eval_embedding_mode_label(false, None),
            "simulated_keyword_embedder"
        );
        assert_eq!(
            eval_embedding_mode_label(true, None),
            "real_candle_local_embedder"
        );
        let remote_cfg = RemoteOpenAiEmbedConfig {
            base_url: "https://newapi.example.com/v1".to_string(),
            model: "Qwen3-Embedding-8B".to_string(),
        };
        assert_eq!(
            eval_embedding_mode_label(false, Some(&remote_cfg)),
            "remote_openai_embedder(Qwen3-Embedding-8B)"
        );
    }

    #[test]
    fn cli_parses_multihop_live_and_real_local_embeddings_flags() {
        let mh = CliArgs::parse_from(["--multihop-live", "--model", "deepseek-flash"])
            .expect("multihop-live parses");
        assert!(mh.multihop_live);
        assert!(mh.is_multihop_live_only());
        assert!(!mh.is_semantics_audit_only());
        assert!(mh.needs_live_llm());
        assert!(mh.needs_isolated_db());
        assert!(!mh.real_local_embeddings);

        let mh_dry = CliArgs::parse_from([
            "--multihop-live",
            "--dry-run",
            "--no-llm-plan",
            "--real-local-embeddings",
        ])
        .expect("multihop-live dry-run parses");
        assert!(mh_dry.multihop_live);
        assert!(mh_dry.real_local_embeddings);
        assert!(!mh_dry.needs_live_llm());
        assert!(!mh_dry.needs_isolated_db());
    }

    #[test]
    fn semantic_feature_local_embedder_separates_models_and_preserves_cosine_ordering() {
        let dot = |a: &[f32], b: &[f32]| -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() };

        let q_qwen = SemanticFeatureLocalEmbeddingRepo::embed_text(
            LocalEmbeddingModel::Qwen3Embedding06B,
            "翡翠星门校准密钥",
        );
        let q_harrier = SemanticFeatureLocalEmbeddingRepo::embed_text(
            LocalEmbeddingModel::HarrierOss270M,
            "翡翠星门校准密钥",
        );
        assert_ne!(
            q_qwen.len(),
            q_harrier.len(),
            "Qwen vs Harrier must use distinct dimensions"
        );

        let distractor = SemanticFeatureLocalEmbeddingRepo::embed_text(
            LocalEmbeddingModel::Qwen3Embedding06B,
            "翡翠星门校准密钥 翡翠星门校准密钥 干扰档案编号#1",
        );
        let rank33 = SemanticFeatureLocalEmbeddingRepo::embed_text(
            LocalEmbeddingModel::Qwen3Embedding06B,
            "翠玉门扉调谐凭证：星港北岸观测台底层保存着一组石质调谐凭证。",
        );
        let unrelated = SemanticFeatureLocalEmbeddingRepo::embed_text(
            LocalEmbeddingModel::Qwen3Embedding06B,
            "白霜草生长于北境雪原，煎煮后可用于缓解普通风寒发热。",
        );

        let sim_dist = dot(&q_qwen, &distractor);
        let sim_rank33 = dot(&q_qwen, &rank33);
        let sim_unrel = dot(&q_qwen, &unrelated);
        assert!(
            sim_dist > sim_rank33 && sim_rank33 >= 0.65 && sim_unrel < 0.20,
            "expected sim_dist({sim_dist}) > sim_rank33({sim_rank33}) >= 0.65 and sim_unrel({sim_unrel}) < 0.20"
        );
    }

    #[tokio::test]
    async fn real_single_case_evaluates_constant_dynamic_ejs_with_isolated_readonly_session_and_rollback()
     {
        let harness = build_semantics_audit_harness(false, None).expect("build isolated harness");
        let prompt_template_service = build_isolated_prompt_template_service(
            harness._temp_dir.path(),
            harness.world_info_repo.clone(),
        )
        .expect("build isolated PromptTemplateService");
        let shared_backend = || SharedCompilerBackend {
            world_compiler_repo: &harness.world_compiler_repo,
            world_compiler_service: &harness.world_compiler_service,
            prompt_template_service: &prompt_template_service,
        };

        let book = "白银之城_ejs_regression";
        let mut constant_uid22 = make_audit_entry(
            book,
            22,
            "常驻动态状态栏",
            &[],
            "<% if (getvar('fabricated_flag')) { %>FABRICATED_BRANCH_FORBIDDEN<% } else { %>白银之城常驻状态：雾都钟声已响（UID22_DYNAMIC_EJS_OK）<% } %>",
        );
        constant_uid22.constant = true;
        let entries = vec![constant_uid22];
        harness
            .world_info_repo
            .replace_book_entries(book, entries.clone(), WorldBookReplaceMode::Upsert)
            .await
            .expect("seed isolated book");

        let case = EvalCase {
            id: "real_ejs_uid22_regression",
            title: "Real-DB constant dynamic EJS UID22 evaluation",
            suite: "real_db",
            description: "Verifies real-mode run_single_case evaluates constant dynamic EJS without fabricating vars or leaking raw source.",
            books: vec![(WorldBookScope::Character, book.to_string(), entries)],
            character_name: "白银守夜人".to_string(),
            character_persona: "白银之城的守夜人档案。".to_string(),
            chat_history: Vec::new(),
            user_input: "我抬头望向雾都钟楼。".to_string(),
            required_facts: vec!["UID22_DYNAMIC_EJS_OK"],
            forbidden_leaks: vec!["FABRICATED_BRANCH_FORBIDDEN"],
            needs_verbatim_detail: false,
        };

        // 1. Real-DB single-case path evaluates constant UID22 via isolated read-only QuickJS
        //    TemplateSession without fabricating variables or leaking raw `<% ... %>` source.
        let cli_real =
            CliArgs::parse_from(["--real-db", "--dry-run", "--no-llm-plan"]).expect("cli real");
        let report_real = run_single_case(
            &case,
            DEFAULT_EVAL_USER_NAME,
            &cli_real,
            None,
            Some(shared_backend()),
            None,
        )
        .await
        .expect("real-mode run_single_case succeeds");
        assert!(
            report_real
                .plan_a
                .scene_brief
                .contains("UID22_DYNAMIC_EJS_OK"),
            "real-mode run_single_case must evaluate constant dynamic EJS UID22:\n{}",
            report_real.plan_a.scene_brief
        );
        assert!(
            !report_real
                .plan_a
                .scene_brief
                .contains("FABRICATED_BRANCH_FORBIDDEN")
                && !report_real.plan_a.scene_brief.contains("<%"),
            "real-mode scene_brief must not fabricate vars or leak raw source:\n{}",
            report_real.plan_a.scene_brief
        );

        // 2. Non-real synthetic path (`None`) preserves existing no-evaluator behavior.
        let cli_synth = CliArgs::parse_from(["--dry-run", "--no-llm-plan"]).expect("cli synth");
        let report_synth =
            run_single_case(&case, DEFAULT_EVAL_USER_NAME, &cli_synth, None, None, None)
                .await
                .expect("non-real run_single_case succeeds");
        assert!(
            !report_synth
                .plan_a
                .scene_brief
                .contains("UID22_DYNAMIC_EJS_OK")
                && !report_synth.plan_a.scene_brief.contains("<%"),
            "non-real mode must keep no-evaluator guard:\n{}",
            report_synth.plan_a.scene_brief
        );

        // 3. `supports_dynamic_ejs() == false` blocks dynamic EJS without leaking `<%`.
        let disabled_session = prompt_template_service
            .begin_session_with_headers(
                TemplateSessionInit {
                    evaluate_ejs: false,
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    active_world_books: vec![book.to_string()],
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("begin disabled session");
        let disabled_eval = TemplateSessionRuntimeEvaluator::new(&disabled_session);
        assert!(!disabled_eval.supports_dynamic_ejs());
        let planned_disabled = harness
            .world_compiler_service
            .plan_world_context_with_evaluator(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                    user_input: case.user_input.clone(),
                    token_budget: 4000,
                    use_llm_reconstructor: false,
                    ..Default::default()
                },
                None,
                Some(&disabled_eval),
            )
            .await
            .expect("disabled evaluator plan succeeds");
        assert!(
            !planned_disabled.brief.text.contains("UID22_DYNAMIC_EJS_OK")
                && !planned_disabled.brief.text.contains("<%"),
            "supports_dynamic_ejs() == false must block dynamic EJS:\n{}",
            planned_disabled.brief.text
        );

        // 4. Transactional checkpoint rollback across transaction rollback, empty output, and
        //    per-entry runtime errors, plus fail-fast propagation on a broken-EJS case.
        let tx_session = begin_eval_readonly_template_session(
            prompt_template_service.as_ref(),
            &[book.to_string()],
            &case,
            DEFAULT_EVAL_USER_NAME,
        )
        .await
        .expect("begin readonly tx session");
        assert_eq!(tx_session.mode(), TemplateEvalMode::ReadOnlyPreview);
        let tx_eval = TemplateSessionRuntimeEvaluator::new(&tx_session);
        assert!(tx_eval.supports_dynamic_ejs());

        let probe_entry = make_audit_entry(
            book,
            90,
            "probe",
            &[],
            "<% const v = getvar('tx_probe'); %>VAL=<%= v ?? 'NONE' %>",
        );
        let tx_cp = tx_eval.begin_transaction();
        let mutate_entry = make_audit_entry(
            book,
            91,
            "mutate",
            &[],
            "<% setvar('tx_probe', 'DIRTY'); %>MUTATED",
        );
        assert_eq!(
            tx_eval.evaluate_entry(&mutate_entry).await.unwrap().trim(),
            "MUTATED"
        );
        assert_eq!(
            tx_eval.evaluate_entry(&probe_entry).await.unwrap().trim(),
            "VAL=DIRTY"
        );
        tx_eval.rollback_transaction(tx_cp);
        assert_eq!(
            tx_eval.evaluate_entry(&probe_entry).await.unwrap().trim(),
            "VAL=NONE"
        );

        let empty_side_effect = make_audit_entry(
            book,
            92,
            "empty_side_effect",
            &[],
            "<% setvar('tx_probe', 'EMPTY_LEAK'); %>   ",
        );
        assert!(
            tx_eval
                .evaluate_entry(&empty_side_effect)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            tx_eval.evaluate_entry(&probe_entry).await.unwrap().trim(),
            "VAL=NONE"
        );

        let err_side_effect = make_audit_entry(
            book,
            93,
            "err_side_effect",
            &[],
            "<% setvar('tx_probe', 'ERR_LEAK'); throw new Error('broken_ejs'); %>",
        );
        assert!(tx_eval.evaluate_entry(&err_side_effect).await.is_err());
        assert_eq!(
            tx_eval.evaluate_entry(&probe_entry).await.unwrap().trim(),
            "VAL=NONE"
        );

        let broken_book = "白银之城_ejs_broken_fail_fast";
        let mut broken_uid23 = make_audit_entry(
            broken_book,
            23,
            "损坏动态条目",
            &[],
            "<% throw new Error('broken_ejs'); %>RAW_UNEVALUATED_LEAK",
        );
        broken_uid23.constant = true;
        let broken_entries = vec![broken_uid23];
        harness
            .world_info_repo
            .replace_book_entries(
                broken_book,
                broken_entries.clone(),
                WorldBookReplaceMode::Upsert,
            )
            .await
            .expect("seed broken book");
        let broken_case = EvalCase {
            id: "real_ejs_uid23_fail_fast",
            books: vec![(
                WorldBookScope::Character,
                broken_book.to_string(),
                broken_entries,
            )],
            ..case
        };
        let err = run_single_case(
            &broken_case,
            DEFAULT_EVAL_USER_NAME,
            &cli_real,
            None,
            Some(shared_backend()),
            None,
        )
        .await
        .expect_err("broken dynamic EJS must propagate error fail-fast");
        assert!(
            err.contains("broken_ejs"),
            "expected broken_ejs error propagation, got: {err}"
        );
    }

    #[tokio::test]
    async fn source_fts_recalls_compressed_middle_fact_and_blocks_cross_book_disabled_dynamic_stale()
     {
        struct SourceFtsSelectAgent {
            target_unit_id: String,
            saw_target_candidate: std::sync::atomic::AtomicBool,
        }

        #[async_trait]
        impl WorldCompilerLlmClient for SourceFtsSelectAgent {
            async fn complete(
                &self,
                request: CompilerLlmRequest,
            ) -> Result<CompilerLlmResponse, ApplicationError> {
                if request.user_prompt.contains(&self.target_unit_id)
                    && request.user_prompt.contains("赤岩矿谷")
                {
                    self.saw_target_candidate.store(true, Ordering::SeqCst);
                }
                let id = &self.target_unit_id;
                Ok(CompilerLlmResponse {
                    text: format!(
                        r#"{{"action":"finish","related_sources":["{id}"],"selected_world_facts":["{id}"],"need_verbatim_spans":["{id}"]}}"#
                    ),
                    prompt_tokens: 240,
                    completion_tokens: 45,
                })
            }
        }

        let harness = build_semantics_audit_harness(false, None).expect("isolated harness");
        let (book, other_book) = ("synthetic_source_fts_book", "synthetic_source_fts_other");
        let long_content = format!(
            "## 基础档案\n苍穹铸造师，隶属北境商会的巡检队。\n## 人物履历\n{}\n当年在赤岩矿谷遭遇墨影困局时，她以星火爆竹震散画壁（SRC_RARE_ANSWER_7741），并带走玄霜秘钥，生日定在霜降初九。\n{}\n## 服装\n工作制服的袖口缝有仓库标志。{}（UNRELATED_SIBLING_9928）",
            "北境工坊例行巡检与石料账目记录。".repeat(35),
            "南岸商队常规物资核验与车马登记。".repeat(20),
            "南港仓库盐铁盘点与船坞检修排期登记。".repeat(6),
        );
        let e101 = make_audit_entry(book, 101, "苍穹铸造师档案", &["苍穹铸造师"], &long_content);
        let e102 = make_audit_entry(book, 102, "待禁用条目", &["待禁用条目"], "玄霜秘钥禁用前。");
        let e103 = make_audit_entry(
            book,
            103,
            "动态条件条目",
            &["动态条件条目"],
            "<% if (getvar('gate')) { %>玄霜秘钥动态密文<% } %>",
        );
        let e104 = make_audit_entry(book, 104, "待改写条目", &["待改写条目"], "玄霜秘钥旧版。");
        let other = make_audit_entry(other_book, 201, "他书档案", &["他书档案"], "玄霜秘钥跨书。");

        harness
            .world_info_repo
            .replace_book_entries(
                book,
                vec![e101.clone(), e102.clone(), e103.clone(), e104],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .unwrap();
        harness
            .world_info_repo
            .replace_book_entries(other_book, vec![other], WorldBookReplaceMode::Upsert)
            .await
            .unwrap();
        harness
            .world_compiler_service
            .compile_books(
                &[book.to_string(), other_book.to_string()],
                &CompileBooksOptions {
                    force_recompile: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        let units_101 = harness
            .world_compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 101)])
            .await
            .unwrap();
        assert!(
            units_101.len() >= 2,
            "entry 101 must split into sibling units"
        );
        let target = units_101
            .into_iter()
            .find(|u| e101.content[u.byte_start..u.byte_end].contains("SRC_RARE_ANSWER_7741"))
            .expect("target unit covers raw-source answer");
        assert!(
            !target.compact_text.contains("赤岩矿谷")
                && !target.compact_text.contains("SRC_RARE_ANSWER_7741")
                && !target.compact_text.contains("玄霜秘钥")
        );

        // 1. Multi-clue query without entry key reaches Agent candidate and surfaces raw fact only.
        let agent = SourceFtsSelectAgent {
            target_unit_id: target.unit_id.clone(),
            saw_target_candidate: std::sync::atomic::AtomicBool::new(false),
        };
        let planned = harness
            .world_compiler_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                    user_input:
                        "那位在赤岩矿谷用星火爆竹破开墨影困局、约定霜降初九的人靠什么脱困？"
                            .to_string(),
                    token_budget: 6000,
                    use_llm_reconstructor: true,
                    adaptive_retrieval_agent_enabled: true,
                    agent_max_steps: 2,
                    ..Default::default()
                },
                Some(&agent),
            )
            .await
            .unwrap();
        assert!(agent.saw_target_candidate.load(Ordering::SeqCst));
        assert!(planned.brief.text.contains("SRC_RARE_ANSWER_7741"));
        assert!(!planned.brief.text.contains("UNRELATED_SIBLING_9928"));

        // 2. Direct storage search_source_units_fts blocks cross-book, disabled, dynamic, and stale
        //    sha256 without persisting the in-memory raw window or altering unit id/span.
        let mut e102_disabled = e102;
        e102_disabled.disabled = true;
        let e104_stale = make_audit_entry(
            book,
            104,
            "待改写条目",
            &["待改写条目"],
            "玄霜秘钥改写后哈希失效。",
        );
        harness
            .world_info_repo
            .replace_book_entries(
                book,
                vec![e101, e102_disabled, e103, e104_stale],
                WorldBookReplaceMode::Upsert,
            )
            .await
            .unwrap();

        let hits = harness
            .world_compiler_repo
            .search_source_units_fts(&["玄霜秘钥".to_string()], &[book.to_string()], 10)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].unit.unit_id, target.unit_id);
        assert!(hits[0].rank > 0.0 && hits[0].rank <= 1.0);
        assert_eq!(
            (hits[0].unit.byte_start, hits[0].unit.byte_end),
            (target.byte_start, target.byte_end)
        );
        assert!(hits[0].unit.compact_text.contains("玄霜秘钥"));
        let persisted = harness
            .world_compiler_repo
            .get_compiled_unit(&target.unit_id)
            .await
            .unwrap()
            .expect("persisted target unit");
        assert_eq!(persisted.compact_text, target.compact_text);
    }

    #[tokio::test]
    async fn eval_remote_embedding_route_matches_production_profile_and_reuses_query_cache() {
        struct CountingMockRemoteEmbed {
            query_calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl RemoteEmbeddingRepository for CountingMockRemoteEmbed {
            async fn embed(
                &self,
                request: RemoteEmbeddingRequest,
            ) -> Result<RemoteEmbeddingBatch, DomainError> {
                if request.is_query {
                    self.query_calls.fetch_add(1, Ordering::AcqRel);
                }
                Ok(RemoteEmbeddingBatch {
                    embeddings: request
                        .texts
                        .iter()
                        .map(|_| vec![1.0_f32, 0.0, 0.0, 0.0])
                        .collect(),
                    reported_model: Some("Qwen3-Embedding-8B".to_string()),
                })
            }

            async fn list_models(
                &self,
                _: RemoteEmbeddingCatalog,
            ) -> Result<Vec<serde_json::Value>, DomainError> {
                Ok(Vec::new())
            }
        }

        let query_calls = Arc::new(AtomicUsize::new(0));
        let api = WorldCompilerApi {
            base_url: "https://embed.example.invalid/v1".to_string(),
            model: "deepseek-flash".to_string(),
            secret_id: "eval-mock-secret".to_string(),
            embedding_model: Some("Qwen3-Embedding-8B".to_string()),
        };
        let route = EvalRemoteEmbeddingRoute::from_mock(
            Arc::new(CountingMockRemoteEmbed {
                query_calls: Arc::clone(&query_calls),
            }),
            api,
            "remote_openai:Qwen3-Embedding-8B@https://embed.example.invalid/v1",
        )
        .expect("build mock remote route");

        let harness =
            build_semantics_audit_harness_with_route(false, None, Some(route), None, None)
                .expect("build harness with remote route");
        let active_ctx = harness
            .world_compiler_service
            .active_embedding_context(LocalEmbeddingModel::default());
        assert_eq!(
            active_ctx.source,
            tt_application::services::embedding_service::VectorSource::OpenAi
        );
        assert_eq!(
            active_ctx.profile,
            "world-compiler:openai\nmodel=Qwen3-Embedding-8B\nendpoint=https://embed.example.invalid/v1"
        );

        let book = "RemoteRouteParityBook";
        let entry = make_audit_entry(
            book,
            1,
            "星环祭坛",
            &["星环祭坛"],
            "星环祭坛上刻着古老的潮汐铭文，能感应夜间微弱星光。",
        );
        harness
            .world_info_repo
            .replace_book_entries(book, vec![entry], WorldBookReplaceMode::Upsert)
            .await
            .unwrap();
        harness
            .world_compiler_service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    sync_unit_vectors: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        let unit_scope = active_ctx.scope(&unit_vector_collection_id(book));
        let hashes = harness
            .wi_vector_repo
            .list_hashes(&unit_scope)
            .await
            .unwrap();
        assert!(
            !hashes.is_empty(),
            "remote route must index unit vectors under the production world-compiler:openai profile"
        );

        // Repeat the same online query twice: second turn must hit QueryEmbeddingCache (1 query embed total).
        for _ in 0..2 {
            let _ = harness
                .world_compiler_service
                .plan_world_context(
                    &PlannedWorldContextRequest {
                        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                        user_input: "我去观察刻着潮汐铭文的古老祭台".to_string(),
                        token_budget: 2000,
                        use_llm_reconstructor: false,
                        sync_unit_vectors_inline: false,
                        ..Default::default()
                    },
                    None,
                )
                .await
                .unwrap();
        }
        assert_eq!(
            query_calls.load(Ordering::Acquire),
            1,
            "remote route harness must reuse QueryEmbeddingCache across identical queries"
        );
    }

    #[tokio::test]
    async fn copy_vector_db_snapshot_readonly_preserves_legacy_name_and_reads_v2_vectors() {
        let tmp = tempfile::tempdir().unwrap();
        let live = tmp.path().join("live");
        let snap = tmp.path().join("snap");
        fs::create_dir_all(&live).unwrap();
        fs::create_dir_all(&snap).unwrap();

        // 1. Empty live dir -> Ok(None)
        assert!(
            copy_vector_db_snapshot_readonly(&live, &snap)
                .unwrap()
                .is_none()
        );

        // 2. Legacy `vectors.redb` preserves its filename and sets migration flag.
        fs::write(live.join("vectors.redb"), b"legacy-v0").unwrap();
        let info = copy_vector_db_snapshot_readonly(&live, &snap)
            .unwrap()
            .expect("legacy snapshot");
        assert_eq!(info.source_file_name, "vectors.redb");
        assert!(info.needs_legacy_worldinfo_migration);
        assert_eq!(info.dest_path, snap.join("vectors.redb"));

        // 3. `worldinfo-v1.redb` takes precedence over `vectors.redb` and also flags migration.
        fs::write(live.join("worldinfo-v1.redb"), b"wi-v1-bytes").unwrap();
        let info = copy_vector_db_snapshot_readonly(&live, &snap)
            .unwrap()
            .expect("v1 snapshot");
        assert_eq!(info.source_file_name, "worldinfo-v1.redb");
        assert!(info.needs_legacy_worldinfo_migration);
        assert_eq!(info.dest_path, snap.join("worldinfo-v1.redb"));

        // 4. Real `vectors-v2.redb` takes highest precedence, does NOT flag legacy migration,
        //    and its vectors remain queryable in the isolated snapshot under `"worldinfo"`.
        let scope = tt_ports::repositories::vector_repository::VectorScope {
            collection_id: "wi_units:SnapshotBook".to_string(),
            source: "openai".to_string(),
            profile: "world-compiler:openai\nmodel=Qwen3-Embedding-8B\nendpoint=https://embed.example.invalid/v1".to_string(),
        };
        {
            let live_store = Arc::new(RedbVectorStore::with_cache_size(
                live.join("vectors-v2.redb"),
                1024 * 1024,
            ));
            let live_repo = live_store.namespaced("worldinfo");
            live_repo
                .upsert(
                    &scope,
                    vec![tt_ports::repositories::vector_repository::VectorRecord {
                        metadata: tt_ports::repositories::vector_repository::VectorMetadata {
                            hash: 4242,
                            text: "SnapshotBook#1#u00:core".to_string(),
                            index: 0,
                        },
                        embedding: vec![1.0, 0.0, 0.0, 0.0],
                    }],
                )
                .await
                .unwrap();
        }
        let info = copy_vector_db_snapshot_readonly(&live, &snap)
            .unwrap()
            .expect("v2 snapshot");
        assert_eq!(info.source_file_name, "vectors-v2.redb");
        assert!(!info.needs_legacy_worldinfo_migration);
        assert_eq!(info.dest_path, snap.join("vectors-v2.redb"));

        let (iso_store, migrated) = prepare_isolated_vector_store(&snap, Some(&info))
            .await
            .expect("open isolated v2 vector store");
        assert_eq!(migrated, 0);
        let hashes = iso_store
            .namespaced("worldinfo")
            .list_hashes(&scope)
            .await
            .unwrap();
        assert_eq!(hashes, vec![4242]);
    }

    #[tokio::test]
    async fn eval_remote_embed_route_normalizes_root_and_embeddings_urls_identically_for_http_and_profile()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Bare origin (`https://example.com`), `/v1`, and `/v1/embeddings` MUST all normalize
        //    to `https://example.com/v1` BEFORE bridge creation so profile and HTTP path agree.
        for raw_url in [
            "https://example.com",
            "https://example.com/v1",
            "https://example.com/v1/",
            "https://example.com/v1/embeddings",
        ] {
            let cfg = RemoteOpenAiEmbedConfig {
                base_url: raw_url.to_string(),
                model: "Qwen3-Embedding-8B".to_string(),
            };
            let route = EvalRemoteEmbeddingRoute::from_embed_config_with_env(&cfg, |name| {
                (name == REMOTE_EMBED_API_KEY_ENV).then(|| "sk-test-norm".to_string())
            })
            .unwrap_or_else(|e| panic!("expected '{raw_url}' to construct route, got: {e}"));
            assert_eq!(
                route.api.base_url, "https://example.com/v1",
                "profile base_url mismatch for input '{raw_url}'"
            );
        }

        // 2. End-to-end loopback HTTP check: passing bare `http://127.0.0.1:<port>` (and
        //    `http://127.0.0.1:<port>/v1/embeddings`) MUST actually POST `/v1/embeddings` —
        //    never `/embeddings` or `/v1/embeddings/embeddings`.
        for suffix in ["", "/v1/embeddings"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = r#"{"data":[{"index":0,"embedding":[1.0,0.0]}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
                req
            });

            let raw_url = format!("http://127.0.0.1:{}{suffix}", addr.port());
            let cfg = RemoteOpenAiEmbedConfig {
                base_url: raw_url.clone(),
                model: "Qwen3-Embedding-8B".to_string(),
            };
            let route = EvalRemoteEmbeddingRoute::from_embed_config_with_env(&cfg, |name| {
                (name == REMOTE_EMBED_API_KEY_ENV).then(|| "sk-test-loopback".to_string())
            })
            .expect("construct loopback route");
            assert_eq!(
                route.api.base_url,
                format!("http://127.0.0.1:{}/v1", addr.port())
            );
            let batch = route
                .remote_repo
                .embed(RemoteEmbeddingRequest {
                    protocol: RemoteEmbeddingProtocol::OpenAi {
                        provider: "World Compiler".to_string(),
                        user_configured_endpoint: true,
                        base_url: route.api.base_url.clone(),
                        api_key: "eval-bridge-delegated".to_string(),
                        model: "Qwen3-Embedding-8B".to_string(),
                        omit_model: false,
                        headers: HashMap::new(),
                    },
                    texts: vec!["probe".to_string()],
                    is_query: true,
                })
                .await
                .expect("loopback remote embed succeeds");
            assert_eq!(batch.embeddings.len(), 1);
            let raw_req = server.await.unwrap();
            assert!(
                raw_req.starts_with("POST /v1/embeddings HTTP/1.1"),
                "expected POST /v1/embeddings for input '{raw_url}', got: {raw_req}"
            );
        }
    }
}
