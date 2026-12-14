use std::collections::HashMap;
use std::sync::Arc;
use tt_ports::workspace_fs::WorkspaceFs;

use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, oneshot, watch};

use crate::dto::agent_dto::{AgentPromptAssemblyBrokerRequestDto, AgentToolCatalogDiagnosticDto};
use crate::errors::ApplicationError;
use crate::services::agent_model_gateway::AgentModelGateway;
use crate::services::agent_profile_service::{
    AgentProfileResolveInput, AgentProfileService, materialize_agent_system_prompt,
};
use crate::services::agent_tools::{AgentToolDispatcher, BuiltinAgentToolRegistry};
use crate::services::llm_connection_service::LlmConnectionService;
use crate::services::mcp_service::McpService;
use crate::services::prompt_assembly_service::PromptAssemblyService;
use crate::services::skill_service::SkillService;
use tt_domain::models::agent::profile::ResolvedAgentProfile;
use tt_domain::models::agent::{
    AgentInvocation, AgentInvocationExitPolicy, AgentModelRequest, AgentModelTool,
};
use tt_domain::models::skill::SkillIndexEntry;
use tt_domain::models::tool::{InvocationToolSnapshot, ToolCatalog, ToolTurnContract};
use tt_ports::repositories::agent_invocation_repository::AgentInvocationRepository;
use tt_ports::repositories::agent_run_repository::AgentRunRepository;
use tt_ports::repositories::agent_session_repository::AgentSessionRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::workspace_repository::WorkspaceRepository;
use tt_ports::workspace_shell::WorkspaceShell;

mod artifacts;
mod checkpoint;
mod commit;
mod commit_ledger;
mod continuation;
mod delegation;
mod error_payload;
mod executor;
mod guidance;
mod input_context;
mod invocation;
mod journal;
mod lifecycle;
mod loop_runner;
mod markdown;
mod model_response_store;
mod model_retry;
mod model_stream_projection;
mod model_turn_display;
mod prompt_assembly;
mod prompt_snapshot;
mod revision;
mod scheduler;
mod session;
mod session_context;
mod skill_scope;
mod task_details;
mod timeline_projection;
mod tool_catalog;
mod tool_execution;
mod tool_images;
mod tool_results;
mod tool_snapshot;

#[cfg(test)]
mod tests;

pub use model_stream_projection::{
    AgentRunLiveCall, AgentRunLiveCallKey, AgentRunLiveProjection, AgentRunLiveResponse,
    ModelAttemptGeneration, ToolCallProjection,
};
use scheduler::ActiveRunHandle;

pub(super) type AgentCancelReceiver = watch::Receiver<bool>;

pub(super) struct PendingHostRequestLabels {
    pub(super) error_prefix: &'static str,
    pub(super) id_field: &'static str,
    pub(super) item_noun: &'static str,
}

pub(super) struct PendingHostRequest<T, P = ()> {
    run_id: String,
    payload: P,
    sender: oneshot::Sender<Result<T, String>>,
}

pub(super) struct PendingHostRequestMap<T, P = ()> {
    labels: PendingHostRequestLabels,
    entries: RwLock<HashMap<String, PendingHostRequest<T, P>>>,
}

