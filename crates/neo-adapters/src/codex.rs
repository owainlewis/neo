//! Native OpenAI Codex persistent app-server stdio client (`codex app-server --listen stdio://`).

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
use tracing::{debug, warn};

use crate::rpc::{IncomingHandler, IncomingMessage, RpcClient, RpcWriter, lock_or_recover};
use crate::{AdapterError, AgentSession, BoxFuture, SessionHandle, SessionStartOptions};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);

struct PendingApproval {
    rpc_id: Value,
}

struct CodexState {
    thread_id: ThreadId,
    events: mpsc::UnboundedSender<ThreadEvent>,
    pending_permissions: Mutex<HashMap<PermissionId, PendingApproval>>,
    next_perm_seq: AtomicU64,
    active_turn_id: Mutex<Option<String>>,
    models: Mutex<Vec<ModelInfo>>,
    active_model: Mutex<Option<String>>,
}

impl CodexState {
    fn new(thread_id: ThreadId, events: mpsc::UnboundedSender<ThreadEvent>) -> Self {
        Self {
            thread_id,
            events,
            pending_permissions: Mutex::new(HashMap::new()),
            next_perm_seq: AtomicU64::new(1),
            active_turn_id: Mutex::new(None),
            models: Mutex::new(Vec::new()),
            active_model: Mutex::new(None),
        }
    }

    fn emit(&self, event: ThreadEvent) {
        let _ = self.events.send(event);
    }
}

/// Persistent bidirectional Codex app-server protocol client.
pub struct CodexClient {
    rpc: Arc<RpcClient>,
    remote_thread_id: String,
    state: Arc<CodexState>,
    shutting_down: Arc<AtomicBool>,
}

impl CodexClient {
    /// Spawns `codex app-server` and performs `initialize` -> `initialized` -> `thread/start`.
    pub async fn spawn(
        spec: &HarnessSpec,
        opts: SessionStartOptions,
        events: mpsc::UnboundedSender<ThreadEvent>,
    ) -> Result<SessionHandle, AdapterError> {
        let state = Arc::new(CodexState::new(opts.thread_id.clone(), events));
        let handler = make_incoming_handler(Arc::clone(&state));
        let rpc = RpcClient::spawn(&spec.command, &opts.cwd, handler)?;
        Self::handshake(rpc, state, opts).await
    }

