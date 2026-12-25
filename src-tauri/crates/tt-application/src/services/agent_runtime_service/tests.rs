use serde_json::json;

use super::commit_ledger::RunCommitLedger;
use super::skill_scope::{resolve_run_skill_scope_refs, skill_scope_order_for_profile};
use crate::dto::agent_dto::{AgentSkillScopeRefsDto, AgentStartRunDto, AgentStartRunOptionsDto};
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use tt_domain::models::agent::plan::{AgentPlanMode, AgentPlanPolicy};
use tt_domain::models::agent::profile::{
    AGENT_PROFILE_KIND, AGENT_PROFILE_SCHEMA_VERSION, AgentContextPolicy, AgentDelegationPolicy,
    AgentModelBinding, AgentModelBindingMode, AgentPresetBinding, AgentPresetBindingMode,
    AgentPresetRef, AgentProfileId, AgentProfileInstructions, AgentProfileSourceTrace,
    AgentRunPolicy, AgentSkillPolicy, AgentToolPolicy, AgentWorkspacePolicy,
    ResolvedAgentOutputPolicy, ResolvedAgentProfile,
};
use tt_domain::models::agent::{
    AgentChatCommitMode, AgentChatRef, AgentRunPresentation, AgentRunSkillScopeRefs, ArtifactSpec,
    ArtifactTarget, WorkspacePath,
};
use tt_domain::models::skill::SkillScope;

#[test]
fn workspace_id_uses_stable_chat_id_not_character_chat_file_name() {
    let first = AgentChatRef::Character {
        character_id: "Seraphina".to_string(),
        file_name: "old-chat".to_string(),
    };
    let second = AgentChatRef::Character {
        character_id: "Seraphina".to_string(),
        file_name: "renamed-chat".to_string(),
    };

    let first_id = workspace_id_for_stable_chat_id(&first, "stable-chat").unwrap();
    let second_id = workspace_id_for_stable_chat_id(&second, "stable-chat").unwrap();

    assert_eq!(first_id, second_id);
}

#[test]
fn skill_scope_order_uses_profile_preset_then_profile_then_character() {
    let preset = AgentPresetRef {
        api_id: "openai".to_string(),
        name: "story".to_string(),
    };
    let profile = resolved_profile(AgentPresetBinding {
        mode: AgentPresetBindingMode::Ref,
        ref_: Some(preset.clone()),
        required: false,
        reasoning_effort: None,
    });
    let refs = AgentRunSkillScopeRefs {
        preset: None,
        character_id: Some("Seraphina".to_string()),
    };

    let scopes = skill_scope_order_for_profile(&profile, &refs).unwrap();

    assert_eq!(
        scopes,
        vec![
            SkillScope::Global,
            SkillScope::Preset {
                api_id: preset.api_id,
                name: preset.name,
            },
            SkillScope::Profile {
                profile_id: "writer".to_string(),
            },
            SkillScope::Character {
                character_id: "Seraphina".to_string(),
            },
        ]
    );
}

#[test]
fn resolve_run_skill_scope_refs_rejects_mismatched_character() {
    let profile = resolved_profile(AgentPresetBinding {
        mode: AgentPresetBindingMode::CurrentPromptSnapshot,
        ref_: None,
        required: false,
        reasoning_effort: None,
    });
    let dto = AgentStartRunDto {
        chat_ref: AgentChatRef::Character {
            character_id: "Seraphina".to_string(),
            file_name: "Seraphina.png".to_string(),
        },
        stable_chat_id: "stable-chat".to_string(),
        generation_type: "normal".to_string(),
        profile_id: None,
        persist_base_state_id: None,
        prompt_snapshot: None,
        frozen_run_input_snapshot: None,
        generation_intent: None,
        skill_scope_refs: AgentSkillScopeRefsDto {
            character_id: Some("Other".to_string()),
        },
        options: AgentStartRunOptionsDto::default(),
        evaluate_ejs: None,
    };

    let error = resolve_run_skill_scope_refs(&dto, &profile, &json!({})).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("agent.skill_scope_character_mismatch")
    );
}

#[test]
fn run_commit_ledger_preserves_commit_payloads() {
    let mut ledger = RunCommitLedger::default();
    let path = WorkspacePath::parse("output/main.md").unwrap();

    ledger.record(
        &path,
        AgentChatCommitMode::Replace,
        Some("msg_1".to_string()),
        1,
        false,
    );

    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger.explicit_count(), 0);
    assert!(!ledger.has_explicit_commit());
    assert_eq!(ledger.latest_message_id(), Some("msg_1"));
    assert_eq!(
        ledger.preserved_commits(),
        vec![json!({
            "path": "output/main.md",
            "mode": "replace",
            "messageId": "msg_1",
            "round": 1,
        })]
    );
}

fn resolved_profile(preset: AgentPresetBinding) -> ResolvedAgentProfile {
    ResolvedAgentProfile {
        schema_version: AGENT_PROFILE_SCHEMA_VERSION,
        kind: AGENT_PROFILE_KIND.to_string(),
        id: AgentProfileId::parse("writer").unwrap(),
        display_name: "Writer".to_string(),
        description: None,
        preset,
        model: AgentModelBinding {
            mode: AgentModelBindingMode::CurrentPromptSnapshot,
            connection_ref: None,
            model_id: None,
        },
        run: AgentRunPolicy {
            presentation: AgentRunPresentation::Background,
            stream: false,
            direct_runnable: true,
            model_retry: Default::default(),
        },
        context: AgentContextPolicy::default(),
        delegation: AgentDelegationPolicy::default(),
        instructions: AgentProfileInstructions::default(),
        tools: AgentToolPolicy {
            allow: Vec::new(),
            deny: Vec::new(),
            tool_descriptions: Default::default(),
            external_result_inline_char_limit: 50_000,
        },
        skills: AgentSkillPolicy {
            visible: vec!["*".to_string()],
            deny: Vec::new(),
        },
        workspace: AgentWorkspacePolicy {
            visible_roots: vec!["output".to_string()],
            writable_roots: vec!["output".to_string()],
        },
        plan: AgentPlanPolicy {
            mode: AgentPlanMode::None,
            beta: true,
            nodes: Vec::new(),
        },
        output: Some(ResolvedAgentOutputPolicy {
            artifacts: vec![ArtifactSpec {
                id: "main".to_string(),
                path: "output/main.md".to_string(),
                kind: "markdown".to_string(),
                target: ArtifactTarget::MessageBody,
                required: true,
                assembly_order: 0,
            }],
            message_body_artifact_id: "main".to_string(),
            message_body_path: "output/main.md".to_string(),
        }),
        source_trace: AgentProfileSourceTrace {
            profile_source: "test".to_string(),
        },
    }
}

