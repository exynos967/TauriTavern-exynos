use std::collections::{HashMap, hash_map::Entry};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use tauri::ipc::Channel;
use tokio::sync::{oneshot, watch};
use tt_contracts::extension_tools::{
    ExtensionTool, ExtensionToolCall, ExtensionToolDefinition, ExtensionToolEvent,
    ExtensionToolReply,
};
use tt_domain::{errors::DomainError, models::tool::ToolId};
use tt_ports::extension_tools::ExtensionTools;

const CALL_TIMEOUT: Duration = Duration::from_secs(60);

struct Registration {
    tool: ExtensionTool,
    channel: Channel<ExtensionToolEvent>,
    owner: String,
}

struct PendingCall {
    owner: String,
    tool_id: ToolId,
    sender: oneshot::Sender<ExtensionToolReply>,
}

#[derive(Default)]
struct BridgeState {
    tools: HashMap<ToolId, Registration>,
    pending: HashMap<String, PendingCall>,
}

/// Page-owned callbacks and their outstanding IPC receipts. Tool policy stays in application.
#[derive(Default)]
pub(crate) struct AgentExtensionTools {
    state: Mutex<BridgeState>,
}

impl AgentExtensionTools {
    pub(crate) fn register(
        &self,
        owner: &str,
        definition: ExtensionToolDefinition,
        channel: Channel<ExtensionToolEvent>,
    ) -> Result<ToolId, DomainError> {
        let tool = definition.into_tool()?;
        let id = tool.descriptor.id.clone();
        let mut state = self.state.lock().expect("extension tool bridge poisoned");
        match state.tools.entry(id.clone()) {
            Entry::Occupied(_) => Err(DomainError::Conflict(format!(
                "extension.tool_already_registered: `{id}` is already registered"
            ))),
            Entry::Vacant(entry) => {
                entry.insert(Registration {
                    tool,
                    channel,
                    owner: owner.to_owned(),
                });
                Ok(id)
            }
        }
    }

    pub(crate) fn set_enabled(
        &self,
        owner: &str,
        tool_id: &ToolId,
        enabled: bool,
    ) -> Result<(), DomainError> {
        let mut state = self.state.lock().expect("extension tool bridge poisoned");
        let registration = state
            .tools
            .get_mut(tool_id)
            .filter(|registration| registration.owner == owner)
            .ok_or_else(|| {
                DomainError::NotFound(format!(
                    "extension.tool_not_registered: `{tool_id}` is not registered by this page"
                ))
            })?;
        registration.tool.enabled = enabled;
        Ok(())
    }

    pub(crate) fn unregister(&self, owner: &str, tool_id: &ToolId) -> Result<bool, DomainError> {
        let removed = {
            let mut state = self.state.lock().expect("extension tool bridge poisoned");
            match state.tools.get(tool_id) {
                None => return Ok(false),
                Some(reg) if reg.owner != owner => {
                    return Err(DomainError::InvalidData(format!(
                        "extension.tool_not_owned: `{tool_id}` is owned by another page"
                    )));
                }
                Some(_) => {
                    state
                        .pending
                        .retain(|_, p| p.owner != owner || &p.tool_id != tool_id);
                    state.tools.remove(tool_id)
                }
            }
        };
        // Dropping a Channel can also dispatch to the WebView.
        drop(removed);
        Ok(true)
    }

    pub(crate) fn resolve(
        &self,
        owner: &str,
        request_id: &str,
        result: ExtensionToolReply,
    ) -> bool {
        let mut state = self.state.lock().expect("extension tool bridge poisoned");
        if !state
            .pending
            .get(request_id)
            .is_some_and(|pending| pending.owner == owner)
        {
            return false;
        }
        state
            .pending
            .remove(request_id)
            .expect("pending call checked under the same lock")
            .sender
            .send(result)
            .is_ok()
    }

