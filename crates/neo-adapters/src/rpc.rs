//! Shared line-delimited JSON-RPC 2.0 over stdio transport and process-group lifecycle guard.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

use crate::{AdapterError, BoxFuture};

/// Message pushed by the remote JSON-RPC server (or transport close notification).
#[derive(Debug, Clone)]
pub enum IncomingMessage {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Closed,
}

/// Async callback invoked in FIFO order for every incoming server notification or request.
pub type IncomingHandler =
    Arc<dyn Fn(IncomingMessage, RpcWriter) -> BoxFuture<'static, ()> + Send + Sync>;

/// Non-blocking cloneable writer handle for sending notifications or responses to the peer.
#[derive(Clone)]
pub struct RpcWriter {
    tx: mpsc::UnboundedSender<String>,
}

impl RpcWriter {
    /// Serializes a JSON value as a single line and queues it for transmission.
    pub fn send_raw(&self, payload: &Value) -> Result<(), AdapterError> {
        let line = serde_json::to_string(payload)?;
        self.tx.send(line).map_err(|_| AdapterError::Closed)
    }

    /// Sends a JSON-RPC 2.0 notification (`id` omitted).
    pub fn notify(&self, method: &str, params: Value) -> Result<(), AdapterError> {
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    /// Sends a JSON-RPC 2.0 success response for an incoming server request.
    pub fn respond_result(&self, id: Value, result: Value) -> Result<(), AdapterError> {
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
    }

    /// Sends a JSON-RPC 2.0 error response for an incoming server request.
    pub fn respond_error(&self, id: Value, code: i64, message: &str) -> Result<(), AdapterError> {
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            },
        }))
    }

    /// Returns `true` if the underlying writer task has terminated.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Owns a spawned agent child process and terminates its entire process group on shutdown or drop.
struct ChildGuard {
    child: Option<Child>,
    #[cfg(unix)]
    pgid: Option<i32>,
    killed: bool,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        #[cfg(unix)]
        let pgid = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|&p| p > 0);
        Self {
            child: Some(child),
            #[cfg(unix)]
            pgid,
            killed: false,
        }
    }

    fn kill_process_group(&mut self) {
        if self.killed {
            return;
        }
        self.killed = true;
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            let pid = nix::unistd::Pid::from_raw(pgid);
            let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
        }
    }

    async fn kill_and_wait(&mut self) {
        self.kill_process_group();
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_process_group();
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
    }
}

type PendingMap = HashMap<u64, oneshot::Sender<Result<Value, String>>>;

/// Bidirectional line-delimited JSON-RPC 2.0 client over stdio or arbitrary async I/O streams.
pub struct RpcClient {
    writer: RpcWriter,
    next_id: AtomicU64,
    pending: Arc<Mutex<PendingMap>>,
    child: tokio::sync::Mutex<Option<ChildGuard>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    closed: Arc<AtomicBool>,
}