mod p2_guidance_timeline_and_tool_catalog_tests {
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::{Arc, Mutex as StdMutex};

    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use serde_json::{Map, Value, json};
    use tokio::sync::{Notify, watch};
    use tokio_util::sync::CancellationToken;
    use tt_contracts::agent_profile_storage::AgentProfileStorageScan;
    use tt_contracts::extension_tools::{
        ExtensionTool, ExtensionToolCall, ExtensionToolDefinition, ExtensionToolReply,
    };
    use tt_domain::errors::DomainError;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::models::agent::profile::{
        AgentPresetBinding, AgentPresetBindingMode, AgentProfileDefinition, AgentProfileId,
    };
    use tt_domain::models::agent::session::{
        AgentSession, AgentSessionMessage, NewAgentSessionMessage,
    };
    use tt_domain::models::agent::{
        AgentChatRef, AgentChatRunTarget, AgentDelegationContinuation, AgentInvocation,
        AgentInvocationExitPolicy, AgentInvocationKind, AgentInvocationStatus,
        AgentModelContentPart, AgentModelRequest, AgentModelRole, AgentRun, AgentRunEvent,
        AgentRunEventLevel, AgentRunPresentation, AgentRunSkillScopeRefs, AgentRunStatus,
        AgentRunSummaryProjection, AgentRunTarget, AgentTaskRecord, AgentTaskStatus,
        ROOT_AGENT_INVOCATION_ID, WorkspaceManifest, WorkspacePath, WorkspacePersistentChangeSet,
    };
    use tt_domain::models::mcp::{
        McpEndpoint, McpProtocolVersionPreference, McpRegistrationId, McpRequestHeaders,
        McpServerRegistration,
    };
    use tt_domain::models::skill::{
        SkillExportResult, SkillFileRef, SkillImportInput, SkillImportPreview, SkillIndexEntry,
        SkillInstallRequest, SkillInstallResult, SkillMoveRequest, SkillReadRequest,
        SkillReadResult, SkillScope, SkillScopeFilter, SkillScopeRetargetRequest,
        SkillScopeRetargetResult, SkillWriteRequest,
    };
    use tt_domain::models::tool::{AgentToolScope, ToolChoice, ToolDescriptionOverride};
    use tt_ports::extension_tools::ExtensionTools;
    use tt_ports::mcp::{McpCallOutcome, McpDiscoveryResult, McpGateway};
    use tt_ports::repositories::agent_profile_repository::AgentProfileRepository;
    use tt_ports::repositories::agent_run_repository::{
        AgentRunEventReadQuery, AgentRunListQuery, AgentRunRepository, AgentRunStorageEntryStats,
        AgentRunStorageStats,
    };
    use tt_ports::repositories::agent_session_repository::{
        AgentSessionMessageReadQuery, AgentSessionRepository,
    };
    use tt_ports::repositories::mcp_server_repository::{McpRegistrationScan, McpServerRepository};
    use tt_ports::repositories::skill_repository::SkillRepository;
    use tt_ports::repositories::workspace_repository::WorkspaceRepository;
    use tt_ports::tool_images::{StoredToolImage, ToolImageNormalizer, ToolImageRejection};
    use tt_ports::workspace_fs::{
        WorkspaceAppendResult, WorkspaceDirectoryEntry, WorkspaceFs, WorkspaceMetadata,
        WorkspaceWriteGuard,
    };
    use tt_ports::workspace_shell::{WorkspaceShell, WorkspaceShellRequest, WorkspaceShellResult};

    use super::super::AgentRuntimeService;
    use super::super::guidance::{AgentGuidanceItem, AgentGuidanceMailbox};
    use super::super::scheduler::ActiveRunHandle;
    use super::super::timeline_projection::build_run_timeline_projection;
    use super::resolved_profile;
    use crate::dto::agent_dto::AgentSubmitGuidanceDto;
    use crate::errors::ApplicationError;
    use crate::services::agent_model_gateway::{
        AgentModelExchange, AgentModelGateway, AgentModelStreamDelta,
    };
    use crate::services::agent_profile_service::AgentProfileService;
    use crate::services::chat_state_service::ChatStateService;
    use crate::services::context_compiler_service::ContextCompilerService;
    use crate::services::embedding_service::EmbeddingService;
    use crate::services::llm_connection_service::LlmConnectionService;
    use crate::services::mcp_service::McpService;
    use crate::services::noop_deps_test_support::NoopDeps;
    use crate::services::prompt_template_service::PromptTemplateService;
    use crate::services::regex_service::RegexService;
    use crate::services::skill_service::SkillService;
    use crate::services::tokenization_service::TokenizationService;
    use crate::services::world_info_engine_service::WorldInfoEngineService;

    struct RuntimeStubDeps;

