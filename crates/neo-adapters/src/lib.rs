//! Persistent bidirectional protocol adapters (`ACP` and `codex app-server`).

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use neo_protocol::{HarnessProtocol, HarnessSpec, ModelInfo, ThreadEvent, ThreadId};
use thiserror::Error;
use tokio::sync::mpsc;

pub mod acp;
pub mod codex;
pub mod rpc;

pub use acp::AcpClient;
pub use codex::CodexClient;

/// Boxed `Send` future alias used by object-safe [`AgentSession`] trait methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Errors returned by protocol adapters.
#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("failed to spawn agent process: {0}")]
    Spawn(String),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("agent session is closed")]
    Closed,

    #[error("request timed out: {0}")]
    Timeout(String),
}

/// Parameters for starting or resuming an agent session.
#[derive(Debug, Clone)]
pub struct SessionStartOptions {
    pub thread_id: ThreadId,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub resume_session_id: Option<String>,
}

/// Live session handle returned after a successful adapter handshake.
pub struct SessionHandle {
    pub remote_session_id: Option<String>,
    pub initial_models: Vec<ModelInfo>,
    pub active_model: Option<String>,
    pub session: Arc<dyn AgentSession>,
}

/// Object-safe bidirectional control interface for a live agent session.
pub trait AgentSession: Send + Sync {
    fn send_prompt<'a>(&'a self, prompt: String) -> BoxFuture<'a, Result<(), AdapterError>>;
    fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<(), AdapterError>>;
    fn respond_permission<'a>(
        &'a self,
        permission_id: String,
        allow: bool,
        option_id: Option<String>,
    ) -> BoxFuture<'a, Result<(), AdapterError>>;
    fn set_model<'a>(&'a self, model_id: String) -> BoxFuture<'a, Result<(), AdapterError>>;
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), AdapterError>>;
}

/// Spawns a local coding-agent harness and performs its protocol handshake.
pub async fn spawn_session(
    spec: &HarnessSpec,
    opts: SessionStartOptions,
    events: mpsc::UnboundedSender<ThreadEvent>,
) -> Result<SessionHandle, AdapterError> {
    match spec.protocol {
        HarnessProtocol::Acp => AcpClient::spawn(spec, opts, events).await,
        HarnessProtocol::CodexAppServer => CodexClient::spawn(spec, opts, events).await,
    }
}