    pub(crate) fn clear_page(&self, owner: &str) {
        let removed = {
            let mut state = self.state.lock().expect("extension tool bridge poisoned");
            state.pending.retain(|_, pending| pending.owner != owner);
            state
                .tools
                .extract_if(|_, registration| registration.owner == owner)
                .collect::<Vec<_>>()
        };
        // Dropping a Channel can also dispatch to the WebView.
        drop(removed);
    }
}

#[async_trait]
impl ExtensionTools for AgentExtensionTools {
    fn list(&self) -> Result<Vec<ExtensionTool>, DomainError> {
        let state = self.state.lock().expect("extension tool bridge poisoned");
        Ok(state
            .tools
            .values()
            .map(|entry| entry.tool.clone())
            .collect())
    }

    async fn call(
        &self,
        call: ExtensionToolCall,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<ExtensionToolReply, DomainError> {
        if *cancel.borrow() {
            return Err(DomainError::cancelled(
                "Extension tool call cancelled before dispatch",
            ));
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        let channel = {
            let mut state = self.state.lock().expect("extension tool bridge poisoned");
            let Some(registration) = state
                .tools
                .get(&call.tool_id)
                .filter(|entry| entry.tool.enabled)
            else {
                return Ok(ExtensionToolReply::Error {
                    message: "This tool is currently unavailable. No action was taken.".into(),
                });
            };
            let channel = registration.channel.clone();
            let owner = registration.owner.clone();
            state.pending.insert(
                request_id.clone(),
                PendingCall {
                    owner,
                    tool_id: call.tool_id.clone(),
                    sender,
                },
            );
            channel
        };

        // Channel::send can block on native dispatch and does not confirm JS execution.
        if let Err(error) = channel.send(ExtensionToolEvent::Call {
            request_id: request_id.clone(),
            call,
        }) {
            self.state
                .lock()
                .expect("extension tool bridge poisoned")
                .pending
                .remove(&request_id);
            return Err(DomainError::InternalError(format!(
                "extension.tool_dispatch_failed: {error}"
            )));
        }

        let (result, abort_frontend) = tokio::select! {
            receipt = receiver => (receipt.map_err(|_| DomainError::InternalError(
                "extension.tool_disconnected: the page closed before confirming the tool result; the operation may have executed".into(),
            )), false),
            _ = cancel.wait_for(|cancelled| *cancelled) => (Err(DomainError::cancelled(
                "Extension tool call cancelled; already performed operations are not rolled back",
            )), true),
            _ = tokio::time::sleep(CALL_TIMEOUT) => (Ok(ExtensionToolReply::Error {
                message: "extension.tool_timeout: no tool result was received within 60 seconds. Cancellation was requested, but the operation may have partially completed or may still be running. Inspect the affected state before retrying, or choose another approach.".into(),
            }), true),
        };
        self.state
            .lock()
            .expect("extension tool bridge poisoned")
            .pending
            .remove(&request_id);
        if abort_frontend
            && let Err(error) = channel.send(ExtensionToolEvent::Cancel { request_id })
        {
            tracing::warn!("Failed to deliver extension tool cancellation: {error}");
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use tauri::ipc::InvokeResponseBody;
    use tokio::sync::mpsc;
    use tt_contracts::extension_tools::ExtensionToolTarget;
    use tt_domain::models::tool::AgentToolScope;

    use super::*;

    fn register_tool(
        bridge: &AgentExtensionTools,
        owner: &str,
        name: &str,
    ) -> (ToolId, mpsc::UnboundedReceiver<Value>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let channel = Channel::new(move |body| {
            let InvokeResponseBody::Json(body) = body else {
                panic!("expected JSON")
            };
            sender.send(serde_json::from_str(&body).unwrap()).unwrap();
            Ok(())
        });
        let id = bridge
            .register(
                owner,
                ExtensionToolDefinition {
                    returns_images: false,
                    extension_id: "example".into(),
                    name: name.into(),
                    description: "Inspect application state".into(),
                    input_schema: json!({"type": "object"}),
                    contexts: vec![AgentToolScope::Session],
                    enabled: true,
                },
                channel,
            )
            .unwrap();
        (id, receiver)
    }

    fn tool_call(tool_id: ToolId) -> ExtensionToolCall {
        ExtensionToolCall {
            tool_id,
            run_id: "run".into(),
            invocation_id: "invocation".into(),
            call_id: "call".into(),
            target: ExtensionToolTarget::Session {
                session_id: "session".into(),
            },
            arguments: serde_json::Map::new(),
        }
    }

    fn spawn_call(
        bridge: &Arc<AgentExtensionTools>,
        tool_id: ToolId,
    ) -> (
        watch::Sender<bool>,
        tokio::task::JoinHandle<Result<ExtensionToolReply, DomainError>>,
    ) {
        let (cancel, rx) = watch::channel(false);
        let bridge = bridge.clone();
        let task = tokio::spawn(async move { bridge.call(tool_call(tool_id), rx).await });
        (cancel, task)
    }

    fn null_reply() -> ExtensionToolReply {
        ExtensionToolReply::Value {
            value: Value::Null,
            images: vec![],
        }
    }

    #[tokio::test]
    async fn receipts_are_page_owned_and_reload_disconnects_pending_calls() {
        let bridge = Arc::new(AgentExtensionTools::default());
        let (tool_id, mut events) = register_tool(&bridge, "main", "inspect");
        let (_cancel, task) = spawn_call(&bridge, tool_id.clone());
        let event = events.recv().await.unwrap();
        let request_id = event["requestId"].as_str().unwrap();
        let reply = null_reply();
        assert!(!bridge.resolve("other", request_id, reply.clone()));
        assert!(bridge.resolve("main", request_id, reply.clone()));
        task.await
            .unwrap()
            .expect("accepted receipt should complete the call");
        assert!(!bridge.resolve("main", request_id, reply));

        let (_cancel, task) = spawn_call(&bridge, tool_id);
        let event = events.recv().await.unwrap();
        bridge.clear_page("main");
        assert!(
            matches!(task.await.unwrap(), Err(DomainError::InternalError(message)) if message.contains("extension.tool_disconnected"))
        );
        assert!(bridge.list().unwrap().is_empty());
        assert!(!bridge.resolve("main", event["requestId"].as_str().unwrap(), null_reply()));
    }

    #[tokio::test]
    async fn unregister_frees_tool_id_for_same_owner_remount_and_rejects_foreign_owner() {
        let bridge = Arc::new(AgentExtensionTools::default());
        let (tool_id, mut events) = register_tool(&bridge, "main", "inspect");
        let (keep_id, mut keep_events) = register_tool(&bridge, "main", "keep");

        assert!(matches!(
            bridge.unregister("other", &tool_id),
            Err(DomainError::InvalidData(msg)) if msg.contains("extension.tool_not_owned")
        ));
        assert_eq!(bridge.list().unwrap().len(), 2);

        let (_c1, inspect_task) = spawn_call(&bridge, tool_id.clone());
        let (_c2, keep_task) = spawn_call(&bridge, keep_id.clone());
        let _inspect_evt = events.recv().await.unwrap();
        let keep_evt = keep_events.recv().await.unwrap();

        assert!(bridge.unregister("main", &tool_id).unwrap());
        assert!(matches!(
            inspect_task.await.unwrap(),
            Err(DomainError::InternalError(msg)) if msg.contains("extension.tool_disconnected")
        ));
        assert_eq!(
            bridge
                .list()
                .unwrap()
                .iter()
                .map(|t| &t.descriptor.id)
                .collect::<Vec<_>>(),
            vec![&keep_id]
        );
        let req_id = keep_evt["requestId"].as_str().unwrap();
        assert!(bridge.resolve("main", req_id, null_reply()));
        keep_task.await.unwrap().expect("sibling call succeeds");
        assert!(!bridge.unregister("main", &tool_id).unwrap());

        let (remounted, _fresh_events) = register_tool(&bridge, "main", "inspect");
        assert_eq!(remounted, tool_id);
        assert_eq!(bridge.list().unwrap().len(), 2);
    }
}