    /// Connects a Codex client over arbitrary async streams (for deterministic tests).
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
        let state = Arc::new(CodexState::new(opts.thread_id.clone(), events));
        let handler = make_incoming_handler(Arc::clone(&state));
        let rpc = RpcClient::from_io(reader, writer, handler);
        Self::handshake(rpc, state, opts).await
    }

    async fn handshake(
        rpc: RpcClient,
        state: Arc<CodexState>,
        opts: SessionStartOptions,
    ) -> Result<SessionHandle, AdapterError> {
        let rpc = Arc::new(rpc);

        rpc.request_with_timeout(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "neo",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            RPC_TIMEOUT,
        )
        .await?;

        rpc.notify("initialized", json!({}))?;

        let initial_models = match rpc
            .request_with_timeout("model/list", json!({}), RPC_TIMEOUT)
            .await
        {
            Ok(res) => parse_model_list(&res),
            Err(err) => {
                debug!(target: "neo_adapters::codex", "model/list unavailable: {err}");
                Vec::new()
            }
        };

        let cwd_str = opts.cwd.to_string_lossy().to_string();
        let mut start_params = serde_json::Map::new();
        start_params.insert("cwd".to_string(), Value::String(cwd_str));
        start_params.insert(
            "approvalPolicy".to_string(),
            Value::String("on-request".to_string()),
        );
        if let Some(ref model) = opts.model {
            start_params.insert("model".to_string(), Value::String(model.clone()));
        }

        let (remote_thread_id, thread_res) = if let Some(resume_id) =
            opts.resume_session_id.as_ref()
        {
            match rpc
                .request_with_timeout(
                    "thread/resume",
                    json!({ "threadId": resume_id }),
                    RPC_TIMEOUT,
                )
                .await
            {
                Ok(res) => {
                    let tid = extract_thread_id(&res).unwrap_or_else(|| resume_id.clone());
                    (tid, res)
                }
                Err(err) => {
                    warn!(
                        thread_id = %resume_id,
                        "Codex thread/resume failed ({err}); falling back to thread/start"
                    );
                    let res = rpc
                        .request_with_timeout(
                            "thread/start",
                            Value::Object(start_params),
                            RPC_TIMEOUT,
                        )
                        .await?;
                    let tid = extract_thread_id(&res).ok_or_else(|| {
                        AdapterError::Protocol("Codex thread/start missing thread.id".to_string())
                    })?;
                    (tid, res)
                }
            }
        } else {
            let res = rpc
                .request_with_timeout("thread/start", Value::Object(start_params), RPC_TIMEOUT)
                .await?;
            let tid = extract_thread_id(&res).ok_or_else(|| {
                AdapterError::Protocol("Codex thread/start missing thread.id".to_string())
            })?;
            (tid, res)
        };

        let active_model = thread_res
            .get("model")
            .and_then(Value::as_str)
            .or_else(|| {
                thread_res
                    .get("thread")
                    .and_then(|t| t.get("model"))
                    .and_then(Value::as_str)
            })
            .map(String::from)
            .or(opts.model);

        *lock_or_recover(&state.models) = initial_models.clone();
        *lock_or_recover(&state.active_model) = active_model.clone();

        let client = Arc::new(Self {
            rpc,
            remote_thread_id: remote_thread_id.clone(),
            state,
            shutting_down: Arc::new(AtomicBool::new(false)),
        });

        Ok(SessionHandle {
            remote_session_id: Some(remote_thread_id),
            initial_models,
            active_model,
            session: client,
        })
    }
}

impl AgentSession for CodexClient {
    fn send_prompt<'a>(&'a self, prompt: String) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            if self.shutting_down.load(Ordering::Acquire) || self.rpc.is_closed() {
                return Err(AdapterError::Closed);
            }

            self.state.emit(ThreadEvent::TurnStarted);
            self.state.emit(ThreadEvent::StatusChanged {
                status: ThreadStatus::Running,
            });

            let mut params = serde_json::Map::new();
            params.insert(
                "threadId".to_string(),
                Value::String(self.remote_thread_id.clone()),
            );
            params.insert(
                "input".to_string(),
                json!([{
                    "type": "text",
                    "text": prompt,
                }]),
            );
            if let Some(model) = lock_or_recover(&self.state.active_model).clone() {
                params.insert("model".to_string(), Value::String(model));
            }

            match self
                .rpc
                .request_with_timeout("turn/start", Value::Object(params), RPC_TIMEOUT)
                .await
            {
                Ok(res) => {
                    let turn_id = res
                        .get("turn")
                        .and_then(|t| t.get("id"))
                        .or_else(|| res.get("turnId"))
                        .and_then(Value::as_str)
                        .map(String::from);
                    if let Some(tid) = turn_id {
                        *lock_or_recover(&self.state.active_turn_id) = Some(tid);
                    }
                    Ok(())
                }
                Err(err) => {
                    self.state.emit(ThreadEvent::Error {
                        message: err.to_string(),
                    });
                    self.state.emit(ThreadEvent::StatusChanged {
                        status: ThreadStatus::Error,
                    });
                    Err(err)
                }
            }
        })
    }

    fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            let turn_id = lock_or_recover(&self.state.active_turn_id).clone();
            let Some(turn_id) = turn_id else {
                return Ok(());
            };
            self.rpc
                .request_with_timeout(
                    "turn/interrupt",
                    json!({
                        "threadId": self.remote_thread_id,
                        "turnId": turn_id,
                    }),
                    RPC_TIMEOUT,
                )
                .await?;
            Ok(())
        })
    }

    fn respond_permission<'a>(
        &'a self,
        permission_id: String,
        allow: bool,
        _option_id: Option<String>,
    ) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            let (pending, has_remaining) = {
                let mut map = lock_or_recover(&self.state.pending_permissions);
                let pending = map.remove(&permission_id);
                (pending, !map.is_empty())
            };

            let Some(pending) = pending else {
                return Err(AdapterError::Protocol(format!(
                    "unknown Codex permission id: {permission_id}"
                )));
            };

            let decision = if allow { "accept" } else { "decline" };
            self.rpc
                .respond_result(pending.rpc_id, json!({ "decision": decision }))?;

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
            self.rpc.shutdown().await;
            Ok(())
        })
    }
}

