use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use reqwest::header::HeaderName;
use reqwest::{Client, StatusCode, Url};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tt_contracts::observability::RequestTransportDto;

use tt_adapter_http::upstream;
use tt_domain::errors::DomainError;
use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
use tt_ports::repositories::chat_completion_repository::{
    CHAT_COMPLETION_PROVIDER_STATE_FIELD, ChatCompletionApiConfig,
    ChatCompletionRepositoryGenerateResponse, ChatCompletionStreamDelta, GenerationCall,
    OPENAI_RESPONSES_WEBSOCKET_TRANSPORT,
};

use super::{GenerationRequest, HttpChatCompletionRepository, OpenAiChunkEmitter};
use super::{normalizers, openai};
use crate::provider_request::ProviderRequest;
use crate::provider_response::{self, log_upstream_body_parse_failure, read_upstream_json_body};

type ResponsesWsStream = tokio_tungstenite::WebSocketStream<reqwest::Upgraded>;

const OPERATION_GENERATE_STREAM_HTTP: &str = "generate_stream_http";
const OPERATION_GENERATE_PERSISTENT_WS: &str = "generate_persistent_ws";

const MAX_WS_SESSIONS: usize = 8;
const WS_SESSION_IDLE_TTL: Duration = Duration::from_secs(10 * 60);

struct PooledWsSession {
    session: Arc<Mutex<ResponsesWsSession>>,
    last_used: Instant,
}

#[derive(Default)]
pub(super) struct ResponsesWsSessionPool {
    sessions: Mutex<HashMap<String, PooledWsSession>>,
}

struct ResponsesWsSession {
    handshake: ProviderRequest,
    transport_revision: u64,
    socket: ResponsesWsStream,
}

impl ResponsesWsSessionPool {
    /// Reuse requires the same handshake and transport revision.
    async fn session(
        &self,
        repository: &HttpChatCompletionRepository,
        config: &ChatCompletionApiConfig,
        session_id: &str,
        handshake: ProviderRequest,
    ) -> Result<Arc<Mutex<ResponsesWsSession>>, DomainError> {
        let (client, transport_revision) = repository.websocket_client(config)?;
        let (open, evicted) = {
            let mut sessions = self.sessions.lock().await;
            let mut evicted = Vec::new();
            sessions.retain(|id, entry| {
                let keep = id == session_id || entry.last_used.elapsed() < WS_SESSION_IDLE_TTL;
                if !keep {
                    evicted.push(Arc::clone(&entry.session));
                }
                keep
            });
            let open = sessions.get_mut(session_id).map(|entry| {
                entry.last_used = Instant::now();
                Arc::clone(&entry.session)
            });
            (open, evicted)
        };
        for stale in evicted {
            let _ = stale.lock().await.close().await;
        }
        if let Some(session) = open {
            let reusable = {
                let session = session.lock().await;
                session.handshake == handshake && session.transport_revision == transport_revision
            };
            if reusable {
                return Ok(session);
            }
        }

        let socket = connect_responses_ws(client, handshake.clone()).await?;
        let session = Arc::new(Mutex::new(ResponsesWsSession {
            handshake,
            transport_revision,
            socket,
        }));
        let evicted = {
            let mut sessions = self.sessions.lock().await;
            let mut evicted = Vec::new();
            while sessions.len() >= MAX_WS_SESSIONS && !sessions.contains_key(session_id) {
                let Some(oldest_id) = sessions
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(id, _)| id.clone())
                else {
                    break;
                };
                if let Some(removed) = sessions.remove(&oldest_id) {
                    evicted.push(removed.session);
                }
            }
            if let Some(previous) = sessions.insert(
                session_id.to_string(),
                PooledWsSession {
                    session: session.clone(),
                    last_used: Instant::now(),
                },
            ) {
                evicted.push(previous.session);
            }
            evicted
        };
        for stale in evicted {
            let _ = stale.lock().await.close().await;
        }
        Ok(session)
    }

    pub(super) async fn close(&self, session_id: &str) {
        let entry = self.sessions.lock().await.remove(session_id);
        if let Some(entry) = entry {
            let close_result = entry.session.lock().await.close().await;
            if let Err(error) = close_result {
                tracing::warn!(
                    session_id,
                    error = %error,
                    "Failed to close OpenAI Responses WebSocket session"
                );
            }
        }
    }
}

struct ObservedFunctionCall {
    tool_call_index: usize,
    name: String,
}

/// Unified event processor for OpenAI Responses HTTP SSE (chat stream & agent delta
/// stream) and persistent WebSocket sessions.
struct ResponsesStreamProcessor {
    chunks: OpenAiChunkEmitter,
    saw_tool_call: bool,
    done_sent: bool,
    observed_calls: HashMap<usize, ObservedFunctionCall>,
}

impl ResponsesStreamProcessor {
    fn for_chat_stream(model: String) -> Self {
        Self {
            chunks: OpenAiChunkEmitter::new("openai-responses-stream", model),
            saw_tool_call: false,
            done_sent: false,
            observed_calls: HashMap::new(),
        }
    }

    fn for_agent_deltas() -> Self {
        Self::for_chat_stream(String::new())
    }

