use super::policy::{AgentOperation, DelegationStepError};
use crate::errors::ApplicationError;
use crate::services::agent_profile_service::AgentProfileResolveInput;
use crate::services::agent_runtime_service::AgentRuntimeService;
use tt_domain::models::agent::AgentModelTool;
use tt_domain::models::agent::profile::{AgentProfileId, ResolvedAgentProfile};

impl AgentRuntimeService {
    pub(in crate::services::agent_runtime_service) async fn agent_catalog(
        &self,
        source: &ResolvedAgentProfile,
        tools: &[AgentModelTool],
    ) -> Result<String, ApplicationError> {
        let operations = [AgentOperation::Delegate, AgentOperation::Handoff]
            .into_iter()
            .filter(|operation| {
                tools.iter().any(|tool| {
                    tool.tool_id.is_builtin() && tool.tool_id.native_name() == operation.tool_name()
                })
            })
            .collect::<Vec<_>>();
        self.agent_catalog_for_operations(source, &operations).await
    }

    async fn agent_catalog_for_operations(
        &self,
        source: &ResolvedAgentProfile,
        operations: &[AgentOperation],
    ) -> Result<String, ApplicationError> {
        if operations.is_empty() {
            return Ok(String::new());
        }
        let mut targets = self
            .profile_service
            .list_resolved_profiles_for_discovery(self.tool_registry.catalog())
            .await?;
        targets.sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));

        let mut entries = Vec::new();
        for target in targets {
            let allowed = operations
                .iter()
                .filter(|operation| operation.validate_target(source, &target).is_ok())
                .map(|operation| operation.name())
                .collect::<Vec<_>>();
            if allowed.is_empty() {
                continue;
            }
            let mut entry = format!("- {} [{}]", target.id.as_str(), allowed.join(", "));
            if let Some(description) = target
                .delegation
                .description_for_agents
                .as_deref()
                .or(target.description.as_deref())
                .filter(|description| !description.is_empty())
            {
                entry.push_str(": ");
                entry.push_str(description);
            }
            entries.push(entry);
        }
        if entries.is_empty() {
            return Ok("Available agents:\nNone.".to_string());
        }
        Ok(format!(
            "Available agents:\n{}\n\nUse the listed ID as agentId for the indicated operation.",
            entries.join("\n")
        ))
    }

    pub(super) async fn resolve_and_validate_agent_target(
        &self,
        source: &ResolvedAgentProfile,
        operation: AgentOperation,
        raw_agent_id: &str,
    ) -> Result<ResolvedAgentProfile, DelegationStepError> {
        let Ok(target_id) = AgentProfileId::parse(raw_agent_id) else {
            return Err(self
                .agent_target_error(
                    source,
                    operation,
                    "tool.invalid_arguments",
                    "Invalid agentId. Use an ID from the available agents below.",
                )
                .await);
        };
        let target = match self
            .profile_service
            .resolve_profile(AgentProfileResolveInput {
                profile_id: Some(target_id.as_str()),
                tool_catalog: self.tool_registry.catalog(),
            })
            .await
        {
            Ok(target) => target,
            Err(ApplicationError::NotFound(_)) => {
                return Err(self
                    .agent_target_error(
                        source,
                        operation,
                        "agent.target_profile_not_found",
                        &format!("Agent `{}` is unavailable.", target_id.as_str()),
                    )
                    .await);
            }
            Err(error) => return Err(error.into()),
        };
        if let Err(message) = operation.validate_target(source, &target) {
            return Err(self
                .agent_target_error(source, operation, operation.policy_denied_code(), &message)
                .await);
        }
        Ok(target)
    }

    async fn agent_target_error(
        &self,
        source: &ResolvedAgentProfile,
        operation: AgentOperation,
        code: &'static str,
        message: &str,
    ) -> DelegationStepError {
        // Refresh only when selecting a target fails. The original directory
        // stays in the prepared request, while calls resolve current targets.
        match self
            .agent_catalog_for_operations(source, &[operation])
            .await
        {
            Ok(catalog) => DelegationStepError::model(code, format!("{message}\n\n{catalog}")),
            Err(error) => error.into(),
        }
    }
}