    #[async_trait]
    impl AgentSessionRepository for RuntimeStubDeps {
        async fn load_session_profile(
            &self,
        ) -> Result<Option<AgentProfileDefinition>, DomainError> {
            Ok(None)
        }
        async fn save_session_profile(
            &self,
            _: &AgentProfileDefinition,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn create_session(
            &self,
            _: &AgentSession,
            _: Option<&tt_ports::repositories::agent_session_repository::AgentSessionForkSource>,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load_session(&self, _: &str) -> Result<AgentSession, DomainError> {
            unimplemented!()
        }
        async fn list_sessions(&self) -> Result<Vec<AgentSession>, DomainError> {
            unimplemented!()
        }
        async fn rename_session(&self, _: &str, _: &str) -> Result<AgentSession, DomainError> {
            unimplemented!()
        }
        async fn delete_session(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn append_session_message(
            &self,
            _: &str,
            _: Option<u64>,
            _: NewAgentSessionMessage,
        ) -> Result<AgentSessionMessage, DomainError> {
            unimplemented!()
        }
        async fn read_session_messages(
            &self,
            _: &str,
            _: AgentSessionMessageReadQuery,
        ) -> Result<Vec<AgentSessionMessage>, DomainError> {
            unimplemented!()
        }
        async fn session_last_seq(&self, _: &str) -> Result<u64, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl WorkspaceRepository for RuntimeStubDeps {
        async fn validate_persistent_state(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn initialize_run(
            &self,
            _: &AgentRun,
            _: &WorkspaceManifest,
            _: &Value,
            _: &tt_domain::models::agent::profile::ResolvedAgentProfile,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn read_manifest(&self, _: &str) -> Result<WorkspaceManifest, DomainError> {
            unimplemented!()
        }
        async fn open_filesystem(&self, _: &str) -> Result<Arc<dyn WorkspaceFs>, DomainError> {
            unimplemented!()
        }
        async fn open_session_filesystem(
            &self,
            _: &str,
        ) -> Result<Arc<dyn WorkspaceFs>, DomainError> {
            unimplemented!()
        }
        async fn commit_persistent_changes(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<WorkspacePersistentChangeSet, DomainError> {
            unimplemented!()
        }
        async fn save_invocation(&self, _: &AgentInvocation) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load_invocation(&self, _: &str, _: &str) -> Result<AgentInvocation, DomainError> {
            unimplemented!()
        }
        async fn try_load_invocation(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<AgentInvocation>, DomainError> {
            unimplemented!()
        }
        async fn list_invocations(&self, _: &str) -> Result<Vec<AgentInvocation>, DomainError> {
            unimplemented!()
        }
        async fn save_task(&self, _: &AgentTaskRecord) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load_task(&self, _: &str, _: &str) -> Result<AgentTaskRecord, DomainError> {
            unimplemented!()
        }
        async fn list_tasks(&self, _: &str) -> Result<Vec<AgentTaskRecord>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SkillRepository for RuntimeStubDeps {
        async fn read_skill_bytes(
            &self,
            _: &SkillScope,
            _: &str,
            _: &WorkspacePath,
            _: usize,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
        async fn skill_metadata(
            &self,
            _: &SkillScope,
            _: &str,
            _: Option<&WorkspacePath>,
        ) -> Result<WorkspaceMetadata, DomainError> {
            unimplemented!()
        }
        async fn read_skill_dir(
            &self,
            _: &SkillScope,
            _: &str,
            _: Option<&WorkspacePath>,
            _: usize,
        ) -> Result<Vec<WorkspaceDirectoryEntry>, DomainError> {
            unimplemented!()
        }
        async fn list_skills(
            &self,
            _: SkillScopeFilter,
        ) -> Result<Vec<SkillIndexEntry>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_skill_files(
            &self,
            _: SkillScope,
            _: &str,
        ) -> Result<Vec<SkillFileRef>, DomainError> {
            unimplemented!()
        }
        async fn discover_imports(
            &self,
            _: SkillImportInput,
        ) -> Result<Vec<SkillImportInput>, DomainError> {
            unimplemented!()
        }
        async fn copy_import_directory(&self, _: &Path, _: &Path) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn discard_import_archive(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn preview_import(
            &self,
            _: SkillImportInput,
            _: SkillScope,
        ) -> Result<SkillImportPreview, DomainError> {
            unimplemented!()
        }
        async fn install_import(
            &self,
            _: SkillInstallRequest,
        ) -> Result<SkillInstallResult, DomainError> {
            unimplemented!()
        }
        async fn read_skill_file(
            &self,
            _: SkillReadRequest,
        ) -> Result<SkillReadResult, DomainError> {
            unimplemented!()
        }
        async fn write_skill_file(
            &self,
            _: SkillWriteRequest,
        ) -> Result<SkillReadResult, DomainError> {
            unimplemented!()
        }
        async fn export_skill(
            &self,
            _: SkillScope,
            _: &str,
        ) -> Result<SkillExportResult, DomainError> {
            unimplemented!()
        }
        async fn delete_skill(&self, _: SkillScope, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn move_skill(&self, _: SkillMoveRequest) -> Result<SkillInstallResult, DomainError> {
            unimplemented!()
        }
        async fn retarget_scope(
            &self,
            _: SkillScopeRetargetRequest,
        ) -> Result<SkillScopeRetargetResult, DomainError> {
            unimplemented!()
        }
        async fn delete_skills_for_source(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl AgentModelGateway for RuntimeStubDeps {
        async fn generate_with_cancel(
            &self,
            _: &AgentModelRequest,
            _: Option<&mut (dyn FnMut(AgentModelStreamDelta) + Send)>,
            _: watch::Receiver<bool>,
        ) -> Result<AgentModelExchange, ApplicationError> {
            unimplemented!()
        }
        async fn close_session(&self, _: &str) {}
    }

    #[async_trait]
    impl AgentProfileRepository for RuntimeStubDeps {
        async fn load_profile(
            &self,
            _: &AgentProfileId,
        ) -> Result<Option<AgentProfileDefinition>, DomainError> {
            Ok(None)
        }
        async fn save_profile(&self, _: &AgentProfileDefinition) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_profile(&self, _: &AgentProfileId) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn scan_profiles(&self) -> Result<AgentProfileStorageScan, DomainError> {
            unimplemented!()
        }
        async fn normalize_profile_file_identity(
            &self,
            _: &AgentProfileId,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl McpServerRepository for RuntimeStubDeps {
        async fn scan(&self) -> Result<McpRegistrationScan, DomainError> {
            Ok(McpRegistrationScan::default())
        }
        async fn load(
            &self,
            _: &McpRegistrationId,
        ) -> Result<Option<McpServerRegistration>, DomainError> {
            Ok(None)
        }
        async fn save(&self, _: &McpServerRegistration) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load_catalog_snapshot(
            &self,
            _: &McpRegistrationId,
            _: &McpEndpoint,
        ) -> Result<Option<McpDiscoveryResult>, DomainError> {
            Ok(None)
        }
        async fn save_catalog_snapshot(
            &self,
            _: &McpRegistrationId,
            _: &McpEndpoint,
            _: &McpDiscoveryResult,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn remove_catalog_snapshot(&self, _: &McpRegistrationId) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn remove(&self, _: &McpRegistrationId) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl McpGateway for RuntimeStubDeps {
        async fn discover_tools(
            &self,
            _: &McpEndpoint,
            _: &McpRequestHeaders,
            _: McpProtocolVersionPreference,
        ) -> Result<McpDiscoveryResult, DomainError> {
            unimplemented!()
        }
        async fn call_tool(
            &self,
            _: &McpEndpoint,
            _: &McpRequestHeaders,
            _: McpProtocolVersionPreference,
            _: &str,
            _: Map<String, Value>,
            _: CancellationToken,
        ) -> Result<McpCallOutcome, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl WorkspaceShell for RuntimeStubDeps {
        async fn execute(
            &self,
            _: WorkspaceShellRequest,
        ) -> Result<WorkspaceShellResult, DomainError> {
            unimplemented!()
        }
    }

    impl ToolImageNormalizer for RuntimeStubDeps {
        fn normalize(&self, _: &[u8]) -> Result<StoredToolImage, ToolImageRejection> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl WorkspaceFs for RuntimeStubDeps {
        async fn write_file(
            &self,
            _: &WorkspacePath,
            _: &[u8],
            _: WorkspaceWriteGuard,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn append_text(
            &self,
            _: &WorkspacePath,
            _: &str,
        ) -> Result<WorkspaceAppendResult, DomainError> {
            unimplemented!()
        }
        async fn read_file(&self, _: &WorkspacePath, _: usize) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
        async fn metadata(
            &self,
            _: Option<&WorkspacePath>,
        ) -> Result<WorkspaceMetadata, DomainError> {
            unimplemented!()
        }
        async fn create_dir(&self, _: &WorkspacePath, _: bool) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn read_dir(
            &self,
            _: Option<&WorkspacePath>,
            _: usize,
        ) -> Result<Vec<WorkspaceDirectoryEntry>, DomainError> {
            unimplemented!()
        }
        async fn append_file(&self, _: &WorkspacePath, _: &[u8]) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn remove(&self, _: &WorkspacePath, _: bool) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename(&self, _: &WorkspacePath, _: &WorkspacePath) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn copy_file(&self, _: &WorkspacePath, _: &WorkspacePath) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    struct StaticExtensionTools {
        tools: Vec<ExtensionTool>,
    }

    #[async_trait]
    impl ExtensionTools for StaticExtensionTools {
        fn list(&self) -> Result<Vec<ExtensionTool>, DomainError> {
            Ok(self.tools.clone())
        }
        async fn call(
            &self,
            _: ExtensionToolCall,
            _: watch::Receiver<bool>,
        ) -> Result<ExtensionToolReply, DomainError> {
            unimplemented!()
        }
    }

    struct GuidanceEventHook {
        submitted_written: Arc<Notify>,
        allow_return: Arc<Notify>,
    }

    #[derive(Default)]
    struct TestRunRepo {
        runs: StdMutex<HashMap<String, AgentRun>>,
        events: StdMutex<Vec<AgentRunEvent>>,
        submitted_hook: StdMutex<Option<GuidanceEventHook>>,
    }

    impl TestRunRepo {
        fn insert_run(&self, run: AgentRun) {
            self.runs.lock().unwrap().insert(run.id.clone(), run);
        }

        fn set_submitted_hook(&self, hook: GuidanceEventHook) {
            *self.submitted_hook.lock().unwrap() = Some(hook);
        }
    }

    #[async_trait]
    impl AgentRunRepository for TestRunRepo {
        async fn create_run(&self, _: &AgentRun) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load_run(&self, run_id: &str) -> Result<AgentRun, DomainError> {
            self.runs
                .lock()
                .unwrap()
                .get(run_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(run_id.to_string()))
        }
        async fn list_runs(&self, _: AgentRunListQuery) -> Result<Vec<AgentRun>, DomainError> {
            unimplemented!()
        }
        async fn list_all_runs(&self) -> Result<Vec<AgentRun>, DomainError> {
            unimplemented!()
        }
        async fn inspect_run_storage(
            &self,
            _: &AgentRun,
        ) -> Result<AgentRunStorageStats, DomainError> {
            unimplemented!()
        }
        async fn slim_run_heavy_artifacts(
            &self,
            _: &AgentRun,
        ) -> Result<AgentRunStorageEntryStats, DomainError> {
            unimplemented!()
        }
        async fn delete_run(&self, _: &AgentRun) -> Result<AgentRunStorageEntryStats, DomainError> {
            unimplemented!()
        }
        async fn load_run_summary_projection(
            &self,
            _: &str,
        ) -> Result<Option<AgentRunSummaryProjection>, DomainError> {
            unimplemented!()
        }
        async fn save_run_summary_projection(
            &self,
            _: &AgentRunSummaryProjection,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn save_run(&self, run: &AgentRun) -> Result<(), DomainError> {
            self.runs
                .lock()
                .unwrap()
                .insert(run.id.clone(), run.clone());
            Ok(())
        }
        async fn save_run_checkpoint(&self, _: &str, _: &[u8]) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load_run_checkpoint(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
            unimplemented!()
        }
        async fn reset_event_sequence(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn append_event(
            &self,
            run_id: &str,
            level: AgentRunEventLevel,
            event_type: &str,
            payload: Value,
        ) -> Result<AgentRunEvent, DomainError> {
            let event = {
                let mut events = self.events.lock().unwrap();
                let seq = (events.len() + 1) as u64;
                let event = AgentRunEvent {
                    seq,
                    id: format!("evt_{seq}"),
                    run_id: run_id.to_string(),
                    timestamp: Utc::now(),
                    level,
                    event_type: event_type.to_string(),
                    payload,
                };
                events.push(event.clone());
                event
            };
            if event_type == "user_guidance_submitted" {
                let hook = self.submitted_hook.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook.submitted_written.notify_one();
                    hook.allow_return.notified().await;
                }
            }
            Ok(event)
        }
        async fn read_events(
            &self,
            _: &str,
            _: AgentRunEventReadQuery,
        ) -> Result<Vec<AgentRunEvent>, DomainError> {
            unimplemented!()
        }
        async fn read_all_events(&self, _: &str) -> Result<Vec<AgentRunEvent>, DomainError> {
            Ok(self.events.lock().unwrap().clone())
        }
    }

    fn make_runtime_service(
        run_repo: Arc<TestRunRepo>,
        extension_tools: Vec<ExtensionTool>,
    ) -> Arc<AgentRuntimeService> {
        let noop = Arc::new(NoopDeps);
        let stub = Arc::new(RuntimeStubDeps);
        let tokenization = Arc::new(TokenizationService::new(noop.clone()));
        let embedding_service = Arc::new(EmbeddingService::new(
            noop.clone(),
            noop.clone(),
            noop.clone(),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        ));
        let world_info_engine = Arc::new(WorldInfoEngineService::new(
            noop.clone(),
            noop.clone(),
            embedding_service,
            tokenization.clone(),
        ));
        let chat_state_service = Arc::new(ChatStateService::new(noop.clone(), noop.clone()));
        let prompt_template_service = Arc::new(PromptTemplateService::new(
            noop.clone(),
            chat_state_service.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
        ));
        let llm_connection_service =
            Arc::new(LlmConnectionService::new(noop.clone(), noop.clone()));
        let regex_service = Arc::new(RegexService::new(noop.clone(), noop.clone(), noop.clone()));
        let context_compiler = Arc::new(ContextCompilerService::new(
            world_info_engine.clone(),
            chat_state_service.clone(),
            prompt_template_service.clone(),
            regex_service,
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            tokenization.clone(),
            llm_connection_service.clone(),
        ));
        let skill_service = Arc::new(SkillService::new(stub.clone()));
        let profile_service = Arc::new(AgentProfileService::new(
            stub.clone(),
            noop.clone(),
            stub.clone(),
        ));
        let mcp_service = Arc::new(McpService::new(stub.clone(), stub.clone(), false));

        Arc::new(AgentRuntimeService::new(
            run_repo,
            stub.clone(),
            stub.clone(),
            noop.clone(),
            noop,
            skill_service,
            stub.clone(),
            profile_service,
            llm_connection_service,
            context_compiler,
            world_info_engine,
            chat_state_service,
            prompt_template_service,
            mcp_service,
            stub.clone(),
            Arc::new(StaticExtensionTools {
                tools: extension_tools,
            }),
            tokenization,
            stub,
        ))
    }

    fn chat_run(run_id: &str, status: AgentRunStatus) -> AgentRun {
        let now = Utc::now();
        AgentRun {
            id: run_id.to_string(),
            workspace_id: "ws_1".to_string(),
            target: AgentRunTarget::Chat(AgentChatRunTarget {
                stable_chat_id: "stable_1".to_string(),
                chat_ref: AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat.jsonl".to_string(),
                },
                generation_type: "normal".to_string(),
                skill_scope_refs: AgentRunSkillScopeRefs::default(),
                persist_base_state_id: None,
                input_message_count: None,
                presentation: AgentRunPresentation::Background,
            }),
            profile_id: Some("writer".to_string()),
            status,
            created_at: now,
            updated_at: now,
        }
    }

    async fn register_active_run(
        service: &Arc<AgentRuntimeService>,
        run: &AgentRun,
    ) -> Arc<ActiveRunHandle> {
        let (cancel_tx, _) = watch::channel(false);
        let handle = Arc::new(ActiveRunHandle::new(
            service,
            run,
            Arc::new(RuntimeStubDeps),
            cancel_tx,
            None,
            false,
        ));
        service
            .active_runs
            .write()
            .await
            .insert(run.id.clone(), Arc::clone(&handle));
        handle
    }

    #[tokio::test]
    async fn guidance_mailbox_enforces_capacity_limits_resets_after_drain_and_rejects_after_close()
    {
        // Single-message 16k char limit (counts Unicode chars, not bytes).
        assert!(AgentGuidanceItem::new(&"你".repeat(16_000), None).is_ok());
        let too_large = AgentGuidanceItem::new(&"你".repeat(16_001), None)
            .expect_err("16,001 chars must exceed single-message limit");
        assert!(too_large.to_string().contains("agent.guidance_too_large"));
        let empty = AgentGuidanceItem::new("   \n\t ", None)
            .expect_err("whitespace-only guidance must fail");
        assert!(empty.to_string().contains("agent.guidance_empty"));

        // 8-message item limit.
        let mailbox = AgentGuidanceMailbox::new();
        for index in 1..=8 {
            let item = AgentGuidanceItem::new(&format!("step {index}"), None).unwrap();
            assert_eq!(mailbox.enqueue(item).await.unwrap(), index);
        }
        let ninth = AgentGuidanceItem::new("step 9", None).unwrap();
        let err = mailbox
            .enqueue(ninth)
            .await
            .expect_err("9th pending item must be rejected");
        assert!(err.to_string().contains("agent.guidance_mailbox_full"));
        assert_eq!(mailbox.drain().await.len(), 8);

        // 64k char total budget (4 x 16k = 64k fits; +1 char exceeds), resets to 0 after drain().
        for _ in 0..4 {
            let item = AgentGuidanceItem::new(&"a".repeat(16_000), None).unwrap();
            mailbox.enqueue(item).await.unwrap();
        }
        let overflow = AgentGuidanceItem::new("x", None).unwrap();
        let err = mailbox
            .enqueue(overflow)
            .await
            .expect_err("64,001 total chars must be rejected");
        assert!(err.to_string().contains("agent.guidance_mailbox_full"));

        let drained = mailbox.drain().await;
        assert_eq!(drained.len(), 4);
        // Budget reset to 0: another full 64k fits immediately.
        for _ in 0..4 {
            let item = AgentGuidanceItem::new(&"b".repeat(16_000), None).unwrap();
            mailbox.enqueue(item).await.unwrap();
        }

        // close_and_drain returns queued items and rejects all subsequent checks/enqueues.
        let closed_items = mailbox.close_and_drain().await;
        assert_eq!(closed_items.len(), 4);
        let ensure_err = mailbox
            .ensure_can_accept(1)
            .await
            .expect_err("closed mailbox must reject ensure_can_accept");
        assert!(
            ensure_err
                .to_string()
                .contains("agent.guidance_mailbox_closed")
        );
        let enqueue_err = mailbox
            .enqueue(AgentGuidanceItem::new("late", None).unwrap())
            .await
            .expect_err("closed mailbox must reject enqueue");
        assert!(
            enqueue_err
                .to_string()
                .contains("agent.guidance_mailbox_closed")
        );
    }

    #[tokio::test]
    async fn submit_guidance_rejects_all_six_non_accepting_run_statuses() {
        let run_repo = Arc::new(TestRunRepo::default());
        let service = make_runtime_service(Arc::clone(&run_repo), Vec::new());

        for status in [
            AgentRunStatus::Finishing,
            AgentRunStatus::Completed,
            AgentRunStatus::PartialSuccess,
            AgentRunStatus::Cancelling,
            AgentRunStatus::Cancelled,
            AgentRunStatus::Failed,
        ] {
            let run_id = format!("run_{status:?}");
            let run = chat_run(&run_id, status);
            run_repo.insert_run(run.clone());
            register_active_run(&service, &run).await;

            let err = service
                .submit_guidance(AgentSubmitGuidanceDto {
                    run_id,
                    text: "steer next step".to_string(),
                    client_guidance_id: None,
                })
                .await
                .expect_err(&format!("status {status:?} must reject guidance"));
            assert!(
                matches!(
                    err,
                    ApplicationError::ValidationError(ref msg)
                        if msg.contains("agent.guidance_run_not_accepting")
                ),
                "unexpected error for {status:?}: {err:?}"
            );
        }

        // Contrast: an accepting status succeeds.
        let active_run = chat_run("run_calling", AgentRunStatus::CallingModel);
        run_repo.insert_run(active_run.clone());
        register_active_run(&service, &active_run).await;
        let result = service
            .submit_guidance(AgentSubmitGuidanceDto {
                run_id: "run_calling".to_string(),
                text: "keep it concise".to_string(),
                client_guidance_id: Some("client-1".to_string()),
            })
            .await
            .expect("CallingModel must accept guidance");
        assert_eq!(result.pending_count, 1);
        assert_eq!(result.status, "queued");
    }

    #[tokio::test]
    async fn submit_guidance_race_when_mailbox_closes_after_journal_append_emits_discarded() {
        let run_repo = Arc::new(TestRunRepo::default());
        let run = chat_run("run_race", AgentRunStatus::CallingModel);
        run_repo.insert_run(run.clone());

        let submitted_written = Arc::new(Notify::new());
        let allow_return = Arc::new(Notify::new());
        run_repo.set_submitted_hook(GuidanceEventHook {
            submitted_written: Arc::clone(&submitted_written),
            allow_return: Arc::clone(&allow_return),
        });

        let service = make_runtime_service(Arc::clone(&run_repo), Vec::new());
        let handle = register_active_run(&service, &run).await;

        let submitted_wait = submitted_written.notified();
        tokio::pin!(submitted_wait);

        let closer = async {
            submitted_wait.await;
            let drained = handle.guidance_mailbox.close_and_drain().await;
            assert!(drained.is_empty());
            allow_return.notify_one();
        };

        let submitter = service.submit_guidance(AgentSubmitGuidanceDto {
            run_id: "run_race".to_string(),
            text: "arrive right as run closes".to_string(),
            client_guidance_id: Some("cg-race".to_string()),
        });

        let (submit_result, ()) = tokio::join!(submitter, closer);
        let err = submit_result.expect_err("race must fail once mailbox closes");
        assert!(
            matches!(
                err,
                ApplicationError::ValidationError(ref msg)
                    if msg.contains("agent.guidance_mailbox_closed")
            ),
            "unexpected race error: {err:?}"
        );

        let events = run_repo.events.lock().unwrap();
        let types = events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            vec!["user_guidance_submitted", "user_guidance_discarded"]
        );
        assert_eq!(events[1].level, AgentRunEventLevel::Warn);
        assert_eq!(
            events[1].payload["reason"],
            "submit_rejected_after_journal_append"
        );
        assert_eq!(events[1].payload["status"], "discarded");
        assert_eq!(events[1].payload["clientGuidanceIds"], json!(["cg-race"]));
    }

    #[tokio::test]
    async fn guidance_formats_multi_entry_tags_and_truncates_utf8_preview_at_240_chars() {
        // 240-char UTF-8 safe truncation with whitespace collapsing.
        let exact_240 = "汉".repeat(240);
        let item_240 = AgentGuidanceItem::new(&exact_240, None).unwrap();
        assert_eq!(item_240.preview.chars().count(), 240);
        assert_eq!(item_240.preview, exact_240);

        let long_utf8 = format!("  {}  \n\t {}", "🎯".repeat(150), "字".repeat(150));
        let item_long = AgentGuidanceItem::new(&long_utf8, None).unwrap();
        assert_eq!(item_long.preview.chars().count(), 240);
        assert!(item_long.preview.starts_with(&"🎯".repeat(150)));
        assert!(item_long.preview.contains("🎯 字"));

        // Multi-entry formatting through `apply_pending_guidance_to_request`.
        let run_repo = Arc::new(TestRunRepo::default());
        let run = chat_run("run_multi", AgentRunStatus::CallingModel);
        run_repo.insert_run(run.clone());
        let service = make_runtime_service(Arc::clone(&run_repo), Vec::new());
        register_active_run(&service, &run).await;

        service
            .submit_guidance(AgentSubmitGuidanceDto {
                run_id: "run_multi".to_string(),
                text: "First instruction".to_string(),
                client_guidance_id: Some("c1".to_string()),
            })
            .await
            .unwrap();
        service
            .submit_guidance(AgentSubmitGuidanceDto {
                run_id: "run_multi".to_string(),
                text: "Second instruction".to_string(),
                client_guidance_id: Some("c2".to_string()),
            })
            .await
            .unwrap();

        let mut request = AgentModelRequest {
            payload: Map::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            provider_state: Value::Null,
        };
        service
            .apply_pending_guidance_to_request(
                "run_multi",
                ROOT_AGENT_INVOCATION_ID,
                2,
                &mut request,
            )
            .await
            .unwrap();

        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].role, AgentModelRole::User);
        let AgentModelContentPart::Text { text } = &request.messages[0].parts[0] else {
            panic!("expected text part");
        };
        assert!(text.starts_with("<user_guidance>"));
        assert!(text.ends_with("</user_guidance>"));
        assert!(text.contains("<guidance index=\"1\">\nFirst instruction\n</guidance>"));
        assert!(text.contains("<guidance index=\"2\">\nSecond instruction\n</guidance>"));
        let idx1 = text.find("<guidance index=\"1\">").unwrap();
        let idx2 = text.find("<guidance index=\"2\">").unwrap();
        assert!(idx1 < idx2);
    }

    fn make_invocation(
        id: &str,
        parent: Option<&str>,
        kind: AgentInvocationKind,
        created_secs: i64,
    ) -> AgentInvocation {
        let ts = Utc.timestamp_opt(created_secs, 0).single().unwrap();
        AgentInvocation {
            id: id.to_string(),
            run_id: "run_1".to_string(),
            parent_invocation_id: parent.map(str::to_string),
            profile_id: "writer".to_string(),
            kind,
            status: AgentInvocationStatus::Completed,
            exit_policy: AgentInvocationExitPolicy::RunFinishAllowed,
            created_at: ts,
            updated_at: ts,
        }
    }

    fn make_task(
        id: &str,
        parent_invocation_id: &str,
        child_invocation_id: &str,
        continuation: AgentDelegationContinuation,
        created_secs: i64,
    ) -> AgentTaskRecord {
        let ts = Utc.timestamp_opt(created_secs, 0).single().unwrap();
        AgentTaskRecord {
            id: id.to_string(),
            run_id: "run_1".to_string(),
            parent_invocation_id: parent_invocation_id.to_string(),
            child_invocation_id: child_invocation_id.to_string(),
            target_profile_id: "helper".to_string(),
            workspace_key: "ws".to_string(),
            continuation,
            status: AgentTaskStatus::Completed,
            task: Value::Null,
            created_by_tool_call_id: None,
            result_ref: None,
            error: None,
            created_at: ts,
            updated_at: ts,
        }
    }

    #[test]
    fn timeline_projection_rejects_missing_parent_or_child_invocation() {
        let root = make_invocation(
            ROOT_AGENT_INVOCATION_ID,
            None,
            AgentInvocationKind::Root,
            100,
        );
        let child = make_invocation(
            "inv_child",
            Some(ROOT_AGENT_INVOCATION_ID),
            AgentInvocationKind::Subagent,
            110,
        );

        let missing_parent = make_task(
            "task_1",
            "inv_missing_parent",
            "inv_child",
            AgentDelegationContinuation::ReturnToParent,
            105,
        );
        let err = build_run_timeline_projection(&[root.clone(), child], &[missing_parent])
            .expect_err("missing parent invocation must fail");
        assert!(
            matches!(
                err,
                ApplicationError::ValidationError(ref msg)
                    if msg.contains("agent.timeline_projection_invalid")
                        && msg.contains("missing parent invocation")
            ),
            "unexpected error: {err:?}"
        );

        let missing_child = make_task(
            "task_2",
            ROOT_AGENT_INVOCATION_ID,
            "inv_missing_child",
            AgentDelegationContinuation::ReturnToParent,
            105,
        );
        let err = build_run_timeline_projection(&[root], &[missing_child])
            .expect_err("missing child invocation must fail");
        assert!(
            matches!(
                err,
                ApplicationError::ValidationError(ref msg)
                    if msg.contains("agent.timeline_projection_invalid")
                        && msg.contains("missing target invocation")
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn timeline_projection_orders_foreground_root_first_excludes_subtasks_and_breaks_timestamp_ties()
     {
        // Deliberately unsorted input with equal timestamps to verify deterministic (created_at, id) tie-breaking.
        let invocations = vec![
            make_invocation(
                "inv_handoff_b",
                Some(ROOT_AGENT_INVOCATION_ID),
                AgentInvocationKind::Handoff,
                200,
            ),
            make_invocation(
                "inv_sub_z",
                Some(ROOT_AGENT_INVOCATION_ID),
                AgentInvocationKind::Subagent,
                150,
            ),
            make_invocation(
                "inv_handoff_a",
                Some(ROOT_AGENT_INVOCATION_ID),
                AgentInvocationKind::Handoff,
                200,
            ),
            make_invocation(
                "inv_sub_a",
                Some(ROOT_AGENT_INVOCATION_ID),
                AgentInvocationKind::Subagent,
                150,
            ),
            make_invocation(
                ROOT_AGENT_INVOCATION_ID,
                None,
                AgentInvocationKind::Root,
                300,
            ),
        ];

        let tasks = vec![
            make_task(
                "task_b",
                ROOT_AGENT_INVOCATION_ID,
                "inv_sub_z",
                AgentDelegationContinuation::ReturnToParent,
                250,
            ),
            make_task(
                "task_a",
                ROOT_AGENT_INVOCATION_ID,
                "inv_handoff_a",
                AgentDelegationContinuation::TransferControl,
                250,
            ),
            make_task(
                "task_early",
                ROOT_AGENT_INVOCATION_ID,
                "inv_sub_a",
                AgentDelegationContinuation::ReturnToParent,
                120,
            ),
        ];

        let projection = build_run_timeline_projection(&invocations, &tasks).unwrap();

        // Root is ALWAYS first, handoff nodes follow sorted by (created_at, id), subagents excluded.
        assert_eq!(
            projection.foreground_invocation_ids,
            vec![
                ROOT_AGENT_INVOCATION_ID.to_string(),
                "inv_handoff_a".to_string(),
                "inv_handoff_b".to_string(),
            ]
        );

        let ordered_invocations = projection
            .invocations
            .iter()
            .map(|node| node.invocation_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ordered_invocations,
            vec![
                "inv_sub_a",
                "inv_sub_z",
                "inv_handoff_a",
                "inv_handoff_b",
                ROOT_AGENT_INVOCATION_ID,
            ]
        );

        let ordered_edges = projection
            .delegation_edges
            .iter()
            .map(|edge| edge.task_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ordered_edges, vec!["task_early", "task_a", "task_b"]);
    }

    fn extension_tool(
        extension_id: &str,
        name: &str,
        returns_images: bool,
        properties: Value,
    ) -> ExtensionTool {
        ExtensionToolDefinition {
            extension_id: extension_id.to_string(),
            name: name.to_string(),
            description: format!("Tool {name}"),
            input_schema: json!({
                "type": "object",
                "properties": properties,
            }),
            contexts: vec![AgentToolScope::Chat],
            enabled: true,
            returns_images,
        }
        .into_tool()
        .expect("valid extension tool")
    }

    #[tokio::test]
    async fn tool_catalog_suppresses_returns_images_tools_when_model_lacks_image_input() {
        let capture = extension_tool("cam", "capture", true, json!({}));
        let lookup = extension_tool("notes", "lookup", false, json!({}));
        let capture_id = capture.descriptor.id.clone();
        let lookup_id = lookup.descriptor.id.clone();

        let service = make_runtime_service(Arc::new(TestRunRepo::default()), vec![capture, lookup]);
        let mut profile = resolved_profile(AgentPresetBinding {
            mode: AgentPresetBindingMode::CurrentPromptSnapshot,
            ref_: None,
            required: false,
            reasoning_effort: None,
        });
        profile.tools.allow = vec![capture_id.clone(), lookup_id.clone()];

        // Model without image input suppresses `returns_images` tool and emits diagnostic.
        let without_images = service
            .prepare_invocation_tools(
                &profile,
                AgentToolScope::Chat,
                AgentInvocationExitPolicy::RunFinishAllowed,
                "snap_no_img",
                false,
            )
            .await
            .unwrap();
        assert!(
            without_images
                .model_tools
                .iter()
                .any(|tool| tool.tool_id == lookup_id)
        );
        assert!(
            !without_images
                .model_tools
                .iter()
                .any(|tool| tool.tool_id == capture_id)
        );
        assert!(without_images.diagnostics.iter().any(|diag| {
            diag.code == "extension.tool_needs_image_input"
                && diag.tool_id.as_ref() == Some(&capture_id)
        }));

        // Model with image input binds both tools without emitting that diagnostic.
        let with_images = service
            .prepare_invocation_tools(
                &profile,
                AgentToolScope::Chat,
                AgentInvocationExitPolicy::RunFinishAllowed,
                "snap_with_img",
                true,
            )
            .await
            .unwrap();
        assert!(
            with_images
                .model_tools
                .iter()
                .any(|tool| tool.tool_id == capture_id)
        );
        assert!(
            with_images
                .model_tools
                .iter()
                .any(|tool| tool.tool_id == lookup_id)
        );
        assert!(
            !with_images
                .diagnostics
                .iter()
                .any(|diag| diag.code == "extension.tool_needs_image_input")
        );
    }

    #[tokio::test]
    async fn tool_catalog_drops_tool_and_emits_diagnostic_on_invalid_description_override() {
        let bad_tool = extension_tool(
            "ext",
            "bad_override",
            false,
            json!({ "q": { "type": "string" } }),
        );
        let good_tool = extension_tool(
            "ext",
            "good_override",
            false,
            json!({ "q": { "type": "string" } }),
        );
        let bad_id = bad_tool.descriptor.id.clone();
        let good_id = good_tool.descriptor.id.clone();

        let service =
            make_runtime_service(Arc::new(TestRunRepo::default()), vec![bad_tool, good_tool]);
        let mut profile = resolved_profile(AgentPresetBinding {
            mode: AgentPresetBindingMode::CurrentPromptSnapshot,
            ref_: None,
            required: false,
            reasoning_effort: None,
        });
        profile.tools.allow = vec![bad_id.clone(), good_id.clone()];
        profile.tools.tool_descriptions.insert(
            bad_id.clone(),
            ToolDescriptionOverride {
                description: Some("Override description".to_string()),
                properties: BTreeMap::from([(
                    "unknown_param".to_string(),
                    "Should fail validation".to_string(),
                )]),
            },
        );
        profile.tools.tool_descriptions.insert(
            good_id.clone(),
            ToolDescriptionOverride {
                description: Some("Custom tool summary".to_string()),
                properties: BTreeMap::from([("q".to_string(), "Custom query help".to_string())]),
            },
        );

        let prepared = service
            .prepare_invocation_tools(
                &profile,
                AgentToolScope::Chat,
                AgentInvocationExitPolicy::RunFinishAllowed,
                "snap_override",
                true,
            )
            .await
            .unwrap();

        assert!(
            !prepared
                .model_tools
                .iter()
                .any(|tool| tool.tool_id == bad_id),
            "tool with invalid description override must be dropped"
        );
        assert!(prepared.diagnostics.iter().any(|diag| {
            diag.code == "agent.tool_override_invalid" && diag.tool_id.as_ref() == Some(&bad_id)
        }));

        let kept = prepared
            .model_tools
            .iter()
            .find(|tool| tool.tool_id == good_id)
            .expect("valid overridden tool must remain bound");
        assert_eq!(kept.description.as_deref(), Some("Custom tool summary"));
        assert_eq!(
            kept.input_schema["properties"]["q"]["description"],
            "Custom query help"
        );
    }
}