    /// Process one Responses event. Returns the terminal response JSON on `response.completed` / `response.done`.
    fn handle_event(
        &mut self,
        event: &Value,
        sender: Option<&GenerationStreamSender>,
        on_delta: Option<&mut dyn FnMut(ChatCompletionStreamDelta)>,
    ) -> Result<Option<Value>, DomainError> {
        if sender.is_some() && self.done_sent {
            return Ok(None);
        }

        if let Some(response) = terminal_response_from_event(event)? {
            if let Some(sender) = sender {
                let finish_reason = if self.saw_tool_call {
                    "tool_calls"
                } else {
                    "stop"
                };
                let usage = normalizers::map_openai_responses_usage(response.get("usage"));
                self.chunks
                    .send(sender, json!({}), Some(finish_reason), usage);
                let _ = sender.send("[DONE]".to_string());
                self.done_sent = true;
            }
            return Ok(Some(response.clone()));
        }

        if let Some(response_id) = event
            .get("response_id")
            .and_then(Value::as_str)
            .or_else(|| event.pointer("/response/id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            self.chunks.set_id(response_id.to_string());
        }

        match event.get("type").and_then(Value::as_str) {
            Some(
                "response.output_text.delta" | "response.text.delta" | "response.refusal.delta",
            ) => {
                if let Some(on_delta) = on_delta {
                    let text = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid_responses_stream("text delta is missing"))?;
                    if !text.is_empty() {
                        on_delta(ChatCompletionStreamDelta::Text {
                            text: text.to_string(),
                        });
                    }
                }
                if let Some(sender) = sender
                    && let Some(delta) = event.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.chunks.send_delta(sender, json!({ "content": delta }));
                }
            }
            Some(
                "response.reasoning_text.delta"
                | "response.reasoning_summary_text.delta"
                | "response.reasoning.delta",
            ) => {
                if let Some(on_delta) = on_delta {
                    let text = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid_responses_stream("reasoning delta is missing"))?;
                    if !text.is_empty() {
                        on_delta(ChatCompletionStreamDelta::Reasoning {
                            text: text.to_string(),
                        });
                    }
                }
                if let Some(sender) = sender
                    && let Some(delta) = event.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.chunks
                        .send_delta(sender, json!({ "reasoning_content": delta }));
                }
            }
            Some("response.output_item.added") if on_delta.is_some() => {
                let item = event
                    .get("item")
                    .and_then(Value::as_object)
                    .ok_or_else(|| invalid_responses_stream("output item is missing"))?;
                if item.get("type").and_then(Value::as_str) != Some("function_call") {
                    return Ok(None);
                }
                let output_index = response_output_index(event)?;
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| invalid_responses_stream("function call name is missing"))?;
                let tool_call_index = self.observed_calls.len();
                self.observed_calls.insert(
                    output_index,
                    ObservedFunctionCall {
                        tool_call_index,
                        name: name.to_string(),
                    },
                );
                if let Some(on_delta) = on_delta {
                    on_delta(ChatCompletionStreamDelta::ToolCall {
                        tool_call_index,
                        name: name.to_string(),
                        arguments_fragment: String::new(),
                    });
                }
            }
            Some("response.function_call_arguments.delta") if on_delta.is_some() => {
                let output_index = response_output_index(event)?;
                let call = self.observed_calls.get(&output_index).ok_or_else(|| {
                    invalid_responses_stream(format!(
                        "arguments arrived before function call output index {output_index}"
                    ))
                })?;
                let fragment = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_responses_stream("arguments delta is missing"))?;
                if !fragment.is_empty()
                    && let Some(on_delta) = on_delta
                {
                    on_delta(ChatCompletionStreamDelta::ToolCall {
                        tool_call_index: call.tool_call_index,
                        name: call.name.clone(),
                        arguments_fragment: fragment.to_string(),
                    });
                }
            }
            Some("response.output_item.done") if sender.is_some() => {
                let Some(item) = event.get("item").and_then(Value::as_object) else {
                    return Ok(None);
                };
                if item.get("type").and_then(Value::as_str) != Some("function_call") {
                    return Ok(None);
                }
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                let (Some(call_id), Some(name), Some(sender)) = (call_id, name, sender) else {
                    return Ok(None);
                };

                self.saw_tool_call = true;
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;

                self.chunks.send_delta(
                    sender,
                    json!({
                        "tool_calls": [{
                            "index": output_index,
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": arguments
                            }
                        }]
                    }),
                );
            }
            _ => {}
        }

        Ok(None)
    }

    fn ensure_completed(&self, cancelled: bool) -> Result<(), DomainError> {
        if self.done_sent || cancelled {
            return Ok(());
        }

        Err(DomainError::transient(
            "OpenAI Responses stream closed before response.completed".to_string(),
        ))
    }
}

pub(super) fn generation_request<'a>(
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &'a Value,
    call: GenerationCall,
) -> Result<GenerationRequest<'a>, DomainError> {
    routed_request(config, endpoint_path, payload, call).map(|(_, request)| request)
}

/// WebSocket descriptions pair upgrade headers with the `response.create` message.
/// `GenerateStream` always uses HTTP.
fn routed_request<'a>(
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &'a Value,
    call: GenerationCall,
) -> Result<(Option<String>, GenerationRequest<'a>), DomainError> {
    let session_id = match call {
        GenerationCall::GenerateStream => None,
        GenerationCall::Generate | GenerationCall::GenerateWithDeltas => {
            provider_session_id(payload)?
        }
    };
    let request = if session_id.is_some() {
        GenerationRequest {
            transport: RequestTransportDto::Websocket,
            head: ws_upgrade_request(config, endpoint_path)?,
            body: Cow::Owned(response_create_event(payload)?),
        }
    } else {
        GenerationRequest::http(
            openai::request_head(config, endpoint_path, call.is_stream())?,
            http_body(payload)?,
        )
    };
    Ok((session_id, request))
}

pub(super) async fn generate(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
    provider_name: &str,
) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
    let (session_id, request) =
        routed_request(config, endpoint_path, payload, GenerationCall::Generate)?;
    if let Some(session_id) = session_id {
        return generate_on_session(repository, config, &session_id, request, None).await;
    }

    let response = repository
        .send_generation(config, request, false, provider_name)
        .await?;
    let body = read_upstream_json_body(provider_name, "generate", response).await?;
    validate_terminal_response(&body)?;

    Ok(normalizers::normalize_openai_responses_response(body))
}

pub(super) async fn generate_with_deltas(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
    provider_name: &str,
    on_delta: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
    let (session_id, request) = routed_request(
        config,
        endpoint_path,
        payload,
        GenerationCall::GenerateWithDeltas,
    )?;
    if let Some(session_id) = session_id {
        return generate_on_session(repository, config, &session_id, request, Some(on_delta)).await;
    }

    let response = repository
        .send_generation(config, request, true, provider_name)
        .await?;
    let mut processor = ResponsesStreamProcessor::for_agent_deltas();
    let mut completed_response = None;

    provider_response::consume_sse_response(provider_name, response, |payload| {
        if payload == b"[DONE]" {
            return Ok(());
        }
        let event = parse_event(
            payload,
            OPERATION_GENERATE_STREAM_HTTP,
            StatusCode::OK,
            "text/event-stream",
            "stream",
            DomainError::InternalError,
        )?;
        if let Some(response) = processor.handle_event(&event, None, Some(on_delta))? {
            completed_response = Some(response);
        }
        Ok(())
    })
    .await?;

    let response = completed_response.ok_or_else(|| {
        DomainError::transient(
            "OpenAI Responses stream closed before response.completed".to_string(),
        )
    })?;
    Ok(normalizers::normalize_openai_responses_response(response))
}

pub(super) async fn generate_stream(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
    provider_name: &str,
    sender: GenerationStreamSender,
    cancel: GenerationCancelReceiver,
) -> Result<(), DomainError> {
    let (_, request) = routed_request(
        config,
        endpoint_path,
        payload,
        GenerationCall::GenerateStream,
    )?;
    let response = repository
        .send_generation(config, request, true, provider_name)
        .await?;

    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut processor = ResponsesStreamProcessor::for_chat_stream(model);
    let cancelled = cancel.clone();

    provider_response::consume_sse_until_cancelled(provider_name, response, cancel, |payload| {
        if payload == b"[DONE]" {
            return Ok(());
        }
        let event = parse_event(
            payload,
            OPERATION_GENERATE_STREAM_HTTP,
            StatusCode::OK,
            "text/event-stream",
            "stream",
            DomainError::InternalError,
        )?;
        processor.handle_event(&event, Some(&sender), None)?;
        Ok(())
    })
    .await?;

    let was_cancelled = *cancelled.borrow();
    processor.ensure_completed(was_cancelled)
}

