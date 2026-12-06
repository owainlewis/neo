//! Universal Agent Client Protocol (ACP v1) persistent stdio client (`agy acp`, etc.).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use neo_protocol::{
    HarnessSpec, ModelInfo, PermissionId, PermissionOption, PermissionRequest, ThreadEvent,
    ThreadId, ThreadStatus, ToolCallStatus, UsageStats,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::rpc::{IncomingHandler, IncomingMessage, RpcClient, RpcWriter, lock_or_recover};
use crate::{AdapterError, AgentSession, BoxFuture, SessionHandle, SessionStartOptions};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

struct PendingApproval {
    rpc_id: Value,
    options: Vec<PermissionOption>,
}

struct AcpState {
    thread_id: ThreadId,
    events: mpsc::UnboundedSender<ThreadEvent>,
    pending_permissions: Mutex<HashMap<PermissionId, PendingApproval>>,
    next_perm_seq: AtomicU64,
    models: Mutex<Vec<ModelInfo>>,
    active_model: Mutex<Option<String>>,
}

impl AcpState {
    fn new(thread_id: ThreadId, events: mpsc::UnboundedSender<ThreadEvent>) -> Self {
        Self {
            thread_id,
            events,
            pending_permissions: Mutex::new(HashMap::new()),
            next_perm_seq: AtomicU64::new(1),
            models: Mutex::new(Vec::new()),
            active_model: Mutex::new(None),
        }
    }

    fn emit(&self, event: ThreadEvent) {
        let _ = self.events.send(event);
    }
}

/// Persistent bidirectional ACP v1 protocol client.
pub struct AcpClient {
    rpc: Arc<RpcClient>,
    session_id: String,
    state: Arc<AcpState>,
    shutting_down: Arc<AtomicBool>,
    prompt_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl AcpClient {
    /// Spawns an ACP harness subprocess and performs the `initialize` + `session/new` handshake.
    pub async fn spawn(
        spec: &HarnessSpec,
        opts: SessionStartOptions,
        events: mpsc::UnboundedSender<ThreadEvent>,
    ) -> Result<SessionHandle, AdapterError> {
        let state = Arc::new(AcpState::new(opts.thread_id.clone(), events));
        let handler = make_incoming_handler(Arc::clone(&state));
        let rpc = RpcClient::spawn(&spec.command, &opts.cwd, handler)?;
        Self::handshake(rpc, state, opts).await
    }

    /// Connects an ACP client over arbitrary async streams (for deterministic tests).
    pub async fn connect_io<R, W>(
        reader: R,
        writer: W,
        opts: SessionStartOptions,
        events: mpsc::UnboundedSender<ThreadEvent>,
    ) -> Result<SessionHandle, AdapterError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let state = Arc::new(AcpState::new(opts.thread_id.clone(), events));
        let handler = make_incoming_handler(Arc::clone(&state));
        let rpc = RpcClient::from_io(reader, writer, handler);
        Self::handshake(rpc, state, opts).await
    }

