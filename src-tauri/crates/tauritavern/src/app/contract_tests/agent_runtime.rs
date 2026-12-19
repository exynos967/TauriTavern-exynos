use super::*;
use tt_domain::models::agent::{
    AgentDelegationContinuation, AgentInvocationExitPolicy, AgentInvocationKind,
    AgentInvocationStatus, AgentModelRole, AgentTaskStatus, ROOT_AGENT_INVOCATION_ID,
};

mod delegation;
mod execution;
mod extension_tools;
mod legacy_revision;
mod mcp;
mod model_binding;
mod persist;
mod resume;
mod session;
mod shell;
mod skill_workspace;
mod task_details;

fn allow_profile_tool(allow: &mut Vec<String>, name: &str) {
    let id = format!("builtin:{name}");
    if !allow.iter().any(|tool| tool == &id) {
        allow.push(id);
    }
}

pub(super) fn model_tool_response(tool_calls: Vec<Value>) -> Value {
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": tool_calls,
            }
        }]
    })
}

pub(super) fn model_tool_call(id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": serde_json::to_string(&arguments).expect("serialize tool arguments"),
        }
    })
}

fn message_text_for_role(request: &AgentModelRequest, role: AgentModelRole) -> &str {
    request
        .messages
        .iter()
        .find(|message| message.role == role)
        .and_then(|message| {
            message.parts.iter().find_map(|part| match part {
                AgentModelContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
        })
        .expect("message text for role")
}

#[allow(dead_code)]
async fn wait_for_event(
    fixture: &AgentRuntimeFixture,
    run_id: &str,
    event_type: &str,
    after_seq: u64,
) -> tt_domain::models::agent::AgentRunEvent {
    tokio::time::timeout(AGENT_CONTRACT_ASYNC_TIMEOUT, async {
        loop {
            if let Some(event) = read_agent_events(&fixture.agent_repository, run_id)
                .await
                .into_iter()
                .find(|event| event.seq > after_seq && event.event_type == event_type)
            {
                return event;
            }
        }
    })
    .await
    .expect("expected runtime event")
}
