use std::time::Instant;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::policy::{
    AgentOperation, DelegationStepError, finish_timed_tool, validate_delegation_packet,
};
use crate::errors::ApplicationError;
use crate::services::agent_runtime_service::AgentRuntimeService;
use crate::services::agent_tools::{AgentToolDispatchOutcome, AgentToolEffect};
use tt_domain::models::agent::profile::ResolvedAgentProfile;
use tt_domain::models::agent::{AgentDelegationContinuation, AgentRunEventLevel, AgentToolResult};
use tt_domain::models::tool::ToolInvocation;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentHandoffArgs {
    agent_id: String,
    handoff: Value,
    #[serde(default)]
    pending_task_policy: Option<PendingTaskPolicy>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum PendingTaskPolicy {
    DenyIfPending,
}

impl AgentRuntimeService {
    pub(in crate::services::agent_runtime_service) async fn dispatch_agent_handoff_tool(
        &self,
        run_id: &str,
        invocation_id: &str,
        call: &ToolInvocation,
        args: &Map<String, Value>,
        profile: &ResolvedAgentProfile,
    ) -> Result<AgentToolDispatchOutcome, ApplicationError> {
        let started = Instant::now();
        let result = self
            .run_agent_handoff_tool(run_id, invocation_id, call, args, profile)
            .await;
        finish_timed_tool(call, started, result)
    }

    async fn run_agent_handoff_tool(
        &self,
        run_id: &str,
        invocation_id: &str,
        call: &ToolInvocation,
        args: &Map<String, Value>,
        profile: &ResolvedAgentProfile,
    ) -> Result<(AgentToolResult, AgentToolEffect), DelegationStepError> {
        let args = serde_json::from_value::<AgentHandoffArgs>(Value::Object(args.clone()))
            .map_err(|error| {
                DelegationStepError::invalid_args(format!(
                    "Invalid agent_handoff arguments: {error}"
                ))
            })?;
        validate_handoff_packet(&args.handoff).map_err(DelegationStepError::invalid_args)?;
        let _ = args.pending_task_policy;
        self.event(
            run_id,
            AgentRunEventLevel::Info,
            "agent_handoff_requested",
            json!({
                "sourceInvocationId": invocation_id,
                "targetProfileId": args.agent_id.as_str(),
                "pendingTaskPolicy": "denyIfPending",
            }),
        )
        .await?;

        if !profile.delegation.can_handoff {
            return Err(DelegationStepError::model(
                AgentOperation::Handoff.policy_denied_code(),
                "Handoff is not available to you.",
            ));
        }
        if self.has_pending_child_tasks(run_id, invocation_id).await? {
            return Err(DelegationStepError::model(
                "agent.handoff_pending_tasks",
                "You still have unfinished delegated tasks. Use agent_await before handing off.",
            ));
        }
        if let Err(message) = self.validate_handoff_depth(run_id, profile).await? {
            return Err(DelegationStepError::model(
                "agent.handoff_depth_exhausted",
                message,
            ));
        }

        let target = self
            .resolve_and_validate_agent_target(profile, AgentOperation::Handoff, &args.agent_id)
            .await?;
        let task = self
            .create_handoff_task(
                run_id,
                invocation_id,
                target.id.as_str(),
                call.call_id.as_str(),
                args.handoff,
            )
            .await?;
        self.event(
            run_id,
            AgentRunEventLevel::Info,
            "agent_handoff_accepted",
            json!({
                "taskId": task.id.as_str(),
                "sourceInvocationId": invocation_id,
                "newInvocationId": task.child_invocation_id.as_str(),
                "targetProfileId": task.target_profile_id.as_str(),
                "workspaceKey": task.workspace_key.as_str(),
            }),
        )
        .await?;

        let structured = json!({
            "handoffId": task.id.as_str(),
            "taskId": task.id.as_str(),
            "status": "accepted",
            "agentId": target.id.as_str(),
        });
        Ok((
            AgentToolResult::ok(
                call,
                format!(
                    "Handoff accepted for Agent {}. Your part is complete.",
                    target.id.as_str()
                ),
                structured,
            ),
            AgentToolEffect::HandoffAccepted {
                task_id: task.id,
                new_invocation_id: task.child_invocation_id,
            },
        ))
    }

    async fn validate_handoff_depth(
        &self,
        run_id: &str,
        profile: &ResolvedAgentProfile,
    ) -> Result<Result<(), String>, ApplicationError> {
        let handoff_count = self
            .workspace_repository
            .list_tasks(run_id)
            .await?
            .into_iter()
            .filter(|task| task.continuation == AgentDelegationContinuation::TransferControl)
            .count();
        if handoff_count >= profile.delegation.max_handoff_depth {
            return Ok(Err(format!(
                "The handoff limit ({}) has been reached. Continue with the available tools.",
                profile.delegation.max_handoff_depth
            )));
        }
        Ok(Ok(()))
    }
}

fn validate_handoff_packet(handoff: &Value) -> Result<(), String> {
    validate_delegation_packet(handoff, "handoff", &["title", "reason", "contextSummary"])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::validate_handoff_packet;

    #[test]
    fn handoff_packet_accepts_8000_char_fields() {
        let handoff = json!({
            "title": "Revision pass",
            "objective": "a".repeat(8_000),
            "contextSummary": "Ready for the next stage."
        });

        assert!(validate_handoff_packet(&handoff).is_ok());
    }

    #[test]
    fn handoff_packet_rejects_fields_over_8000_chars() {
        let error = validate_handoff_packet(&json!({
            "title": "Revision pass",
            "objective": "a".repeat(8_001)
        }))
        .expect_err("overlong objective should fail");

        assert_eq!(error, "handoff.objective must be <= 8000 chars");
    }
}