fn make_incoming_handler(state: Arc<CodexState>) -> IncomingHandler {
    Arc::new(move |msg: IncomingMessage, writer: RpcWriter| {
        let state = Arc::clone(&state);
        Box::pin(async move {
            match msg {
                IncomingMessage::Notification { method, params } => {
                    handle_notification(&state, &method, &params);
                }
                IncomingMessage::Request { id, method, params } => {
                    handle_server_request(&state, &writer, id, &method, &params);
                }
                IncomingMessage::Closed => {
                    debug!(target: "neo_adapters::codex", "Codex transport closed");
                }
            }
        })
    })
}

fn handle_notification(state: &CodexState, method: &str, params: &Value) {
    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                state.emit(ThreadEvent::TextDelta {
                    text: delta.to_string(),
                });
            }
        }
        "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                state.emit(ThreadEvent::ThinkingDelta {
                    text: delta.to_string(),
                });
            }
        }
        "item/started" => {
            if let Some(item) = params.get("item")
                && let Some((call_id, title)) = parse_tool_item_header(item, params)
            {
                state.emit(ThreadEvent::ToolStart { call_id, title });
            }
        }
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
            let call_id = params
                .get("itemId")
                .or_else(|| params.get("callId"))
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let delta = params
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !delta.is_empty() {
                state.emit(ThreadEvent::ToolUpdate {
                    call_id,
                    title: None,
                    status: ToolCallStatus::Running,
                    output: Some(delta.to_string()),
                    diff: None,
                });
            }
        }
        "item/completed" => {
            if let Some(item) = params.get("item")
                && let Some((call_id, title)) = parse_tool_item_header(item, params)
            {
                let status = parse_item_status(item);
                let output = extract_item_output(item);
                let diff = extract_item_diff(item);
                state.emit(ThreadEvent::ToolUpdate {
                    call_id,
                    title: Some(title),
                    status,
                    output,
                    diff,
                });
            }
        }
        "thread/name/updated" => {
            if let Some(title) = params
                .get("threadName")
                .or_else(|| params.get("name"))
                .or_else(|| params.get("title"))
                .and_then(Value::as_str)
                && !title.is_empty()
            {
                state.emit(ThreadEvent::TitleUpdated {
                    title: title.to_string(),
                });
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(usage) = parse_token_usage(params) {
                state.emit(ThreadEvent::UsageUpdated { usage });
            }
        }
        "turn/completed" => {
            *lock_or_recover(&state.active_turn_id) = None;
            if let Some(err_msg) = params
                .get("turn")
                .and_then(|t| t.get("error"))
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                && !err_msg.is_empty()
            {
                state.emit(ThreadEvent::Error {
                    message: err_msg.to_string(),
                });
            }
            let stop_reason = params
                .get("turn")
                .and_then(|t| t.get("status"))
                .or_else(|| params.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_string();
            state.emit(ThreadEvent::TurnDone { stop_reason });
            state.emit(ThreadEvent::StatusChanged {
                status: ThreadStatus::Idle,
            });
        }
        "error" => {
            let message = params
                .get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .or_else(|| params.get("message").and_then(Value::as_str))
                .map(String::from)
                .unwrap_or_else(|| params.to_string());
            state.emit(ThreadEvent::Error { message });
        }
        other => {
            debug!(target: "neo_adapters::codex", method = %other, "ignoring Codex notification");
        }
    }
}