    async fn handshake(
        rpc: RpcClient,
        state: Arc<AcpState>,
        opts: SessionStartOptions,
    ) -> Result<SessionHandle, AdapterError> {
        let rpc = Arc::new(rpc);

        let init_params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {
                "name": "neo",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        rpc.request_with_timeout("initialize", init_params, HANDSHAKE_TIMEOUT)
            .await?;

        let cwd_str = opts.cwd.to_string_lossy().to_string();
        let (session_id, session_result) = if let Some(resume_id) = opts.resume_session_id.as_ref()
        {
            let load_params = json!({
                "sessionId": resume_id,
                "cwd": cwd_str,
                "mcpServers": [],
            });
            match rpc
                .request_with_timeout("session/load", load_params, HANDSHAKE_TIMEOUT)
                .await
            {
                Ok(res) => {
                    let sid = res
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| resume_id.clone());
                    (sid, res)
                }
                Err(err) => {
                    warn!(
                        session_id = %resume_id,
                        "ACP session/load failed ({err}); falling back to session/new"
                    );
                    let res = rpc
                        .request_with_timeout(
                            "session/new",
                            json!({ "cwd": cwd_str, "mcpServers": [] }),
                            HANDSHAKE_TIMEOUT,
                        )
                        .await?;
                    let sid = extract_session_id(&res)?;
                    (sid, res)
                }
            }
        } else {
            let res = rpc
                .request_with_timeout(
                    "session/new",
                    json!({ "cwd": cwd_str, "mcpServers": [] }),
                    HANDSHAKE_TIMEOUT,
                )
                .await?;
            let sid = extract_session_id(&res)?;
            (sid, res)
        };

        let (initial_models, mut active_model) = parse_models(&session_result);

        if let Some(requested_model) = opts.model
            && active_model.as_deref() != Some(requested_model.as_str())
        {
            match rpc
                .request_with_timeout(
                    "session/set_model",
                    json!({
                        "sessionId": session_id,
                        "modelId": requested_model,
                    }),
                    HANDSHAKE_TIMEOUT,
                )
                .await
            {
                Ok(_) => {
                    active_model = Some(requested_model);
                }
                Err(err) => {
                    warn!(
                        model = %requested_model,
                        "ACP session/set_model failed during startup: {err}"
                    );
                }
            }
        }

        *lock_or_recover(&state.models) = initial_models.clone();
        *lock_or_recover(&state.active_model) = active_model.clone();

        let client = Arc::new(Self {
            rpc,
            session_id: session_id.clone(),
            state,
            shutting_down: Arc::new(AtomicBool::new(false)),
            prompt_tasks: Mutex::new(Vec::new()),
        });

        Ok(SessionHandle {
            remote_session_id: Some(session_id),
            initial_models,
            active_model,
            session: client,
        })
    }
}

impl AgentSession for AcpClient {
    fn send_prompt<'a>(&'a self, prompt: String) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            if self.shutting_down.load(Ordering::Acquire) || self.rpc.is_closed() {
                return Err(AdapterError::Closed);
            }

            self.state.emit(ThreadEvent::TurnStarted);
            self.state.emit(ThreadEvent::StatusChanged {
                status: ThreadStatus::Running,
            });

            let rpc = Arc::clone(&self.rpc);
            let state = Arc::clone(&self.state);
            let shutting_down = Arc::clone(&self.shutting_down);
            let session_id = self.session_id.clone();

            let handle = tokio::spawn(async move {
                let params = json!({
                    "sessionId": session_id,
                    "prompt": [{
                        "type": "text",
                        "text": prompt,
                    }],
                });
                match rpc.request("session/prompt", params).await {
                    Ok(result) => {
                        if shutting_down.load(Ordering::Acquire) {
                            return;
                        }
                        if let Some(usage) = parse_prompt_usage(&result) {
                            state.emit(ThreadEvent::UsageUpdated { usage });
                        }
                        let stop_reason = result
                            .get("stopReason")
                            .and_then(Value::as_str)
                            .unwrap_or("end_turn")
                            .to_string();
                        state.emit(ThreadEvent::TurnDone { stop_reason });
                        state.emit(ThreadEvent::StatusChanged {
                            status: ThreadStatus::Idle,
                        });
                    }
                    Err(err) => {
                        if shutting_down.load(Ordering::Acquire) {
                            return;
                        }
                        state.emit(ThreadEvent::Error {
                            message: err.to_string(),
                        });
                        state.emit(ThreadEvent::StatusChanged {
                            status: ThreadStatus::Error,
                        });
                    }
                }
            });

            let mut tasks = lock_or_recover(&self.prompt_tasks);
            tasks.retain(|h| !h.is_finished());
            tasks.push(handle);

            Ok(())
        })
    }

    fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.rpc
                .notify("session/cancel", json!({ "sessionId": self.session_id }))
        })
    }

    fn respond_permission<'a>(
        &'a self,
        permission_id: String,
        allow: bool,
        option_id: Option<String>,
    ) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            let (pending, has_remaining) = {
                let mut map = lock_or_recover(&self.state.pending_permissions);
                let pending = map.remove(&permission_id);
                (pending, !map.is_empty())
            };

            let Some(pending) = pending else {
                return Err(AdapterError::Protocol(format!(
                    "unknown ACP permission id: {permission_id}"
                )));
            };

            let selected_option = select_permission_option(&pending.options, allow, option_id);
            let outcome = match selected_option {
                Some(opt_id) => json!({
                    "outcome": {
                        "outcome": "selected",
                        "optionId": opt_id,
                    }
                }),
                None => json!({
                    "outcome": {
                        "outcome": "cancelled",
                    }
                }),
            };

            self.rpc.respond_result(pending.rpc_id, outcome)?;

            self.state.emit(ThreadEvent::PermissionResolved {
                permission_id,
                allowed: allow,
            });
            self.state.emit(ThreadEvent::StatusChanged {
                status: if has_remaining {
                    ThreadStatus::WaitingApproval
                } else {
                    ThreadStatus::Running
                },
            });

            Ok(())
        })
    }

    fn set_model<'a>(&'a self, model_id: String) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.rpc
                .request_with_timeout(
                    "session/set_model",
                    json!({
                        "sessionId": self.session_id,
                        "modelId": model_id,
                    }),
                    HANDSHAKE_TIMEOUT,
                )
                .await?;

            *lock_or_recover(&self.state.active_model) = Some(model_id.clone());
            let models = lock_or_recover(&self.state.models).clone();
            self.state.emit(ThreadEvent::ModelsUpdated {
                active: Some(model_id),
                models,
            });

            Ok(())
        })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.shutting_down.store(true, Ordering::Release);
            {
                let mut tasks = lock_or_recover(&self.prompt_tasks);
                for handle in tasks.drain(..) {
                    handle.abort();
                }
            }
            self.rpc.shutdown().await;
            Ok(())
        })
    }
}