async fn generate_on_session(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    session_id: &str,
    request: GenerationRequest<'_>,
    on_delta: Option<&mut (dyn FnMut(ChatCompletionStreamDelta) + Send)>,
) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
    let pool = &repository.openai_responses_ws_sessions;
    let session = pool
        .session(repository, config, session_id, request.head)
        .await?;
    let result = {
        let mut session = session.lock().await;
        session.generate(&request.body, on_delta).await
    };

    match result {
        Ok(response) => Ok(normalizers::normalize_openai_responses_response(response)),
        Err(error) => {
            pool.close(session_id).await;
            Err(error)
        }
    }
}

impl ResponsesWsSession {
    async fn close(&mut self) -> Result<(), DomainError> {
        self.socket.close(None).await.map_err(|error| {
            DomainError::InternalError(format!("OpenAI Responses WebSocket close failed: {error}"))
        })
    }

    async fn generate(
        &mut self,
        event: &Value,
        mut on_delta: Option<&mut (dyn FnMut(ChatCompletionStreamDelta) + Send)>,
    ) -> Result<Value, DomainError> {
        self.socket
            .send(Message::Text(event.to_string().into()))
            .await
            .map_err(|error| {
                DomainError::transient(format!("OpenAI Responses WebSocket send failed: {error}"))
            })?;

        let mut processor = ResponsesStreamProcessor::for_agent_deltas();
        loop {
            let Some(message) = self.socket.next().await else {
                return Err(DomainError::transient(
                    "OpenAI Responses WebSocket closed before response.completed".to_string(),
                ));
            };
            let message = message.map_err(|error| {
                DomainError::transient(format!("OpenAI Responses WebSocket read failed: {error}"))
            })?;

            let event = match message {
                Message::Text(text) => Some(parse_event(
                    text.as_str().as_bytes(),
                    OPERATION_GENERATE_PERSISTENT_WS,
                    StatusCode::SWITCHING_PROTOCOLS,
                    "application/json",
                    "WebSocket",
                    DomainError::transient,
                )?),
                Message::Binary(bytes) => Some(parse_event(
                    bytes.as_ref(),
                    OPERATION_GENERATE_PERSISTENT_WS,
                    StatusCode::SWITCHING_PROTOCOLS,
                    "application/json",
                    "WebSocket",
                    DomainError::transient,
                )?),
                Message::Ping(bytes) => {
                    self.socket
                        .send(Message::Pong(bytes))
                        .await
                        .map_err(|error| {
                            DomainError::transient(format!(
                                "OpenAI Responses WebSocket pong failed: {error}"
                            ))
                        })?;
                    None
                }
                Message::Close(frame) => {
                    return Err(DomainError::transient(format!(
                        "OpenAI Responses WebSocket closed before response.completed: {frame:?}"
                    )));
                }
                Message::Pong(_) | Message::Frame(_) => None,
            };
            let Some(event) = event else {
                continue;
            };

            let delta_cb: Option<&mut dyn FnMut(ChatCompletionStreamDelta)> =
                match on_delta.as_deref_mut() {
                    Some(cb) => Some(cb),
                    None => None,
                };
            if let Some(response) = processor.handle_event(&event, None, delta_cb)? {
                return Ok(response);
            }
        }
    }
}

async fn connect_responses_ws(
    client: Client,
    mut handshake: ProviderRequest,
) -> Result<ResponsesWsStream, DomainError> {
    let key = generate_key();
    handshake.header("sec-websocket-key", &key)?;
    let response = handshake
        .with_client(&client)
        .send()
        .await
        .map_err(upstream::request_failure)?;

    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Err(provider_response::map_error_response(
            "OpenAI Responses WebSocket",
            response,
            "OpenAI Responses WebSocket upgrade failed",
        )
        .await);
    }
    verify_ws_upgrade_response(&response, &key)?;

    let upgraded = response.upgrade().await.map_err(|error| {
        DomainError::transient(format!(
            "OpenAI Responses WebSocket upgrade failed: {error}"
        ))
    })?;
    Ok(tokio_tungstenite::WebSocketStream::from_raw_socket(upgraded, Role::Client, None).await)
}

/// The handshake without its `Sec-WebSocket-Key`, which every connection draws anew.
fn ws_upgrade_request(
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
) -> Result<ProviderRequest, DomainError> {
    let mut request =
        ProviderRequest::get(responses_ws_upgrade_url(&config.base_url, endpoint_path)?);
    openai::apply_headers(&mut request, config)?;
    request.header("connection", "Upgrade")?;
    request.header("upgrade", "websocket")?;
    request.header("sec-websocket-version", "13")?;
    Ok(request)
}

fn verify_ws_upgrade_response(response: &reqwest::Response, key: &str) -> Result<(), DomainError> {
    let expected = derive_accept_key(key.as_bytes());
    let accept = response
        .headers()
        .get(HeaderName::from_static("sec-websocket-accept"))
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .ok_or_else(|| {
            DomainError::InternalError(
                "OpenAI Responses WebSocket upgrade missing Sec-WebSocket-Accept".to_string(),
            )
        })?;

    if accept != expected {
        return Err(DomainError::InternalError(
            "OpenAI Responses WebSocket upgrade returned invalid Sec-WebSocket-Accept".to_string(),
        ));
    }

    Ok(())
}

fn responses_ws_upgrade_url(base_url: &str, endpoint_path: &str) -> Result<Url, DomainError> {
    let mut url = HttpChatCompletionRepository::build_url(base_url, endpoint_path)?;
    let scheme = match url.scheme() {
        "https" | "http" => return Ok(url),
        "wss" => "https",
        "ws" => "http",
        other => {
            return Err(DomainError::InvalidData(format!(
                "OpenAI Responses WebSocket URL must use http, https, ws, or wss scheme: {other}"
            )));
        }
    };
    url.set_scheme(scheme).map_err(|_| {
        DomainError::InvalidData(format!("Invalid OpenAI Responses WebSocket URL {url}"))
    })?;
    Ok(url)
}

fn response_create_event(payload: &Value) -> Result<Value, DomainError> {
    let mut event = websocket_response_payload(payload)?;
    event.insert(
        "type".to_string(),
        Value::String("response.create".to_string()),
    );
    Ok(Value::Object(event))
}