fn handle_server_request(
    state: &CodexState,
    writer: &RpcWriter,
    rpc_id: Value,
    method: &str,
    params: &Value,
) {
    let (title, kind, detail) = match method {
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            let cmd = extract_command_string(params);
            let title = if cmd.is_empty() {
                "Run command".to_string()
            } else {
                format!("Run: {cmd}")
            };
            let detail = params
                .get("reason")
                .and_then(Value::as_str)
                .map(|r| {
                    if cmd.is_empty() {
                        r.to_string()
                    } else {
                        format!("{cmd}\n{r}")
                    }
                })
                .unwrap_or(cmd);
            (title, "command".to_string(), detail)
        }
        "item/fileChange/requestApproval" | "applyPatchApproval" => {
            let title = "Approve file changes".to_string();
            let detail = params
                .get("reason")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| {
                    params
                        .get("grantRoot")
                        .and_then(Value::as_str)
                        .map(String::from)
                })
                .or_else(|| {
                    params
                        .get("fileChanges")
                        .and_then(|fc| serde_json::to_string_pretty(fc).ok())
                })
                .unwrap_or_default();
            (title, "file_change".to_string(), detail)
        }
        _ => {
            debug!(
                target: "neo_adapters::codex",
                method = %method,
                "rejecting unsupported Codex server request"
            );
            let _ =
                writer.respond_error(rpc_id, -32601, &format!("method not supported: {method}"));
            return;
        }
    };

    let seq = state.next_perm_seq.fetch_add(1, Ordering::Relaxed);
    let permission_id = format!("codex-perm-{seq}");

    lock_or_recover(&state.pending_permissions)
        .insert(permission_id.clone(), PendingApproval { rpc_id });

    let options = vec![
        PermissionOption {
            id: "accept".to_string(),
            label: "Allow".to_string(),
            allow: true,
        },
        PermissionOption {
            id: "decline".to_string(),
            label: "Deny".to_string(),
            allow: false,
        },
    ];

    state.emit(ThreadEvent::PermissionRequested {
        request: PermissionRequest {
            id: permission_id,
            thread_id: state.thread_id.clone(),
            title,
            kind,
            detail,
            options,
        },
    });
    state.emit(ThreadEvent::StatusChanged {
        status: ThreadStatus::WaitingApproval,
    });
}

fn extract_thread_id(result: &Value) -> Option<String> {
    result
        .get("thread")
        .and_then(|t| t.get("id"))
        .or_else(|| result.get("threadId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn parse_model_list(result: &Value) -> Vec<ModelInfo> {
    let items = result
        .get("data")
        .or_else(|| result.get("models"))
        .and_then(Value::as_array)
        .or_else(|| result.as_array());
    let Some(arr) = items else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item
                .get("id")
                .or_else(|| item.get("model"))
                .and_then(Value::as_str)?
                .to_string();
            let name = item
                .get("displayName")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            Some(ModelInfo { id, name })
        })
        .collect()
}