fn make_incoming_handler(state: Arc<AcpState>) -> IncomingHandler {
    Arc::new(move |msg: IncomingMessage, writer: RpcWriter| {
        let state = Arc::clone(&state);
        Box::pin(async move {
            match msg {
                IncomingMessage::Notification { method, params } => {
                    if method == "session/update" {
                        handle_session_update(&state, &params);
                    } else {
                        debug!(target: "neo_adapters::acp", method = %method, "ignoring ACP notification");
                    }
                }
                IncomingMessage::Request { id, method, params } => {
                    if method == "session/request_permission" {
                        handle_permission_request(&state, id, &params);
                    } else {
                        debug!(
                            target: "neo_adapters::acp",
                            method = %method,
                            "rejecting unsupported ACP server request"
                        );
                        let _ = writer.respond_error(
                            id,
                            -32601,
                            &format!("method not supported: {method}"),
                        );
                    }
                }
                IncomingMessage::Closed => {
                    debug!(target: "neo_adapters::acp", "ACP transport closed");
                }
            }
        })
    })
}

fn handle_session_update(state: &AcpState, params: &Value) {
    let update = params.get("update").unwrap_or(params);
    let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return;
    };

    match kind {
        "agent_message_chunk" => {
            if let Some(text) = extract_chunk_text(update)
                && !text.is_empty()
            {
                state.emit(ThreadEvent::TextDelta { text });
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = extract_chunk_text(update)
                && !text.is_empty()
            {
                state.emit(ThreadEvent::ThinkingDelta { text });
            }
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let title = update
                .get("title")
                .or_else(|| update.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("Tool call")
                .to_string();
            state.emit(ThreadEvent::ToolStart { call_id, title });
        }
        "tool_call_update" => {
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .map(String::from);
            let status = match update.get("status").and_then(Value::as_str) {
                Some("completed") => ToolCallStatus::Completed,
                Some("failed" | "error" | "cancelled") => ToolCallStatus::Failed,
                _ => ToolCallStatus::Running,
            };
            let (output, diff) = extract_tool_content_and_diff(update);
            state.emit(ThreadEvent::ToolUpdate {
                call_id,
                title,
                status,
                output,
                diff,
            });
        }
        "session_info_update" => {
            if let Some(title) = update.get("title").and_then(Value::as_str)
                && !title.is_empty()
            {
                state.emit(ThreadEvent::TitleUpdated {
                    title: title.to_string(),
                });
            }
        }
        "usage_update" => {
            let input_tokens = update
                .get("inputTokens")
                .or_else(|| update.get("input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output_tokens = update
                .get("outputTokens")
                .or_else(|| update.get("output_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total_tokens = update
                .get("totalTokens")
                .or_else(|| update.get("total_tokens"))
                .or_else(|| update.get("used"))
                .and_then(Value::as_u64)
                .unwrap_or(input_tokens.saturating_add(output_tokens));
            let context_window = update
                .get("size")
                .or_else(|| update.get("contextWindow"))
                .and_then(Value::as_u64);
            state.emit(ThreadEvent::UsageUpdated {
                usage: UsageStats {
                    input_tokens,
                    output_tokens,
                    total_tokens,
                    context_window,
                },
            });
        }
        other => {
            debug!(target: "neo_adapters::acp", update_kind = %other, "ignoring ACP session update");
        }
    }
}

fn handle_permission_request(state: &AcpState, rpc_id: Value, params: &Value) {
    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Permission requested")
        .to_string();
    let kind = tool_call
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    let detail = format_raw_input(tool_call.get("rawInput"));

    let options: Vec<PermissionOption> = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let id = item
                        .get("optionId")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)?
                        .to_string();
                    let label = item
                        .get("name")
                        .or_else(|| item.get("label"))
                        .and_then(Value::as_str)
                        .unwrap_or(&id)
                        .to_string();
                    let kind_str = item
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    let allow = if !kind_str.is_empty() {
                        kind_str.starts_with("allow")
                    } else {
                        let lower = id.to_ascii_lowercase();
                        lower.contains("allow")
                            || lower.contains("accept")
                            || lower.contains("approve")
                    };
                    Some(PermissionOption { id, label, allow })
                })
                .collect()
        })
        .unwrap_or_default();

    let seq = state.next_perm_seq.fetch_add(1, Ordering::Relaxed);
    let permission_id = format!("acp-perm-{seq}");

    lock_or_recover(&state.pending_permissions).insert(
        permission_id.clone(),
        PendingApproval {
            rpc_id,
            options: options.clone(),
        },
    );

    let request = PermissionRequest {
        id: permission_id,
        thread_id: state.thread_id.clone(),
        title,
        kind,
        detail,
        options,
    };

    state.emit(ThreadEvent::PermissionRequested { request });
    state.emit(ThreadEvent::StatusChanged {
        status: ThreadStatus::WaitingApproval,
    });
}