impl<T, P> PendingHostRequestMap<T, P> {
    fn new(labels: PendingHostRequestLabels) -> Self {
        Self {
            labels,
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub(super) async fn register(
        &self,
        id: &str,
        run_id: String,
        payload: P,
    ) -> Result<oneshot::Receiver<Result<T, String>>, ApplicationError> {
        let (sender, receiver) = oneshot::channel();
        let previous = self.entries.write().await.insert(
            id.to_string(),
            PendingHostRequest {
                run_id,
                payload,
                sender,
            },
        );
        if previous.is_some() {
            return Err(ApplicationError::InternalError(format!(
                "agent.{}_id_collision: duplicate {} id `{id}`",
                self.labels.error_prefix, self.labels.item_noun
            )));
        }
        Ok(receiver)
    }

    pub(super) async fn remove(&self, id: &str) {
        self.entries.write().await.remove(id);
    }

    pub(super) async fn clear_for_run(&self, run_id: &str) {
        self.entries
            .write()
            .await
            .retain(|_, pending| pending.run_id != run_id);
    }

    pub(super) async fn resolve_with<F>(
        &self,
        run_id: &str,
        id: &str,
        build_result: F,
    ) -> Result<(), ApplicationError>
    where
        F: FnOnce() -> Result<Result<T, String>, ApplicationError>,
    {
        let run_id = run_id.trim();
        let id = id.trim();
        if run_id.is_empty() || id.is_empty() {
            return Err(ApplicationError::ValidationError(format!(
                "agent.{}_resolve_invalid: runId and {} are required",
                self.labels.error_prefix, self.labels.id_field
            )));
        }

        let pending = {
            let mut entries = self.entries.write().await;
            let Some(entry) = entries.get(id) else {
                return Err(self.not_pending_error(id));
            };
            if entry.run_id != run_id {
                return Err(self.run_mismatch_error(id));
            }
            let result = build_result()?;
            let pending = entries.remove(id).expect("verified pending host request");
            (pending, result)
        };

        pending.0.sender.send(pending.1).map_err(|_| {
            ApplicationError::ValidationError(format!(
                "agent.{}_resolve_failed: run `{run_id}` is no longer waiting for {} `{id}`",
                self.labels.error_prefix, self.labels.item_noun
            ))
        })
    }

    fn not_pending_error(&self, id: &str) -> ApplicationError {
        ApplicationError::ValidationError(format!(
            "agent.{}_not_pending: {} `{id}` is not awaiting host resolution",
            self.labels.error_prefix, self.labels.item_noun
        ))
    }

    fn run_mismatch_error(&self, id: &str) -> ApplicationError {
        ApplicationError::ValidationError(format!(
            "agent.{}_run_mismatch: {} `{id}` belongs to another run",
            self.labels.error_prefix, self.labels.item_noun
        ))
    }
}

impl<T, P: Clone> PendingHostRequestMap<T, P> {
    pub(super) async fn read_payload(
        &self,
        run_id: &str,
        id: &str,
    ) -> Result<Option<P>, ApplicationError> {
        let run_id = run_id.trim();
        let id = id.trim();
        if run_id.is_empty() || id.is_empty() {
            return Err(ApplicationError::ValidationError(format!(
                "agent.{}_request_read_invalid: runId and {} are required",
                self.labels.error_prefix, self.labels.id_field
            )));
        }
        let entries = self.entries.read().await;
        let Some(pending) = entries.get(id) else {
            return Ok(None);
        };
        if pending.run_id != run_id {
            return Err(self.run_mismatch_error(id));
        }
        Ok(Some(pending.payload.clone()))
    }
}

pub(super) struct HostChatCommitResult {
    pub(super) message_id: Option<String>,
}

pub(super) struct HostPromptAssemblyResult {
    pub(super) prompt_snapshot: serde_json::Value,
    pub(super) frozen_run_input_snapshot: Option<serde_json::Value>,
    pub(super) generation_intent: Option<serde_json::Value>,
    pub(super) assembly: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreparedInvocation {
    #[serde(skip)]
    runtime_context: Arc<tt_ports::workspace_shell::WorkspaceShellContext>,
    invocation: AgentInvocation,
    delegation_task_id: Option<String>,
    profile: ResolvedAgentProfile,
    tool_snapshot: InvocationToolSnapshot,
    tool_turn: ToolTurnContract,
    request: AgentModelRequest,
    // Old checkpoints predate tool images.
    #[serde(default)]
    accepts_images: bool,
    effective_skills: Vec<SkillIndexEntry>,
    #[serde(skip)]
    session: Option<session_context::SessionInvocation>,
}

struct RootInvocationInput {
    run_id: String,
    prompt_snapshot: serde_json::Value,
    request: prompt_snapshot::AgentPromptRequest,
    resolved_profile: ResolvedAgentProfile,
    effective_skills: Vec<SkillIndexEntry>,
    session: Option<session_context::SessionInvocation>,
}

struct PreparedInvocationTools {
    snapshot: InvocationToolSnapshot,
    turn: ToolTurnContract,
    model_tools: Vec<AgentModelTool>,
    diagnostics: Vec<AgentToolCatalogDiagnosticDto>,
}

pub struct AgentRuntimeService {
    run_repository: Arc<dyn AgentRunRepository>,
    session_repository: Arc<dyn AgentSessionRepository>,
    invocation_repository: Arc<dyn AgentInvocationRepository>,
    workspace_repository: Arc<dyn WorkspaceRepository>,
    chat_repository: Arc<dyn ChatRepository>,
    group_chat_repository: Arc<dyn GroupChatRepository>,
    model_gateway: Arc<dyn AgentModelGateway>,
    profile_service: Arc<AgentProfileService>,
    llm_connection_service: Arc<LlmConnectionService>,
    prompt_assembly_service: Arc<PromptAssemblyService>,
    skill_service: Arc<SkillService>,
    mcp_service: Arc<McpService>,
    extension_tools: Arc<dyn tt_ports::extension_tools::ExtensionTools>,
    tokenization: Arc<crate::services::tokenization_service::TokenizationService>,
    tool_image_normalizer: Arc<dyn tt_ports::tool_images::ToolImageNormalizer>,
    tool_registry: BuiltinAgentToolRegistry,
    tool_dispatcher: AgentToolDispatcher,
    active_runs: RwLock<HashMap<String, Arc<ActiveRunHandle>>>,
    run_lifecycle_lock: Arc<tokio::sync::Mutex<()>>,
    active_chat_commits: PendingHostRequestMap<HostChatCommitResult>,
    active_prompt_assemblies:
        PendingHostRequestMap<HostPromptAssemblyResult, AgentPromptAssemblyBrokerRequestDto>,
    active_persistent_state_metadata_updates: PendingHostRequestMap<()>,
}

impl AgentRuntimeService {
    #[expect(
        clippy::too_many_arguments,
        reason = "composition boundary keeps concrete runtime dependencies explicit"
    )]
    pub fn new(
        run_repository: Arc<dyn AgentRunRepository>,
        session_repository: Arc<dyn AgentSessionRepository>,
        invocation_repository: Arc<dyn AgentInvocationRepository>,
        workspace_repository: Arc<dyn WorkspaceRepository>,
        chat_repository: Arc<dyn ChatRepository>,
        group_chat_repository: Arc<dyn GroupChatRepository>,
        skill_service: Arc<SkillService>,
        model_gateway: Arc<dyn AgentModelGateway>,
        profile_service: Arc<AgentProfileService>,
        llm_connection_service: Arc<LlmConnectionService>,
        prompt_assembly_service: Arc<PromptAssemblyService>,
        mcp_service: Arc<McpService>,
        workspace_shell: Arc<dyn WorkspaceShell>,
        extension_tools: Arc<dyn tt_ports::extension_tools::ExtensionTools>,
        tokenization: Arc<crate::services::tokenization_service::TokenizationService>,
        tool_image_normalizer: Arc<dyn tt_ports::tool_images::ToolImageNormalizer>,
    ) -> Self {
        let tool_registry = BuiltinAgentToolRegistry::all();
        let tool_dispatcher = AgentToolDispatcher::new(
            run_repository.clone(),
            chat_repository.clone(),
            group_chat_repository.clone(),
            skill_service.clone(),
            workspace_shell,
        );
        Self {
            run_repository,
            session_repository,
            invocation_repository,
            workspace_repository,
            chat_repository,
            group_chat_repository,
            model_gateway,
            profile_service,
            llm_connection_service,
            prompt_assembly_service,
            skill_service,
            mcp_service,
            extension_tools,
            tokenization,
            tool_image_normalizer,
            tool_registry,
            tool_dispatcher,
            active_runs: RwLock::new(HashMap::new()),
            run_lifecycle_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_chat_commits: PendingHostRequestMap::new(PendingHostRequestLabels {
                error_prefix: "chat_commit",
                id_field: "commitId",
                item_noun: "commit",
            }),
            active_prompt_assemblies: PendingHostRequestMap::new(PendingHostRequestLabels {
                error_prefix: "prompt_assembly",
                id_field: "assemblyId",
                item_noun: "assembly",
            }),
            active_persistent_state_metadata_updates: PendingHostRequestMap::new(
                PendingHostRequestLabels {
                    error_prefix: "persistent_state_metadata_update",
                    id_field: "updateId",
                    item_noun: "update",
                },
            ),
        }
    }

    pub fn run_lifecycle_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.run_lifecycle_lock)
    }

    pub fn tool_catalog(&self) -> &ToolCatalog {
        self.tool_registry.catalog()
    }

    pub async fn resolve_agent_system_prompt(
        &self,
        profile_id: Option<&str>,
    ) -> Result<String, ApplicationError> {
        let profile = self
            .profile_service
            .resolve_profile_for_preview(AgentProfileResolveInput {
                profile_id,
                tool_catalog: self.tool_registry.catalog(),
            })
            .await?;
        let visible_tools = self.visible_model_tools(&profile).await?;

        Ok(materialize_agent_system_prompt(
            &visible_tools,
            &profile,
            AgentInvocationExitPolicy::RunFinishAllowed,
        ))
    }

    async fn workspace_files(
        &self,
        run_id: &str,
    ) -> Result<Arc<dyn WorkspaceFs>, ApplicationError> {
        if let Some(handle) = self.active_runs.read().await.get(run_id).cloned() {
            return Ok(handle.files.clone());
        }
        self.workspace_repository
            .open_filesystem(run_id)
            .await
            .map_err(Into::into)
    }
}