fn parse_tool_item_header(item: &Value, params: &Value) -> Option<(String, String)> {
    let item_type = item.get("type").and_then(Value::as_str)?;
    let call_id = item
        .get("id")
        .or_else(|| params.get("itemId"))
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();

    match item_type {
        "commandExecution" | "command_execution" => {
            let cmd = extract_command_string(item);
            let title = if cmd.is_empty() {
                "Run command".to_string()
            } else {
                cmd
            };
            Some((call_id, title))
        }
        "fileChange" | "file_change" => {
            let title = item
                .get("changes")
                .and_then(Value::as_array)
                .map(|changes| {
                    let paths: Vec<&str> = changes
                        .iter()
                        .filter_map(|c| c.get("path").and_then(Value::as_str))
                        .collect();
                    if paths.is_empty() {
                        "Edit files".to_string()
                    } else {
                        format!("Edit {}", paths.join(", "))
                    }
                })
                .unwrap_or_else(|| "Edit files".to_string());
            Some((call_id, title))
        }
        "mcpToolCall" | "mcp_tool_call" => {
            let server = item.get("server").and_then(Value::as_str);
            let tool = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str);
            let title = match (server, tool) {
                (Some(s), Some(t)) => format!("{s}/{t}"),
                (None, Some(t)) => t.to_string(),
                _ => "MCP tool".to_string(),
            };
            Some((call_id, title))
        }
        _ => None,
    }
}

fn extract_command_string(val: &Value) -> String {
    if let Some(cmd) = val.get("command") {
        if let Some(s) = cmd.as_str() {
            return s.to_string();
        }
        if let Some(arr) = cmd.as_array() {
            let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            if !parts.is_empty() {
                return parts.join(" ");
            }
        }
    }
    if let Some(cmd) = val.get("parsedCmd").and_then(Value::as_str) {
        return cmd.to_string();
    }
    String::new()
}

fn parse_item_status(item: &Value) -> ToolCallStatus {
    match item.get("status").and_then(Value::as_str) {
        Some("failed" | "declined" | "error" | "cancelled") => ToolCallStatus::Failed,
        Some("inProgress" | "in_progress" | "running") => ToolCallStatus::Running,
        _ => {
            if let Some(exit_code) = item.get("exitCode").and_then(Value::as_i64)
                && exit_code != 0
            {
                return ToolCallStatus::Failed;
            }
            ToolCallStatus::Completed
        }
    }
}

fn extract_item_output(item: &Value) -> Option<String> {
    for key in ["aggregatedOutput", "output", "stdout"] {
        if let Some(s) = item.get(key).and_then(Value::as_str)
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
    }
    if let Some(err) = item.get("error").filter(|v| !v.is_null()) {
        if let Some(msg) = err.get("message").and_then(Value::as_str) {
            return Some(msg.to_string());
        }
        if let Some(s) = err.as_str()
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
    }
    if let Some(result) = item.get("result").filter(|v| !v.is_null()) {
        if let Some(s) = result.as_str()
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
        if !result.is_null() {
            return Some(result.to_string());
        }
    }
    None
}

fn extract_item_diff(item: &Value) -> Option<String> {
    if let Some(diff) = item.get("diff").and_then(Value::as_str)
        && !diff.is_empty()
    {
        return Some(diff.to_string());
    }
    if let Some(changes) = item.get("changes").and_then(Value::as_array) {
        let mut diffs = Vec::new();
        for change in changes {
            if let Some(diff) = change.get("diff").and_then(Value::as_str)
                && !diff.is_empty()
            {
                diffs.push(diff.to_string());
            }
        }
        if !diffs.is_empty() {
            return Some(diffs.join("\n"));
        }
    }
    None
}

fn parse_token_usage(params: &Value) -> Option<UsageStats> {
    let token_usage = params
        .get("tokenUsage")
        .or_else(|| params.get("usage"))
        .unwrap_or(params);
    let breakdown = token_usage
        .get("total")
        .or_else(|| token_usage.get("last"))
        .unwrap_or(token_usage);

    let input_tokens = breakdown
        .get("inputTokens")
        .or_else(|| breakdown.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = breakdown
        .get("outputTokens")
        .or_else(|| breakdown.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = breakdown
        .get("totalTokens")
        .or_else(|| breakdown.get("total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    let context_window = token_usage
        .get("modelContextWindow")
        .or_else(|| token_usage.get("contextWindow"))
        .or_else(|| token_usage.get("context_window"))
        .or_else(|| params.get("modelContextWindow"))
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