fn websocket_response_payload(
    payload: &Value,
) -> Result<serde_json::Map<String, Value>, DomainError> {
    let object = payload.as_object().ok_or_else(|| {
        DomainError::InvalidData("OpenAI Responses payload must be an object".to_string())
    })?;
    let mut response = object.clone();
    response.remove("stream");
    response.remove("background");
    response.remove(CHAT_COMPLETION_PROVIDER_STATE_FIELD);
    Ok(response)
}

fn http_body(payload: &Value) -> Result<Cow<'_, Value>, DomainError> {
    let fields = payload.as_object().ok_or_else(|| {
        DomainError::InvalidData("OpenAI Responses payload must be an object".to_string())
    })?;
    if !fields.contains_key(CHAT_COMPLETION_PROVIDER_STATE_FIELD) {
        return Ok(Cow::Borrowed(payload));
    }

    let mut fields = fields.clone();
    fields.remove(CHAT_COMPLETION_PROVIDER_STATE_FIELD);
    Ok(Cow::Owned(Value::Object(fields)))
}

fn provider_session_id(payload: &Value) -> Result<Option<String>, DomainError> {
    let Some(provider_state) = payload.get(CHAT_COMPLETION_PROVIDER_STATE_FIELD) else {
        return Ok(None);
    };
    match provider_state.get("transport").and_then(Value::as_str) {
        None => return Ok(None),
        Some(OPENAI_RESPONSES_WEBSOCKET_TRANSPORT) => {}
        Some(transport) => {
            return Err(DomainError::InvalidData(format!(
                "Unsupported OpenAI Responses provider transport: {transport}"
            )));
        }
    }
    let session_id = provider_state
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            DomainError::InvalidData(
                "OpenAI Responses provider state is missing sessionId".to_string(),
            )
        })?;
    Ok(Some(session_id.to_string()))
}

fn terminal_response_from_event(event: &Value) -> Result<Option<&Value>, DomainError> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match event_type {
        "response.completed" | "response.done" => {
            let response = event.get("response").ok_or_else(|| {
                DomainError::InternalError(
                    "OpenAI Responses completion event is missing response".to_string(),
                )
            })?;
            validate_terminal_response(response)?;
            Ok(Some(response))
        }
        "response.incomplete" => Err(response_incomplete_error(
            event.get("response").unwrap_or(event),
        )),
        "response.failed" => Err(response_failure_error(
            &event.get("response").unwrap_or(event)["error"],
        )),
        "error" => Err(response_failure_error(
            provider_response::provider_error(event).unwrap_or(event),
        )),
        _ => Ok(None),
    }
}

fn response_output_index(event: &Value) -> Result<usize, DomainError> {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| invalid_responses_stream("event is missing output_index"))
}

fn invalid_responses_stream(message: impl std::fmt::Display) -> DomainError {
    DomainError::transient(format!(
        "model.upstream_invalid_response: OpenAI Responses stream {message}"
    ))
}

fn validate_terminal_response(response: &Value) -> Result<(), DomainError> {
    match response.get("status").and_then(Value::as_str) {
        None | Some("completed") => Ok(()),
        Some("incomplete") => Err(response_incomplete_error(response)),
        Some("failed") => Err(response_failure_error(&response["error"])),
        Some(status) => Err(DomainError::InternalError(format!(
            "OpenAI Responses response did not complete (status: {status})"
        ))),
    }
}

fn response_incomplete_error(response: &Value) -> DomainError {
    let reason = response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
        .unwrap_or("unspecified reason");

    if reason == "max_output_tokens" {
        return DomainError::InvalidData(format!(
            "model.output_truncated: OpenAI Responses response incomplete: {reason}"
        ));
    }
    DomainError::InternalError(format!("OpenAI Responses response incomplete: {reason}"))
}

fn response_failure_error(error: &Value) -> DomainError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("OpenAI Responses response failed");

    provider_response::context_overflow_or(error, message.to_string(), DomainError::InternalError)
}

