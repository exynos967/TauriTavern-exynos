use std::time::Instant;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::policy::{
    AgentOperation, DelegationStepError, finish_timed_tool, validate_delegation_packet,
};
use crate::errors::ApplicationError;
use crate::services::agent_runtime_service::{AgentCancelReceiver, AgentRuntimeService};
use crate::services::agent_tools::{AgentToolDispatchOutcome, AgentToolEffect};
use tt_domain::models::agent::profile::ResolvedAgentProfile;
use tt_domain::models::agent::{AgentRunEventLevel, AgentTaskStatus, AgentToolResult};
use tt_domain::models::tool::ToolInvocation;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentDelegateArgs {
    agent_id: String,
    task: Value,
}

impl AgentRuntimeService {
    pub(in crate::services::agent_runtime_service) async fn dispatch_agent_delegate_tool(
        &self,
        run_id: &str,
        invocation_id: &str,
        call: &ToolInvocation,
        args: &Map<String, Value>,
        profile: &ResolvedAgentProfile,
        _cancel: &AgentCancelReceiver,
    ) -> Result<AgentToolDispatchOutcome, ApplicationError> {
        let started = Instant::now();
        let result = self
            .run_agent_delegate_tool(run_id, invocation_id, call, args, profile)
            .await;
        finish_timed_tool(call, started, result)
    }

    async fn run_agent_delegate_tool(
        &self,
        run_id: &str,
        invocation_id: &str,
        call: &ToolInvocation,
        args: &Map<String, Value>,
        profile: &ResolvedAgentProfile,
    ) -> Result<(AgentToolResult, AgentToolEffect), DelegationStepError> {
        let args = serde_json::from_value::<AgentDelegateArgs>(Value::Object(args.clone()))
            .map_err(|error| {
                DelegationStepError::invalid_args(format!(
                    "Invalid agent_delegate arguments: {error}"
                ))
            })?;
        validate_delegate_task_packet(&args.task).map_err(DelegationStepError::invalid_args)?;
        if !profile.delegation.can_delegate {
            return Err(DelegationStepError::model(
                AgentOperation::Delegate.policy_denied_code(),
                "Delegation is not available to you.",
            ));
        }
        let target = self
            .resolve_and_validate_agent_target(profile, AgentOperation::Delegate, &args.agent_id)
            .await?;
        if let Err(message) = self
            .validate_parent_delegate_budget(run_id, invocation_id, profile)
            .await?
        {
            return Err(DelegationStepError::model(
                "agent.delegation_budget_exhausted",
                message,
            ));
        }

        let task = self
            .create_child_task(
                run_id,
                invocation_id,
                target.id.as_str(),
                call.call_id.as_str(),
                args.task,
            )
            .await?;
        self.event(
            run_id,
            AgentRunEventLevel::Info,
            "agent_delegate_started",
            json!({
                "taskId": task.id.as_str(),
                "parentInvocationId": invocation_id,
                "childInvocationId": task.child_invocation_id.as_str(),
                "targetProfileId": task.target_profile_id.as_str(),
                "workspaceKey": task.workspace_key.as_str(),
            }),
        )
        .await?;
        self.active_run_handle(run_id)
            .await?
            .scheduler
            .submit(task.id.clone(), task.child_invocation_id.clone())?;

        let structured = json!({
            "taskId": task.id.as_str(),
            "status": task.status,
            "agentId": target.id.as_str(),
        });
        Ok((
            AgentToolResult::ok(
                call,
                format!(
                    "Started delegated task `{}` with Agent `{}`. You can continue other work and call `agent_await` when you need its result or current status.",
                    structured["taskId"].as_str().unwrap_or(""),
                    target.id.as_str()
                ),
                structured,
            ),
            AgentToolEffect::None,
        ))
    }

    async fn validate_parent_delegate_budget(
        &self,
        run_id: &str,
        invocation_id: &str,
        profile: &ResolvedAgentProfile,
    ) -> Result<Result<(), String>, ApplicationError> {
        let tasks = self.workspace_repository.list_tasks(run_id).await?;
        let owned = tasks
            .iter()
            .filter(|task| task.parent_invocation_id == invocation_id)
            .collect::<Vec<_>>();
        if owned.len() >= profile.delegation.max_invocations_per_run {
            return Ok(Err(format!(
                "You have reached the limit of {} delegated tasks.",
                profile.delegation.max_invocations_per_run
            )));
        }
        let pending = owned
            .iter()
            .filter(|task| {
                matches!(
                    task.status,
                    AgentTaskStatus::Queued | AgentTaskStatus::Running
                )
            })
            .count();
        if pending >= profile.delegation.max_concurrent_invocations {
            return Ok(Err(format!(
                "The limit of {} concurrent delegated tasks has been reached. Wait for a task to finish before starting another.",
                profile.delegation.max_concurrent_invocations
            )));
        }
        Ok(Ok(()))
    }
}

fn validate_delegate_task_packet(task: &Value) -> Result<(), String> {
    validate_delegation_packet(task, "task", &["title"])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::validate_delegate_task_packet;

    #[test]
    fn delegate_task_packet_accepts_missing_title() {
        let task = json!({
            "objective": "Find one concrete improvement.",
            "context": { "draft": "A quiet scene." }
        });

        assert!(validate_delegate_task_packet(&task).is_ok());
    }

    #[test]
    fn delegate_task_packet_requires_objective() {
        let error = validate_delegate_task_packet(&json!({ "title": "Critique" }))
            .expect_err("missing objective should fail");

        assert_eq!(error, "task.objective must be a non-empty string");
    }

    #[test]
    fn delegate_task_packet_rejects_non_string_title_when_provided() {
        let error = validate_delegate_task_packet(&json!({
            "title": { "text": "Critique" },
            "objective": "Find one concrete improvement."
        }))
        .expect_err("non-string title should fail");

        assert_eq!(error, "task.title must be a string when provided");
    }

    #[test]
    fn delegate_task_packet_rejects_fields_over_8000_chars() {
        let error = validate_delegate_task_packet(&json!({
            "title": "Critique",
            "objective": "a".repeat(8_001)
        }))
        .expect_err("overlong objective should fail");

        assert_eq!(error, "task.objective must be <= 8000 chars");
    }
}