fn select_permission_option(
    options: &[PermissionOption],
    allow: bool,
    requested_option_id: Option<String>,
) -> Option<String> {
    if let Some(req_id) = requested_option_id
        && (options.is_empty() || options.iter().any(|o| o.id == req_id))
    {
        return Some(req_id);
    }
    if let Some(opt) = options.iter().find(|o| o.allow == allow) {
        return Some(opt.id.clone());
    }
    if allow {
        options.first().map(|o| o.id.clone())
    } else {
        None
    }
}

fn extract_session_id(result: &Value) -> Result<String, AdapterError> {
    result
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| AdapterError::Protocol("ACP session/new missing sessionId".to_string()))
}

fn parse_models(result: &Value) -> (Vec<ModelInfo>, Option<String>) {
    let Some(models_obj) = result.get("models") else {
        return (Vec::new(), None);
    };
    let available = models_obj
        .get("availableModels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let id = item
                        .get("modelId")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)?
                        .to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&id)
                        .to_string();
                    Some(ModelInfo { id, name })
                })
                .collect()
        })
        .unwrap_or_default();
    let current = models_obj
        .get("currentModelId")
        .and_then(Value::as_str)
        .map(String::from);
    (available, current)
}

fn parse_prompt_usage(result: &Value) -> Option<UsageStats> {
    let usage = result.get("usage")?;
    let input_tokens = usage
        .get("inputTokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("outputTokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = usage
        .get("totalTokens")
        .or_else(|| usage.get("total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    let context_window = usage
        .get("contextWindow")
        .or_else(|| usage.get("size"))
        .and_then(Value::as_u64);
    if input_tokens == 0 && output_tokens == 0 && total_tokens == 0 && context_window.is_none() {
        return None;
    }
    Some(UsageStats {
        input_tokens,
        output_tokens,
        total_tokens,
        context_window,
    })
}

fn extract_chunk_text(update: &Value) -> Option<String> {
    if let Some(content) = update.get("content") {
        if let Some(text) = content.get("text").and_then(Value::as_str) {
            return Some(text.to_string());
        }
        if let Some(s) = content.as_str() {
            return Some(s.to_string());
        }
        if let Some(arr) = content.as_array() {
            let mut combined = String::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    combined.push_str(t);
                }
            }
            if !combined.is_empty() {
                return Some(combined);
            }
        }
    }
    update.get("text").and_then(Value::as_str).map(String::from)
}

fn extract_tool_content_and_diff(update: &Value) -> (Option<String>, Option<String>) {
    let mut text_parts: Vec<String> = Vec::new();
    let mut diff_parts: Vec<String> = Vec::new();

    if let Some(content) = update.get("content") {
        match content {
            Value::Array(items) => {
                for item in items {
                    collect_tool_content_item(item, &mut text_parts, &mut diff_parts);
                }
            }
            Value::Object(_) => {
                collect_tool_content_item(content, &mut text_parts, &mut diff_parts);
            }
            Value::String(s) if !s.is_empty() => text_parts.push(s.clone()),
            _ => {}
        }
    }

    if text_parts.is_empty()
        && let Some(raw_output) = update.get("rawOutput")
        && !raw_output.is_null()
    {
        match raw_output {
            Value::String(s) if !s.is_empty() => text_parts.push(s.clone()),
            Value::Object(map) => {
                if let Some(s) = map
                    .get("output")
                    .or_else(|| map.get("stdout"))
                    .or_else(|| map.get("text"))
                    .and_then(Value::as_str)
                    && !s.is_empty()
                {
                    text_parts.push(s.to_string());
                } else if !map.is_empty() {
                    text_parts.push(raw_output.to_string());
                }
            }
            other => text_parts.push(other.to_string()),
        }
    }

    let output = if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.join("\n"))
    };
    let diff = if diff_parts.is_empty() {
        None
    } else {
        Some(diff_parts.join("\n"))
    };
    (output, diff)
}