fn parse_event(
    payload: &[u8],
    operation: &str,
    status: StatusCode,
    content_type: &str,
    transport_label: &str,
    build_error: impl FnOnce(String) -> DomainError,
) -> Result<Value, DomainError> {
    serde_json::from_slice(payload).map_err(|error| {
        log_upstream_body_parse_failure(
            "OpenAI Responses",
            operation,
            status,
            content_type,
            payload,
            &error,
        );
        build_error(format!(
            "model.upstream_invalid_response: OpenAI Responses {transport_label} event is not valid JSON ({operation}): {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{Notify, mpsc};
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::*;
    use tt_adapter_http::HttpClientPool;
    use tt_domain::models::settings::RequestProxySettings;
    use tt_ports::repositories::chat_completion_repository::AnthropicBetaHeaderMode;

    #[test]
    fn response_create_event_removes_http_only_fields() {
        let mut payload = json!({
            "model": "gpt-test",
            "input": [],
            "stream": true,
            "background": false,
            "include": ["reasoning.encrypted_content"]
        });
        payload.as_object_mut().unwrap().insert(
            CHAT_COMPLETION_PROVIDER_STATE_FIELD.to_string(),
            json!({ "sessionId": "run_1" }),
        );
        let event = response_create_event(&payload).unwrap();

        assert_eq!(event["type"], json!("response.create"));
        assert!(event.get("stream").is_none());
        assert!(event.get("background").is_none());
        assert!(event.get(CHAT_COMPLETION_PROVIDER_STATE_FIELD).is_none());
        assert_eq!(event["model"], json!("gpt-test"));
        assert_eq!(event["input"], json!([]));
    }

    #[test]
    fn provider_state_selects_websocket_only_for_explicit_transport() {
        let portable = json!({
            CHAT_COMPLETION_PROVIDER_STATE_FIELD: { "sessionId": "run_1" }
        });
        assert_eq!(provider_session_id(&portable).unwrap(), None);

        let websocket = json!({
            CHAT_COMPLETION_PROVIDER_STATE_FIELD: {
                "sessionId": "run_1",
                "transport": "responses_websocket"
            }
        });
        assert_eq!(
            provider_session_id(&websocket).unwrap().as_deref(),
            Some("run_1")
        );

        let unknown = json!({
            CHAT_COMPLETION_PROVIDER_STATE_FIELD: {
                "sessionId": "run_1",
                "transport": "unknown"
            }
        });
        assert!(provider_session_id(&unknown).is_err());
    }

    #[test]
    fn websocket_request_prefers_explicit_authorization_header() {
        let config = ChatCompletionApiConfig {
            base_url: "https://api.openai.com/v1".to_string(),
            user_configured_endpoint: false,
            api_key: "secret".to_string(),
            authorization_header: Some("Bearer override".to_string()),
            vertexai_service_account_json: None,
            extra_headers: HashMap::new(),
            additional_headers: HashMap::new(),
            anthropic_beta_header_mode: AnthropicBetaHeaderMode::None,
            aws_bedrock_custom_response_path: None,
            aws_bedrock_custom_stream_path: None,
            provenance: None,
            fetch_rewrite: None,
        };

        let request = ws_upgrade_request(&config, "/responses").unwrap();

        assert_eq!(
            request.header_value("authorization"),
            Some("Bearer override")
        );
    }

    #[test]
    fn non_completed_responses_fail() {
        let incomplete = json!({
            "status": "incomplete",
            "incomplete_details": { "reason": "max_output_tokens" }
        });
        let error = validate_terminal_response(&incomplete).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid data: model.output_truncated: OpenAI Responses response incomplete: max_output_tokens"
        );

        let failed = json!({
            "type": "response.failed",
            "response": {
                "status": "failed",
                "error": { "message": "provider rejected the response" },
                "tools": [{ "description": "prompt is too long" }],
                "output": [{ "text": "context_length_exceeded" }]
            }
        });
        assert_eq!(
            terminal_response_from_event(&failed)
                .unwrap_err()
                .to_string(),
            "Internal error: provider rejected the response"
        );

        let websocket_error = json!({
            "type": "error",
            "status": 400,
            "error": {
                "type": "invalid_request_error",
                "code": "previous_response_not_found",
                "message": "Previous response with id 'resp_abc' not found.",
                "param": "previous_response_id"
            }
        });
        assert_eq!(
            terminal_response_from_event(&websocket_error)
                .unwrap_err()
                .to_string(),
            "Internal error: Previous response with id 'resp_abc' not found."
        );
    }

    #[test]
    fn responses_stream_emits_each_completed_tool_call_once() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut state = ResponsesStreamProcessor::for_chat_stream("gpt-5.6".to_string());

        state
            .handle_event(
                &json!({
                    "type": "response.created",
                    "response": { "id": "resp_1" }
                }),
                Some(&sender),
                None,
            )
            .unwrap();
        state
            .handle_event(
                &json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "function_call",
                        "call_id": "call_weather",
                        "name": "weather",
                        "arguments": "{\"city\":\"Paris\"}"
                    }
                }),
                Some(&sender),
                None,
            )
            .unwrap();
        state
            .handle_event(
                &json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_1", "status": "completed",
                        "usage": { "input_tokens": 1000, "input_tokens_details": { "cached_tokens": 700 } }
                    }
                }),
                Some(&sender),
                None,
            )
            .unwrap();

        let mut tool_calls = Vec::new();
        let mut saw_done = false;
        let mut usage = None;
        while let Ok(payload) = receiver.try_recv() {
            if payload == "[DONE]" {
                assert!(usage.is_some());
                saw_done = true;
                continue;
            }
            let chunk: Value = serde_json::from_str(&payload).unwrap();
            if let Some(value) = chunk.get("usage") {
                usage = Some(value.clone());
            }
            if let Some(tool_call) = chunk.pointer("/choices/0/delta/tool_calls/0") {
                tool_calls.push(tool_call.clone());
            }
        }

        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0]["id"], json!("call_weather"));
        assert_eq!(tool_calls[0]["function"]["name"], json!("weather"));
        assert_eq!(
            tool_calls[0]["function"]["arguments"],
            json!("{\"city\":\"Paris\"}")
        );
        assert!(saw_done);
        let usage = usage.unwrap();
        assert_eq!(usage["prompt_tokens"], 1000);
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 700);
        state.ensure_completed(false).unwrap();
    }

    #[test]
    fn responses_agent_stream_maps_output_items_to_tool_call_order() {
        let mut processor = ResponsesStreamProcessor::for_agent_deltas();
        let mut deltas = Vec::new();
        for event in [
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "reasoning" }
            }),
            json!({ "type": "response.reasoning_summary_text.delta", "delta": "Plan " }),
            json!({ "type": "response.reasoning_summary_text.delta", "delta": "now" }),
            json!({ "type": "response.output_text.delta", "delta": "Hello" }),
            json!({ "type": "response.output_text.done", "text": "Hello" }),
            json!({ "type": "response.refusal.delta", "delta": "Refusal" }),
            json!({ "type": "response.refusal.done", "refusal": "Refusal" }),
            json!({ "type": "response.output_item.done", "item": { "type": "reasoning", "encrypted_content": "opaque" } }),
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": { "type": "function_call", "name": "workspace_write_file" }
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "delta": "{\"content\":\"draft"
            }),
        ] {
            processor
                .handle_event(&event, None, Some(&mut |delta| deltas.push(delta)))
                .unwrap();
        }

        assert_eq!(
            deltas,
            vec![
                ChatCompletionStreamDelta::Reasoning {
                    text: "Plan ".to_string()
                },
                ChatCompletionStreamDelta::Reasoning {
                    text: "now".to_string()
                },
                ChatCompletionStreamDelta::Text {
                    text: "Hello".into()
                },
                ChatCompletionStreamDelta::Text {
                    text: "Refusal".into()
                },
                ChatCompletionStreamDelta::ToolCall {
                    tool_call_index: 0,
                    name: "workspace_write_file".to_string(),
                    arguments_fragment: String::new(),
                },
                ChatCompletionStreamDelta::ToolCall {
                    tool_call_index: 0,
                    name: "workspace_write_file".to_string(),
                    arguments_fragment: "{\"content\":\"draft".to_string(),
                }
            ]
        );

        let mut processor = ResponsesStreamProcessor::for_agent_deltas();
        assert!(
            processor
                .handle_event(
                    &json!({
                        "type": "response.function_call_arguments.delta",
                        "output_index": 0,
                        "delta": "{}"
                    }),
                    None,
                    Some(&mut |_| {}),
                )
                .is_err()
        );
    }

    #[test]
    fn responses_stream_preserves_refusal_text() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut state = ResponsesStreamProcessor::for_chat_stream("gpt-5.6".to_string());

        state
            .handle_event(
                &json!({ "type": "response.refusal.delta", "delta": "Cannot comply." }),
                Some(&sender),
                None,
            )
            .unwrap();

        let mut content = None;
        while let Ok(payload) = receiver.try_recv() {
            let chunk: Value = serde_json::from_str(&payload).unwrap();
            content = content.or_else(|| {
                chunk
                    .pointer("/choices/0/delta/content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        }
        assert_eq!(content.as_deref(), Some("Cannot comply."));
    }

    #[test]
    fn responses_stream_requires_a_terminal_event_unless_cancelled() {
        let state = ResponsesStreamProcessor::for_chat_stream("gpt-5.6".to_string());

        assert!(state.ensure_completed(false).is_err());
        state.ensure_completed(true).unwrap();
    }

    fn ws_config(base_url: String, api_key: &str) -> ChatCompletionApiConfig {
        ChatCompletionApiConfig {
            base_url,
            user_configured_endpoint: false,
            api_key: api_key.to_string(),
            authorization_header: None,
            vertexai_service_account_json: None,
            extra_headers: HashMap::new(),
            additional_headers: HashMap::new(),
            anthropic_beta_header_mode: AnthropicBetaHeaderMode::None,
            aws_bedrock_custom_response_path: None,
            aws_bedrock_custom_stream_path: None,
            provenance: None,
            fetch_rewrite: None,
        }
    }

    fn ws_payload(session_id: &str) -> Value {
        json!({
            "model": "gpt-test",
            "input": [{ "role": "user", "content": "hi" }],
            "stream": true,
            "background": false,
            CHAT_COMPLETION_PROVIDER_STATE_FIELD: {
                "transport": OPENAI_RESPONSES_WEBSOCKET_TRANSPORT,
                "sessionId": session_id
            }
        })
    }

    fn completed_response(id: &str, text: &str) -> Value {
        json!({
            "id": id,
            "status": "completed",
            "model": "gpt-test",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }]
            }]
        })
    }

    async fn read_upgrade_headers(stream: &mut TcpStream) -> HashMap<String, String> {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 1024];
        let header_end = loop {
            let count = stream.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0, "unexpected EOF reading WebSocket upgrade request");
            buf.extend_from_slice(&chunk[..count]);
            if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8(buf[..header_end].to_vec()).unwrap();
        header_text
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect()
    }

    #[derive(Clone)]
    enum WsTurnAction {
        CompleteText {
            response_id: String,
            text: String,
        },
        PingThenBinaryComplete {
            ping_payload: Vec<u8>,
            response_id: String,
            text: String,
        },
        PrematureClose,
    }

    struct WsServerState {
        connections: AtomicUsize,
        turns: StdMutex<Vec<(usize, Value)>>,
        actions: StdMutex<VecDeque<WsTurnAction>>,
        pongs: StdMutex<Vec<Vec<u8>>>,
        closed_connections: StdMutex<Vec<usize>>,
        close_notify: Notify,
    }

    impl WsServerState {
        fn new(actions: Vec<WsTurnAction>) -> Arc<Self> {
            Arc::new(Self {
                connections: AtomicUsize::new(0),
                turns: StdMutex::new(Vec::new()),
                actions: StdMutex::new(actions.into()),
                pongs: StdMutex::new(Vec::new()),
                closed_connections: StdMutex::new(Vec::new()),
                close_notify: Notify::new(),
            })
        }

        async fn wait_for_closed(&self, conn_id: usize) {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let notified = self.close_notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.closed_connections.lock().unwrap().contains(&conn_id) {
                        return;
                    }
                    notified.await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("connection {conn_id} was not closed within timeout"));
        }
    }

    async fn spawn_ws_server(
        actions: Vec<WsTurnAction>,
    ) -> (String, Arc<WsServerState>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = WsServerState::new(actions);
        let server_state = Arc::clone(&state);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let conn_id = server_state.connections.fetch_add(1, Ordering::SeqCst);
                let conn_state = Arc::clone(&server_state);
                tokio::spawn(async move {
                    let headers = read_upgrade_headers(&mut stream).await;
                    let key = headers
                        .get("sec-websocket-key")
                        .expect("client must send Sec-WebSocket-Key");
                    let accept = derive_accept_key(key.as_bytes());
                    let response = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();

                    let mut ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
                    while let Some(Ok(message)) = ws.next().await {
                        match message {
                            Message::Text(text) => {
                                let request: Value = serde_json::from_str(text.as_str()).unwrap();
                                conn_state.turns.lock().unwrap().push((conn_id, request));
                                let action = conn_state
                                    .actions
                                    .lock()
                                    .unwrap()
                                    .pop_front()
                                    .unwrap_or_else(|| WsTurnAction::CompleteText {
                                        response_id: format!("resp_{conn_id}"),
                                        text: format!("ok-{conn_id}"),
                                    });
                                match action {
                                    WsTurnAction::CompleteText { response_id, text } => {
                                        let completed = json!({
                                            "type": "response.completed",
                                            "response": completed_response(&response_id, &text),
                                        });
                                        ws.send(Message::Text(completed.to_string().into()))
                                            .await
                                            .unwrap();
                                    }
                                    WsTurnAction::PingThenBinaryComplete {
                                        ping_payload,
                                        response_id,
                                        text,
                                    } => {
                                        ws.send(Message::Ping(ping_payload.into())).await.unwrap();
                                        let Ok(Some(Ok(Message::Pong(pong_bytes)))) =
                                            tokio::time::timeout(Duration::from_secs(2), ws.next())
                                                .await
                                        else {
                                            let _ = ws.close(None).await;
                                            break;
                                        };
                                        conn_state.pongs.lock().unwrap().push(pong_bytes.to_vec());

                                        let delta = json!({
                                            "type": "response.output_text.delta",
                                            "delta": text,
                                        });
                                        ws.send(Message::Binary(
                                            serde_json::to_vec(&delta).unwrap().into(),
                                        ))
                                        .await
                                        .unwrap();
                                        let completed = json!({
                                            "type": "response.completed",
                                            "response": completed_response(&response_id, &text),
                                        });
                                        ws.send(Message::Binary(
                                            serde_json::to_vec(&completed).unwrap().into(),
                                        ))
                                        .await
                                        .unwrap();
                                    }
                                    WsTurnAction::PrematureClose => {
                                        let _ = ws
                                            .send(Message::Close(Some(CloseFrame {
                                                code: CloseCode::Normal,
                                                reason: "premature shutdown".into(),
                                            })))
                                            .await;
                                        break;
                                    }
                                }
                            }
                            Message::Close(_) => {
                                conn_state.closed_connections.lock().unwrap().push(conn_id);
                                conn_state.close_notify.notify_waiters();
                                let _ = ws.close(None).await;
                                break;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        (format!("ws://{addr}/v1"), state, handle)
    }

    #[test]
    fn ws_upgrade_url_rewrites_ws_schemes_and_rejects_unsupported_schemes() {
        assert_eq!(
            responses_ws_upgrade_url("ws://127.0.0.1:8080/v1", "/responses")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8080/v1/responses"
        );
        assert_eq!(
            responses_ws_upgrade_url("wss://api.openai.com/v1", "/responses")
                .unwrap()
                .as_str(),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            responses_ws_upgrade_url("http://127.0.0.1:8080/v1", "/responses")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8080/v1/responses"
        );
        assert_eq!(
            responses_ws_upgrade_url("https://api.openai.com/v1", "/responses")
                .unwrap()
                .as_str(),
            "https://api.openai.com/v1/responses"
        );

        let err = responses_ws_upgrade_url("ftp://example.com/v1", "/responses").unwrap_err();
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("ftp"));
    }

    #[test]
    fn routed_request_forces_http_for_generate_stream_and_http_body_strips_provider_state() {
        let config = ws_config("https://api.openai.com/v1".to_string(), "sk-test");
        let payload = ws_payload("session-1");

        let (gen_session, gen_req) =
            routed_request(&config, "/responses", &payload, GenerationCall::Generate).unwrap();
        assert_eq!(gen_session.as_deref(), Some("session-1"));
        assert_eq!(gen_req.transport, RequestTransportDto::Websocket);
        assert_eq!(gen_req.body["type"], "response.create");
        assert!(
            gen_req
                .body
                .get(CHAT_COMPLETION_PROVIDER_STATE_FIELD)
                .is_none()
        );

        let (delta_session, delta_req) = routed_request(
            &config,
            "/responses",
            &payload,
            GenerationCall::GenerateWithDeltas,
        )
        .unwrap();
        assert_eq!(delta_session.as_deref(), Some("session-1"));
        assert_eq!(delta_req.transport, RequestTransportDto::Websocket);

        let (stream_session, stream_req) = routed_request(
            &config,
            "/responses",
            &payload,
            GenerationCall::GenerateStream,
        )
        .unwrap();
        assert_eq!(stream_session, None);
        assert_eq!(stream_req.transport, RequestTransportDto::Http);
        assert_eq!(stream_req.body["stream"], true);
        assert!(
            stream_req
                .body
                .get(CHAT_COMPLETION_PROVIDER_STATE_FIELD)
                .is_none()
        );

        // Direct http_body behavior: strips provider state when present, leaves plain payload unchanged, rejects non-object.
        let stripped = http_body(&payload).unwrap();
        assert!(stripped.get(CHAT_COMPLETION_PROVIDER_STATE_FIELD).is_none());
        assert_eq!(stripped["model"], "gpt-test");
        assert_eq!(stripped["input"], payload["input"]);

        let plain = json!({ "model": "gpt-test", "input": [] });
        let unchanged = http_body(&plain).unwrap();
        assert_eq!(*unchanged, plain);

        let non_object = json!(["not", "an", "object"]);
        assert!(matches!(
            http_body(&non_object).unwrap_err(),
            DomainError::InvalidData(_)
        ));
    }

    #[test]
    fn response_incomplete_classifies_max_output_tokens_separately_from_other_reasons() {
        let truncated_event = json!({
            "type": "response.incomplete",
            "response": {
                "status": "incomplete",
                "incomplete_details": { "reason": "max_output_tokens" }
            }
        });
        let truncated_err = terminal_response_from_event(&truncated_event).unwrap_err();
        assert!(matches!(truncated_err, DomainError::InvalidData(_)));
        assert!(truncated_err.to_string().contains("model.output_truncated"));
        assert!(truncated_err.to_string().contains("max_output_tokens"));

        let content_filter_event = json!({
            "type": "response.incomplete",
            "response": {
                "status": "incomplete",
                "incomplete_details": { "reason": "content_filter" }
            }
        });
        let filter_err = terminal_response_from_event(&content_filter_event).unwrap_err();
        assert!(matches!(filter_err, DomainError::InternalError(_)));
        assert!(!filter_err.to_string().contains("model.output_truncated"));
        assert!(filter_err.to_string().contains("content_filter"));

        let missing_details = json!({
            "type": "response.incomplete",
            "response": { "status": "incomplete" }
        });
        let unspecified_err = terminal_response_from_event(&missing_details).unwrap_err();
        assert!(matches!(unspecified_err, DomainError::InternalError(_)));
        assert!(unspecified_err.to_string().contains("unspecified reason"));
    }

    #[tokio::test]
    async fn websocket_upgrade_verifies_rfc6455_sec_websocket_accept() {
        enum AcceptCase {
            Missing,
            Wrong,
            Valid,
        }

        for (case, expected_err) in [
            (AcceptCase::Missing, Some("missing Sec-WebSocket-Accept")),
            (AcceptCase::Wrong, Some("invalid Sec-WebSocket-Accept")),
            (AcceptCase::Valid, None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let headers = read_upgrade_headers(&mut stream).await;
                let key = headers.get("sec-websocket-key").unwrap();
                let response = match case {
                    AcceptCase::Missing => {
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
                            .to_string()
                    }
                    AcceptCase::Wrong => {
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: invalid-accept-digest\r\n\r\n"
                            .to_string()
                    }
                    AcceptCase::Valid => {
                        let accept = derive_accept_key(key.as_bytes());
                        format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        )
                    }
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            });

            let pool = HttpClientPool::new("TauriTavern/test");
            let repository = HttpChatCompletionRepository::new(Arc::new(pool));
            let config = ws_config(format!("ws://{addr}/v1"), "sk-test");
            let handshake = ws_upgrade_request(&config, "/responses").unwrap();
            let (client, _) = repository.websocket_client(&config).unwrap();

            let result = connect_responses_ws(client, handshake).await;
            server.await.unwrap();

            match expected_err {
                Some(substring) => {
                    let err = result.expect_err("invalid WS upgrade must fail");
                    assert!(
                        err.to_string().contains(substring),
                        "expected `{substring}` in `{err}`"
                    );
                }
                None => {
                    assert!(result.is_ok(), "valid RFC 6455 upgrade must succeed");
                }
            }
        }
    }

    #[tokio::test]
    async fn websocket_framing_handles_ping_pong_binary_json_and_premature_close() {
        let (base_url, state, server) = spawn_ws_server(vec![
            WsTurnAction::PingThenBinaryComplete {
                ping_payload: b"keepalive-42".to_vec(),
                response_id: "resp_binary".to_string(),
                text: "hello over binary".to_string(),
            },
            WsTurnAction::PrematureClose,
        ])
        .await;

        let repository =
            HttpChatCompletionRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")));
        let config = ws_config(base_url, "sk-test");
        let payload = ws_payload("framing-session");

        let mut deltas = Vec::new();
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            generate_with_deltas(
                &repository,
                &config,
                "/responses",
                &payload,
                "OpenAI Responses",
                &mut |delta| deltas.push(delta),
            ),
        )
        .await
        .expect("WebSocket framing turn timed out")
        .unwrap();

        assert_eq!(
            *state.pongs.lock().unwrap(),
            vec![b"keepalive-42".to_vec()],
            "client must reply to Ping with identical Pong payload"
        );
        assert_eq!(
            deltas,
            vec![ChatCompletionStreamDelta::Text {
                text: "hello over binary".to_string()
            }]
        );
        assert_eq!(
            response.body["choices"][0]["message"]["content"],
            "hello over binary"
        );

        let err = generate(
            &repository,
            &config,
            "/responses",
            &payload,
            "OpenAI Responses",
        )
        .await
        .expect_err("premature Close must fail");
        assert!(err.to_string().contains("closed before response.completed"));
        assert_eq!(state.connections.load(Ordering::SeqCst), 1);

        // Premature Close must evict the poisoned session so the next turn opens a fresh socket.
        let recovered = generate(
            &repository,
            &config,
            "/responses",
            &payload,
            "OpenAI Responses",
        )
        .await
        .unwrap();
        assert_eq!(state.connections.load(Ordering::SeqCst), 2);
        assert_eq!(
            state.turns.lock().unwrap().last().map(|(id, _)| *id),
            Some(1)
        );
        assert_eq!(recovered.body["choices"][0]["message"]["content"], "ok-1");

        server.abort();
    }

    #[tokio::test]
    async fn websocket_pool_reuses_and_reconnects_on_config_or_proxy_revision_change() {
        let (base_url, state, server) = spawn_ws_server(Vec::new()).await;
        let pool = Arc::new(HttpClientPool::new("TauriTavern/test"));
        let repository = HttpChatCompletionRepository::new(Arc::clone(&pool));
        let payload = ws_payload("shared-session");

        // Two calls with identical handshake and proxy revision reuse connection 0.
        let config_v1 = ws_config(base_url.clone(), "sk-key-1");
        generate(
            &repository,
            &config_v1,
            "/responses",
            &payload,
            "OpenAI Responses",
        )
        .await
        .unwrap();
        generate(
            &repository,
            &config_v1,
            "/responses",
            &payload,
            "OpenAI Responses",
        )
        .await
        .unwrap();
        assert_eq!(state.connections.load(Ordering::SeqCst), 1);

        // Changing config header/api_key closes connection 0 and opens connection 1.
        let config_v2 = ws_config(base_url, "sk-key-2");
        generate(
            &repository,
            &config_v2,
            "/responses",
            &payload,
            "OpenAI Responses",
        )
        .await
        .unwrap();
        state.wait_for_closed(0).await;
        assert_eq!(state.connections.load(Ordering::SeqCst), 2);

        // Updating proxy settings increments transport_revision -> closes connection 1 and opens connection 2.
        pool.apply_request_proxy_settings(&RequestProxySettings::default())
            .unwrap();
        generate(
            &repository,
            &config_v2,
            "/responses",
            &payload,
            "OpenAI Responses",
        )
        .await
        .unwrap();
        state.wait_for_closed(1).await;
        assert_eq!(state.connections.load(Ordering::SeqCst), 3);

        let turn_conn_ids: Vec<usize> = state
            .turns
            .lock()
            .unwrap()
            .iter()
            .map(|(conn_id, _)| *conn_id)
            .collect();
        assert_eq!(turn_conn_ids, vec![0, 0, 1, 2]);

        server.abort();
    }

    #[tokio::test]
    async fn websocket_pool_lru_evicts_past_eight_sessions_and_recovers_after_poisoned_eviction() {
        let (base_url, state, server) = spawn_ws_server(Vec::new()).await;
        let repository =
            HttpChatCompletionRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")));
        let config = ws_config(base_url, "sk-test");

        // Fill all 8 slots: s1 -> conn 0, s2 -> conn 1, ..., s8 -> conn 7.
        for index in 1..=MAX_WS_SESSIONS {
            let payload = ws_payload(&format!("s{index}"));
            generate(
                &repository,
                &config,
                "/responses",
                &payload,
                "OpenAI Responses",
            )
            .await
            .unwrap();
        }
        assert_eq!(state.connections.load(Ordering::SeqCst), MAX_WS_SESSIONS);

        // Touch s1 so s2 (conn 1) becomes the least-recently-used session.
        generate(
            &repository,
            &config,
            "/responses",
            &ws_payload("s1"),
            "OpenAI Responses",
        )
        .await
        .unwrap();
        assert_eq!(state.connections.load(Ordering::SeqCst), MAX_WS_SESSIONS);

        // Adding s9 evicts s2 (conn 1) and keeps pool size at MAX_WS_SESSIONS.
        generate(
            &repository,
            &config,
            "/responses",
            &ws_payload("s9"),
            "OpenAI Responses",
        )
        .await
        .unwrap();
        state.wait_for_closed(1).await;
        assert_eq!(
            state.connections.load(Ordering::SeqCst),
            MAX_WS_SESSIONS + 1
        );

        // s1 is still pooled (reuses conn 0 without opening a new socket).
        let conns_before_s1 = state.connections.load(Ordering::SeqCst);
        generate(
            &repository,
            &config,
            "/responses",
            &ws_payload("s1"),
            "OpenAI Responses",
        )
        .await
        .unwrap();
        assert_eq!(state.connections.load(Ordering::SeqCst), conns_before_s1);
        assert_eq!(
            state.turns.lock().unwrap().last().map(|(id, _)| *id),
            Some(0)
        );

        // Re-using evicted s2 opens a fresh connection and evicts the next LRU session s3 (conn 2).
        let conns_before_s2 = state.connections.load(Ordering::SeqCst);
        generate(
            &repository,
            &config,
            "/responses",
            &ws_payload("s2"),
            "OpenAI Responses",
        )
        .await
        .unwrap();
        state.wait_for_closed(2).await;
        assert_eq!(
            state.connections.load(Ordering::SeqCst),
            conns_before_s2 + 1
        );
        assert_eq!(
            state.turns.lock().unwrap().last().map(|(id, _)| *id),
            Some(conns_before_s2)
        );

        // Poison s9 with a premature close -> evicted, next call reconnects cleanly without evicting s4.
        state
            .actions
            .lock()
            .unwrap()
            .push_back(WsTurnAction::PrematureClose);
        generate(
            &repository,
            &config,
            "/responses",
            &ws_payload("s9"),
            "OpenAI Responses",
        )
        .await
        .expect_err("stream interruption must fail");

        let conns_before_reconnect = state.connections.load(Ordering::SeqCst);
        let recovered = generate(
            &repository,
            &config,
            "/responses",
            &ws_payload("s9"),
            "OpenAI Responses",
        )
        .await
        .unwrap();
        assert_eq!(
            state.connections.load(Ordering::SeqCst),
            conns_before_reconnect + 1
        );
        assert_eq!(
            state.turns.lock().unwrap().last().map(|(id, _)| *id),
            Some(conns_before_reconnect)
        );
        assert!(
            recovered.body["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .starts_with("ok-")
        );

        // s4 (conn 3) remained pooled because poisoned s9 freed its own slot before reconnecting.
        let conns_before_s4 = state.connections.load(Ordering::SeqCst);
        generate(
            &repository,
            &config,
            "/responses",
            &ws_payload("s4"),
            "OpenAI Responses",
        )
        .await
        .unwrap();
        assert_eq!(state.connections.load(Ordering::SeqCst), conns_before_s4);
        assert_eq!(
            state.turns.lock().unwrap().last().map(|(id, _)| *id),
            Some(3)
        );

        server.abort();
    }
}
