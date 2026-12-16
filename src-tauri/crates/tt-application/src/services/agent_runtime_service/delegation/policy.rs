use std::time::Instant;

use serde_json::Value;

use crate::errors::ApplicationError;
use crate::services::agent_profile_service::{
    profile_model_requires_configuration, validate_chat_profile,
};
use crate::services::agent_tools::{
    AGENT_DELEGATE, AGENT_HANDOFF, AgentToolDispatchOutcome, AgentToolEffect, ToolStepError,
};
use tt_domain::models::agent::profile::ResolvedAgentProfile;
use tt_domain::models::agent::{AgentInvocationExitPolicy, AgentRunPresentation, AgentToolResult};
use tt_domain::models::tool::ToolInvocation;

const MAX_DELEGATION_PACKET_FIELD_CHARS: usize = 8_000;

pub(super) type DelegationStepError = ToolStepError;

pub(super) fn finish_timed_tool(
    call: &ToolInvocation,
    started: Instant,
    result: Result<(AgentToolResult, AgentToolEffect), DelegationStepError>,
) -> Result<AgentToolDispatchOutcome, ApplicationError> {
    let elapsed_ms = started.elapsed().as_millis();
    match result {
        Ok((result, effect)) => Ok(AgentToolDispatchOutcome::new(result, effect, elapsed_ms)),
        Err(DelegationStepError::Model { code, message }) => Ok(AgentToolDispatchOutcome::error(
            call, code, &message, elapsed_ms,
        )),
        Err(DelegationStepError::Fatal(error)) => Err(error),
    }
}

pub(super) fn validate_delegation_packet(
    packet: &Value,
    root_name: &str,
    optional_keys: &[&str],
) -> Result<(), String> {
    let object = packet
        .as_object()
        .ok_or_else(|| format!("{root_name} must be an object"))?;
    let objective = object
        .get("objective")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{root_name}.objective must be a non-empty string"))?;
    validate_packet_string_len(objective, root_name, "objective")?;
    for &key in optional_keys {
        let Some(value) = object.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        let value = value
            .as_str()
            .ok_or_else(|| format!("{root_name}.{key} must be a string when provided"))?
            .trim();
        if !value.is_empty() {
            validate_packet_string_len(value, root_name, key)?;
        }
    }
    Ok(())
}

fn validate_packet_string_len(value: &str, root_name: &str, key: &str) -> Result<(), String> {
    if value.len() > MAX_DELEGATION_PACKET_FIELD_CHARS {
        return Err(format!(
            "{root_name}.{key} must be <= {MAX_DELEGATION_PACKET_FIELD_CHARS} chars"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum AgentOperation {
    Delegate,
    Handoff,
}

impl AgentOperation {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Delegate => "delegate",
            Self::Handoff => "handoff",
        }
    }

    pub(super) fn tool_name(self) -> &'static str {
        match self {
            Self::Delegate => AGENT_DELEGATE,
            Self::Handoff => AGENT_HANDOFF,
        }
    }

    pub(super) fn policy_denied_code(self) -> &'static str {
        match self {
            Self::Delegate => "agent.delegation_policy_denied",
            Self::Handoff => "agent.handoff_policy_denied",
        }
    }

    pub(super) fn validate_target(
        self,
        source: &ResolvedAgentProfile,
        target: &ResolvedAgentProfile,
    ) -> Result<(), String> {
        let id = target.id.as_str();
        if !target.delegation.callable
            || !target
                .delegation
                .allowed_callers
                .iter()
                .any(|caller| caller == "*" || caller == source.id.as_str())
        {
            return Err(format!("Agent `{id}` is not available to you."));
        }
        match self {
            Self::Delegate if !target.delegation.allow_as_subagent => {
                return Err(format!("Agent `{id}` does not accept delegated tasks."));
            }
            Self::Handoff if !target.delegation.allow_as_handoff_target => {
                return Err(format!("Agent `{id}` does not accept handoffs."));
            }
            _ => {}
        }
        if profile_model_requires_configuration(target) {
            return Err(format!("Agent `{id}` has no model configured."));
        }
        let (exit_policy, presentation) = match self {
            Self::Delegate => (
                AgentInvocationExitPolicy::TaskReturnRequired,
                AgentRunPresentation::Background,
            ),
            Self::Handoff => (
                AgentInvocationExitPolicy::RunFinishAllowed,
                target.run.presentation,
            ),
        };
        validate_chat_profile(target, exit_policy, presentation)
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}