fn collect_tool_content_item(
    item: &Value,
    text_parts: &mut Vec<String>,
    diff_parts: &mut Vec<String>,
) {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
    match item_type {
        "diff" => {
            if let Some(raw_diff) = item.get("diff").and_then(Value::as_str) {
                diff_parts.push(raw_diff.to_string());
            } else {
                let path = item
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let old_text = item
                    .get("oldText")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let new_text = item
                    .get("newText")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut rendered = format!("--- a/{path}\n+++ b/{path}\n");
                for line in old_text.lines() {
                    rendered.push('-');
                    rendered.push_str(line);
                    rendered.push('\n');
                }
                for line in new_text.lines() {
                    rendered.push('+');
                    rendered.push_str(line);
                    rendered.push('\n');
                }
                diff_parts.push(rendered.trim_end().to_string());
            }
        }
        "content" => {
            if let Some(inner) = item.get("content")
                && let Some(text) = inner.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                text_parts.push(text.to_string());
            }
        }
        _ => {
            if let Some(text) = item.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                text_parts.push(text.to_string());
            }
        }
    }
}

fn format_raw_input(raw_input: Option<&Value>) -> String {
    let Some(val) = raw_input else {
        return String::new();
    };
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if let Some(cmd) = map.get("command").and_then(Value::as_str) {
                cmd.to_string()
            } else if let Some(path) = map.get("path").and_then(Value::as_str) {
                path.to_string()
            } else {
                serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string())
            }
        }
        other => other.to_string(),
    }
}