impl RpcClient {
    /// Spawns a child command in its own process group with piped stdio and starts JSON-RPC tasks.
    pub fn spawn(
        command: &[String],
        cwd: &Path,
        handler: IncomingHandler,
    ) -> Result<Self, AdapterError> {
        let Some((program, args)) = command.split_first() else {
            return Err(AdapterError::Spawn("empty harness command".to_string()));
        };

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|err| {
            AdapterError::Spawn(format!("failed to spawn `{}`: {err}", command.join(" ")))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AdapterError::Spawn("child stdin unavailable".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AdapterError::Spawn("child stdout unavailable".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| AdapterError::Spawn("child stderr unavailable".to_string()))?;

        let label = program.clone();
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end();
                        if !trimmed.is_empty() {
                            debug!(target: "neo_adapters::stderr", program = %label, "{trimmed}");
                        }
                    }
                    Err(err) => {
                        debug!(target: "neo_adapters::stderr", program = %label, "stderr read error: {err}");
                        break;
                    }
                }
            }
        });

        let client = Self::from_io_with_child(
            stdout,
            stdin,
            handler,
            Some(ChildGuard::new(child)),
            vec![stderr_task],
        );
        Ok(client)
    }

    /// Attaches a JSON-RPC client to arbitrary async reader/writer streams (ideal for duplex tests).
    pub fn from_io<R, W>(reader: R, writer: W, handler: IncomingHandler) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_io_with_child(reader, writer, handler, None, Vec::new())
    }

    fn from_io_with_child<R, W>(
        reader: R,
        mut writer: W,
        handler: IncomingHandler,
        child: Option<ChildGuard>,
        mut extra_tasks: Vec<JoinHandle<()>>,
    ) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let rpc_writer = RpcWriter { tx };
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let writer_closed = Arc::clone(&closed);
        let writer_task = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                trace!(target: "neo_adapters::rpc", direction = "out", "{line}");
                if let Err(err) = writer.write_all(line.as_bytes()).await {
                    debug!(target: "neo_adapters::rpc", "stdin write failed: {err}");
                    break;
                }
                if let Err(err) = writer.write_all(b"\n").await {
                    debug!(target: "neo_adapters::rpc", "stdin newline write failed: {err}");
                    break;
                }
                if let Err(err) = writer.flush().await {
                    debug!(target: "neo_adapters::rpc", "stdin flush failed: {err}");
                    break;
                }
            }
            writer_closed.store(true, Ordering::Release);
            let _ = writer.shutdown().await;
        });

        let reader_pending = Arc::clone(&pending);
        let reader_closed = Arc::clone(&closed);
        let reader_writer = rpc_writer.clone();
        let reader_task = tokio::spawn(async move {
            let mut buf_reader = BufReader::new(reader);
            let mut line = String::new();
            loop {
                line.clear();
                match buf_reader.read_line(&mut line).await {
                    Ok(0) => {
                        debug!(target: "neo_adapters::rpc", "peer stdout closed (EOF)");
                        break;
                    }
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        trace!(target: "neo_adapters::rpc", direction = "in", "{trimmed}");
                        let msg: Value = match serde_json::from_str(trimmed) {
                            Ok(v) => v,
                            Err(err) => {
                                debug!(
                                    target: "neo_adapters::rpc",
                                    "ignoring non-JSON stdout line ({err}): {trimmed}"
                                );
                                continue;
                            }
                        };

                        let method = msg.get("method").and_then(Value::as_str);
                        let id = msg.get("id").filter(|v| !v.is_null());

                        match (method, id) {
                            (Some(method_str), Some(req_id)) => {
                                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                                handler(
                                    IncomingMessage::Request {
                                        id: req_id.clone(),
                                        method: method_str.to_string(),
                                        params,
                                    },
                                    reader_writer.clone(),
                                )
                                .await;
                            }
                            (Some(method_str), None) => {
                                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                                handler(
                                    IncomingMessage::Notification {
                                        method: method_str.to_string(),
                                        params,
                                    },
                                    reader_writer.clone(),
                                )
                                .await;
                            }
                            (None, Some(resp_id)) => {
                                let key = resp_id
                                    .as_u64()
                                    .or_else(|| resp_id.as_str().and_then(|s| s.parse().ok()));
                                if let Some(req_id) = key {
                                    let waiter = lock_or_recover(&reader_pending).remove(&req_id);
                                    if let Some(tx) = waiter {
                                        let outcome = parse_response_outcome(&msg);
                                        let _ = tx.send(outcome);
                                    } else {
                                        debug!(
                                            target: "neo_adapters::rpc",
                                            id = req_id,
                                            "received response for unknown request id"
                                        );
                                    }
                                }
                            }
                            (None, None) => {
                                debug!(
                                    target: "neo_adapters::rpc",
                                    "ignoring JSON object without method or id"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        warn!(target: "neo_adapters::rpc", "stdout read error: {err}");
                        break;
                    }
                }
            }

            reader_closed.store(true, Ordering::Release);
            drain_pending(&reader_pending);
            handler(IncomingMessage::Closed, reader_writer).await;
        });

        extra_tasks.push(writer_task);
        extra_tasks.push(reader_task);

        Self {
            writer: rpc_writer,
            next_id: AtomicU64::new(1),
            pending,
            child: tokio::sync::Mutex::new(child),
            tasks: Mutex::new(extra_tasks),
            closed,
        }
    }

    /// Returns a cloneable writer handle for sending notifications or responses.
    pub fn writer(&self) -> RpcWriter {
        self.writer.clone()
    }

    /// Returns `true` if the RPC transport has closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.writer.is_closed()
    }

    /// Sends a JSON-RPC 2.0 request and awaits its response without a timeout.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, AdapterError> {
        let (id, rx) = self.enqueue_request(method, params)?;
        match rx.await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(msg)) => Err(AdapterError::Protocol(msg)),
            Err(_) => {
                lock_or_recover(&self.pending).remove(&id);
                Err(AdapterError::Closed)
            }
        }
    }

    /// Sends a JSON-RPC 2.0 request and awaits its response up to `timeout`.
    pub async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, AdapterError> {
        let (id, rx) = self.enqueue_request(method, params)?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(msg))) => Err(AdapterError::Protocol(msg)),
            Ok(Err(_)) => {
                lock_or_recover(&self.pending).remove(&id);
                Err(AdapterError::Closed)
            }
            Err(_) => {
                lock_or_recover(&self.pending).remove(&id);
                Err(AdapterError::Timeout(format!(
                    "{method} did not complete within {}s",
                    timeout.as_secs()
                )))
            }
        }
    }

    fn enqueue_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u64, oneshot::Receiver<Result<Value, String>>), AdapterError> {
        if self.is_closed() {
            return Err(AdapterError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock_or_recover(&self.pending).insert(id, tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if let Err(err) = self.writer.send_raw(&payload) {
            lock_or_recover(&self.pending).remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    /// Sends a JSON-RPC 2.0 notification.
    pub fn notify(&self, method: &str, params: Value) -> Result<(), AdapterError> {
        if self.is_closed() {
            return Err(AdapterError::Closed);
        }
        self.writer.notify(method, params)
    }

    /// Replies to an incoming server request with a JSON-RPC 2.0 result.
    pub fn respond_result(&self, id: Value, result: Value) -> Result<(), AdapterError> {
        if self.is_closed() {
            return Err(AdapterError::Closed);
        }
        self.writer.respond_result(id, result)
    }

    /// Replies to an incoming server request with a JSON-RPC 2.0 error.
    pub fn respond_error(&self, id: Value, code: i64, message: &str) -> Result<(), AdapterError> {
        if self.is_closed() {
            return Err(AdapterError::Closed);
        }
        self.writer.respond_error(id, code, message)
    }

    /// Gracefully aborts transport tasks and terminates the child process group.
    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        {
            let mut tasks = lock_or_recover(&self.tasks);
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
        drain_pending(&self.pending);
        let mut child_guard = self.child.lock().await;
        if let Some(mut guard) = child_guard.take() {
            guard.kill_and_wait().await;
        }
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let mut tasks = lock_or_recover(&self.tasks);
        for handle in tasks.drain(..) {
            handle.abort();
        }
        drain_pending(&self.pending);
    }
}

fn parse_response_outcome(msg: &Value) -> Result<Value, String> {
    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_i64);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error");
        let data = err
            .get("data")
            .and_then(|d| d.as_str().map(String::from).or_else(|| Some(d.to_string())));
        let formatted = match (code, data) {
            (Some(c), Some(d)) if !d.is_empty() && d != "null" => {
                format!("JSON-RPC error {c}: {message} ({d})")
            }
            (Some(c), _) => format!("JSON-RPC error {c}: {message}"),
            (None, Some(d)) if !d.is_empty() && d != "null" => {
                format!("JSON-RPC error: {message} ({d})")
            }
            (None, _) => format!("JSON-RPC error: {message}"),
        };
        Err(formatted)
    } else {
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    }
}

fn drain_pending(pending: &Mutex<PendingMap>) {
    let mut map = lock_or_recover(pending);
    map.clear();
}

/// Acquires a `std::sync::Mutex` without panicking if poisoned.
pub(crate) fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
