//! Multi-thread control plane and newline-delimited JSON Unix-socket server.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use neo_adapters::{
    AdapterError, AgentSession, BoxFuture, SessionHandle, SessionStartOptions, spawn_session,
};
use neo_protocol::{
    ClientCmd, DaemonMsg, HarnessSpec, ThreadEvent, ThreadId, ThreadStatus, ThreadSummary,
    ToolCallStatus, TranscriptItem, UsageStats, WorkspaceConfig, generate_thread_id,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::store::ThreadStore;
use crate::{DaemonError, worktree};

const BROADCAST_CAPACITY: usize = 4096;
const REVIEW_DIFF_CAP_BYTES: usize = 64 * 1024;
const HANDOFF_DIFF_CAP_BYTES: usize = 48 * 1024;
const HANDOFF_MAX_ITEMS: usize = 12;
const HANDOFF_ITEM_CHAR_CAP: usize = 1200;

/// Dependency-injectable factory for spawning backend agent sessions.
pub trait SessionFactory: Send + Sync {
    fn spawn<'a>(
        &'a self,
        spec: &'a HarnessSpec,
        opts: SessionStartOptions,
        events: mpsc::UnboundedSender<ThreadEvent>,
    ) -> BoxFuture<'a, Result<SessionHandle, AdapterError>>;
}

/// Default production factory delegating to [`neo_adapters::spawn_session`].
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultSessionFactory;

impl SessionFactory for DefaultSessionFactory {
    fn spawn<'a>(
        &'a self,
        spec: &'a HarnessSpec,
        opts: SessionStartOptions,
        events: mpsc::UnboundedSender<ThreadEvent>,
    ) -> BoxFuture<'a, Result<SessionHandle, AdapterError>> {
        Box::pin(spawn_session(spec, opts, events))
    }
}

/// Configuration for running [`Daemon`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub state_dir: PathBuf,
    pub workspace_config: WorkspaceConfig,
    pub version: String,
}

struct ActiveAssistant {
    text: String,
    thinking: String,
    timestamp: DateTime<Utc>,
}

struct ManagedThread {
    summary: ThreadSummary,
    items: Vec<TranscriptItem>,
    session: Option<Arc<dyn AgentSession>>,
    active_assistant: Option<ActiveAssistant>,
    active_tools: HashMap<String, usize>,
    pump_task: Option<JoinHandle<()>>,
}

impl ManagedThread {
    fn from_persisted(summary: ThreadSummary, items: Vec<TranscriptItem>) -> Self {
        Self {
            summary,
            items,
            session: None,
            active_assistant: None,
            active_tools: HashMap::new(),
            pump_task: None,
        }
    }

    fn flush_active_assistant(&mut self, store: &ThreadStore) {
        let Some(active) = self.active_assistant.take() else {
            return;
        };
        if active.text.is_empty() && active.thinking.is_empty() {
            return;
        }
        let item = TranscriptItem::Assistant {
            text: active.text,
            thinking: active.thinking,
            timestamp: active.timestamp,
        };
        self.items.push(item.clone());
        if let Err(err) = store.append_item(&self.summary.id, &item) {
            warn!(thread_id = %self.summary.id, error = %err, "failed to persist assistant item");
        }
    }

    fn flush_active_tools(&mut self, store: &ThreadStore) {
        let mut indices: Vec<usize> = self.active_tools.drain().map(|(_, idx)| idx).collect();
        indices.sort_unstable();
        for idx in indices {
            if let Some(item) = self.items.get(idx)
                && let Err(err) = store.append_item(&self.summary.id, item)
            {
                warn!(thread_id = %self.summary.id, error = %err, "failed to persist tool item");
            }
        }
    }

    fn snapshot_items(&self) -> Vec<TranscriptItem> {
        let mut out = self.items.clone();
        if let Some(active) = &self.active_assistant
            && (!active.text.is_empty() || !active.thinking.is_empty())
        {
            out.push(TranscriptItem::Assistant {
                text: active.text.clone(),
                thinking: active.thinking.clone(),
                timestamp: active.timestamp,
            });
        }
        out
    }
}

struct DaemonState {
    config: DaemonConfig,
    harnesses_override: Option<Vec<HarnessSpec>>,
    factory: Arc<dyn SessionFactory>,
    store: ThreadStore,
    threads: Mutex<HashMap<ThreadId, ManagedThread>>,
    broadcast_tx: broadcast::Sender<DaemonMsg>,
    cancel: CancellationToken,
}

impl DaemonState {
    fn resolve_harnesses(&self) -> Vec<HarnessSpec> {
        if let Some(override_list) = &self.harnesses_override {
            override_list.clone()
        } else {
            self.config.workspace_config.resolve_harnesses()
        }
    }

    fn resolve_available_harness(&self, harness_id: &str) -> Result<HarnessSpec, DaemonError> {
        let specs = self.resolve_harnesses();
        let Some(spec) = specs.into_iter().find(|s| s.id == harness_id) else {
            return Err(DaemonError::HarnessNotFound(harness_id.to_string()));
        };
        if !spec.available {
            return Err(DaemonError::HarnessUnavailable(harness_id.to_string()));
        }
        Ok(spec)
    }

    fn broadcast(&self, msg: DaemonMsg) {
        let _ = self.broadcast_tx.send(msg);
    }

    fn persist_summary(&self, summary: &ThreadSummary) {
        if let Err(err) = self.store.save_summary(summary) {
            warn!(thread_id = %summary.id, error = %err, "failed to persist thread summary");
        }
    }

    async fn sorted_summaries(&self) -> Vec<ThreadSummary> {
        let map = self.threads.lock().await;
        let mut list: Vec<ThreadSummary> = map.values().map(|t| t.summary.clone()).collect();
        list.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        list
    }
}

/// Multi-thread Neo daemon serving clients over a local Unix domain socket.
pub struct Daemon {
    config: DaemonConfig,
    factory: Arc<dyn SessionFactory>,
    harnesses_override: Option<Vec<HarnessSpec>>,
}

impl Daemon {
    pub fn new(config: DaemonConfig) -> Self {
        Self::with_factory(config, Arc::new(DefaultSessionFactory))
    }

    pub fn with_factory(config: DaemonConfig, factory: Arc<dyn SessionFactory>) -> Self {
        Self {
            config,
            factory,
            harnesses_override: None,
        }
    }

    /// Overrides automatic `PATH` harness discovery (useful for deterministic tests).
    pub fn with_harnesses(mut self, harnesses: Vec<HarnessSpec>) -> Self {
        self.harnesses_override = Some(harnesses);
        self
    }

    /// Binds the Unix socket, restores persisted threads, and serves clients until `cancel` fires.
    pub async fn serve(&self, cancel: CancellationToken) -> Result<(), DaemonError> {
        let listener = bind_unix_socket(&self.config.socket_path).await?;
        let store = ThreadStore::new(self.config.state_dir.join("threads"));

        let mut initial_threads = HashMap::new();
        for summary in store.list_threads()? {
            let items = match store.load_thread(&summary.id) {
                Ok(Some((_, items))) => items,
                _ => Vec::new(),
            };
            initial_threads.insert(
                summary.id.clone(),
                ManagedThread::from_persisted(summary, items),
            );
        }

        let (broadcast_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let state = Arc::new(DaemonState {
            config: self.config.clone(),
            harnesses_override: self.harnesses_override.clone(),
            factory: Arc::clone(&self.factory),
            store,
            threads: Mutex::new(initial_threads),
            broadcast_tx,
            cancel: cancel.clone(),
        });

        info!(
            socket = %self.config.socket_path.display(),
            version = %self.config.version,
            "neo daemon listening"
        );

        let mut client_tasks: Vec<JoinHandle<()>> = Vec::new();
        loop {
            tokio::select! {
                () = cancel.cancelled() => {
                    break;
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            client_tasks.retain(|h| !h.is_finished());
                            let state_clone = Arc::clone(&state);
                            client_tasks.push(tokio::spawn(async move {
                                handle_connection(state_clone, stream).await;
                            }));
                        }
                        Err(err) => {
                            warn!(error = %err, "unix socket accept error");
                        }
                    }
                }
            }
        }

        shutdown_all_threads(&state).await;
        for task in client_tasks {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(250), task).await;
        }
        let _ = tokio::fs::remove_file(&self.config.socket_path).await;
        info!("neo daemon stopped cleanly");
        Ok(())
    }
}

async fn bind_unix_socket(socket_path: &Path) -> Result<UnixListener, DaemonError> {
    if let Some(parent) = socket_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    if tokio::fs::symlink_metadata(socket_path).await.is_ok() {
        match UnixStream::connect(socket_path).await {
            Ok(_) => return Err(DaemonError::SocketInUse(socket_path.to_path_buf())),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::NotFound
                ) =>
            {
                match tokio::fs::remove_file(socket_path).await {
                    Ok(()) => {}
                    Err(rm_err) if rm_err.kind() == ErrorKind::NotFound => {}
                    Err(rm_err) => return Err(DaemonError::Io(rm_err)),
                }
            }
            Err(err) => return Err(DaemonError::Io(err)),
        }
    }

    let listener = UnixListener::bind(socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(listener)
}

async fn shutdown_all_threads(state: &Arc<DaemonState>) {
    let drained: Vec<ManagedThread> = {
        let mut map = state.threads.lock().await;
        map.drain().map(|(_, t)| t).collect()
    };

    for mut thread in drained {
        if let Some(pump) = thread.pump_task.take() {
            pump.abort();
        }
        thread.flush_active_assistant(&state.store);
        thread.flush_active_tools(&state.store);
        if matches!(
            thread.summary.status,
            ThreadStatus::Running | ThreadStatus::WaitingApproval
        ) {
            thread.summary.status = ThreadStatus::Idle;
            thread.summary.pending_permissions.clear();
            thread.summary.updated_at = Utc::now();
            state.persist_summary(&thread.summary);
        }
        if let Some(session) = thread.session.take()
            && let Err(err) = session.shutdown().await
        {
            warn!(thread_id = %thread.summary.id, error = %err, "adapter shutdown error");
        }
    }
}

async fn write_daemon_msg(writer: &mut OwnedWriteHalf, msg: &DaemonMsg) -> Result<(), DaemonError> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn handle_connection(state: Arc<DaemonState>, stream: UnixStream) {
    // Subscribe BEFORE reading any client commands so broadcasts triggered by this
    // client (e.g. ThreadCreated, Event) are never missed.
    let mut broadcast_rx = state.broadcast_tx.subscribe();
    let (read_half, mut write_half) = stream.into_split();
    let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<DaemonMsg>();
    let conn_cancel = state.cancel.child_token();

    let writer_cancel = conn_cancel.clone();
    let writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                maybe_direct = direct_rx.recv() => {
                    match maybe_direct {
                        Some(msg) => {
                            if write_daemon_msg(&mut write_half, &msg).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                () = writer_cancel.cancelled() => {
                    while let Ok(msg) = direct_rx.try_recv() {
                        if write_daemon_msg(&mut write_half, &msg).await.is_err() {
                            break;
                        }
                    }
                    break;
                }
                bcast_res = broadcast_rx.recv() => {
                    match bcast_res {
                        Ok(msg) => {
                            if write_daemon_msg(&mut write_half, &msg).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "ipc client broadcast channel lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    loop {
        line.clear();
        let read_res = tokio::select! {
            () = state.cancel.cancelled() => break,
            res = reader.read_line(&mut line) => res,
        };
        match read_res {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<ClientCmd>(trimmed) {
                    Ok(cmd) => {
                        dispatch_command(&state, cmd, &direct_tx).await;
                    }
                    Err(err) => {
                        let _ = direct_tx.send(DaemonMsg::Error {
                            message: format!("invalid command JSON: {err}"),
                        });
                    }
                }
            }
            Err(err) => {
                debug!(error = %err, "client socket read ended");
                break;
            }
        }
    }

    drop(direct_tx);
    conn_cancel.cancel();
    let _ = writer_task.await;
}

async fn dispatch_command(
    state: &Arc<DaemonState>,
    cmd: ClientCmd,
    direct_tx: &mpsc::UnboundedSender<DaemonMsg>,
) {
    match cmd {
        ClientCmd::Hello => {
            let harnesses = state.resolve_harnesses();
            let threads = state.sorted_summaries().await;
            let _ = direct_tx.send(DaemonMsg::Welcome {
                version: state.config.version.clone(),
                harnesses,
                threads,
            });
        }
        ClientCmd::Ping => {
            let _ = direct_tx.send(DaemonMsg::Pong);
        }
        ClientCmd::ListThreads => {
            let threads = state.sorted_summaries().await;
            let _ = direct_tx.send(DaemonMsg::Threads { threads });
        }
        ClientCmd::GetThread { thread_id } => match handle_get_thread(state, &thread_id).await {
            Ok(msg) => {
                let _ = direct_tx.send(msg);
            }
            Err(err) => {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        },
        ClientCmd::GetDiff { thread_id } => match handle_get_diff(state, &thread_id).await {
            Ok(msg) => {
                let _ = direct_tx.send(msg);
            }
            Err(err) => {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        },
        ClientCmd::CreateThread {
            harness_id,
            cwd,
            use_worktree,
            title,
            model,
            initial_prompt,
        } => {
            if let Err(err) = handle_create_thread(
                state,
                harness_id,
                cwd,
                use_worktree,
                title,
                model,
                initial_prompt,
            )
            .await
            {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        }
        ClientCmd::SendPrompt { thread_id, prompt } => {
            if let Err(err) = send_prompt_internal(state, &thread_id, prompt).await {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        }
        ClientCmd::CancelTurn { thread_id } => {
            if let Err(err) = handle_cancel_turn(state, &thread_id).await {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        }
        ClientCmd::ResolvePermission {
            thread_id,
            permission_id,
            allow,
            option_id,
        } => {
            if let Err(err) =
                handle_resolve_permission(state, &thread_id, permission_id, allow, option_id).await
            {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        }
        ClientCmd::SetModel {
            thread_id,
            model_id,
        } => {
            if let Err(err) = handle_set_model(state, &thread_id, model_id).await {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        }
        ClientCmd::CrossReview {
            source_thread_id,
            reviewer_harness_id,
        } => {
            if let Err(err) =
                handle_cross_review(state, &source_thread_id, &reviewer_harness_id).await
            {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        }
        ClientCmd::Handoff {
            source_thread_id,
            target_harness_id,
        } => {
            if let Err(err) = handle_handoff(state, &source_thread_id, &target_harness_id).await {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        }
        ClientCmd::WorktreeCommit { thread_id, message } => {
            let res = match handle_worktree_commit(state, &thread_id, &message).await {
                Ok(msg) => DaemonMsg::ActionResult {
                    ok: true,
                    message: msg,
                },
                Err(err) => DaemonMsg::ActionResult {
                    ok: false,
                    message: err.to_string(),
                },
            };
            let _ = direct_tx.send(res);
        }
        ClientCmd::WorktreeMerge { thread_id } => {
            let res = match handle_worktree_merge(state, &thread_id).await {
                Ok(msg) => DaemonMsg::ActionResult {
                    ok: true,
                    message: msg,
                },
                Err(err) => DaemonMsg::ActionResult {
                    ok: false,
                    message: err.to_string(),
                },
            };
            let _ = direct_tx.send(res);
        }
        ClientCmd::CloseThread {
            thread_id,
            remove_worktree,
        } => {
            if let Err(err) = handle_close_thread(state, &thread_id, remove_worktree).await {
                let _ = direct_tx.send(DaemonMsg::Error {
                    message: err.to_string(),
                });
            }
        }
        ClientCmd::ShutdownDaemon => {
            let _ = direct_tx.send(DaemonMsg::ActionResult {
                ok: true,
                message: "daemon shutting down".to_string(),
            });
            state.cancel.cancel();
        }
    }
}

async fn handle_get_thread(
    state: &Arc<DaemonState>,
    thread_id: &str,
) -> Result<DaemonMsg, DaemonError> {
    let cwd = {
        let map = state.threads.lock().await;
        let thread = map
            .get(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        thread.summary.cwd.clone()
    };

    let (stats, diff) = tokio::join!(worktree::diff_stats(&cwd), worktree::unified_diff(&cwd));

    let (summary, items) = {
        let mut map = state.threads.lock().await;
        let thread = map
            .get_mut(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        thread.summary.diff_stats = stats;
        (thread.summary.clone(), thread.snapshot_items())
    };

    Ok(DaemonMsg::ThreadDetail {
        summary,
        items,
        diff,
    })
}

async fn handle_get_diff(
    state: &Arc<DaemonState>,
    thread_id: &str,
) -> Result<DaemonMsg, DaemonError> {
    let cwd = {
        let map = state.threads.lock().await;
        let thread = map
            .get(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        thread.summary.cwd.clone()
    };

    let (stats, unified) = tokio::join!(worktree::diff_stats(&cwd), worktree::unified_diff(&cwd));

    {
        let mut map = state.threads.lock().await;
        if let Some(thread) = map.get_mut(thread_id) {
            thread.summary.diff_stats = stats;
        }
    }

    Ok(DaemonMsg::Diff {
        thread_id: thread_id.to_string(),
        stats,
        unified,
    })
}

struct SpawnThreadParams {
    thread_id: ThreadId,
    spec: HarnessSpec,
    repo_root: PathBuf,
    cwd: PathBuf,
    worktree_path: Option<PathBuf>,
    branch: Option<String>,
    base_branch: Option<String>,
    title: String,
    model: Option<String>,
    initial_prompt: Option<String>,
}

async fn handle_create_thread(
    state: &Arc<DaemonState>,
    harness_id: String,
    cwd: PathBuf,
    use_worktree: bool,
    title: Option<String>,
    model: Option<String>,
    initial_prompt: Option<String>,
) -> Result<ThreadSummary, DaemonError> {
    let spec = state.resolve_available_harness(&harness_id)?;
    let thread_id = generate_thread_id();
    let detected_repo = worktree::repo_root(&cwd).await;

    let (repo_root, thread_cwd, worktree_path, branch, base_branch) =
        if use_worktree && let Some(repo) = detected_repo.as_ref() {
            let worktrees_base = state.config.state_dir.join("worktrees");
            let info = worktree::create_worktree(repo, &worktrees_base, &thread_id).await?;
            (
                info.repo_root,
                info.worktree_path.clone(),
                Some(info.worktree_path),
                Some(info.branch),
                Some(info.base_branch),
            )
        } else {
            let root = detected_repo.unwrap_or_else(|| cwd.clone());
            let branch = worktree::current_branch(&cwd).await.ok();
            (root, cwd, None, branch, None)
        };

    let resolved_title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .or_else(|| initial_prompt.as_deref().and_then(derive_title_from_prompt))
        .unwrap_or_else(|| "New thread".to_string());

    spawn_attached_thread(
        state,
        SpawnThreadParams {
            thread_id,
            spec,
            repo_root,
            cwd: thread_cwd,
            worktree_path,
            branch,
            base_branch,
            title: resolved_title,
            model,
            initial_prompt,
        },
    )
    .await
}

async fn spawn_attached_thread(
    state: &Arc<DaemonState>,
    params: SpawnThreadParams,
) -> Result<ThreadSummary, DaemonError> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let handle = state
        .factory
        .spawn(
            &params.spec,
            SessionStartOptions {
                thread_id: params.thread_id.clone(),
                cwd: params.cwd.clone(),
                model: params.model.clone(),
                resume_session_id: None,
            },
            event_tx,
        )
        .await?;

    let diff_stats = worktree::diff_stats(&params.cwd).await;
    let now = Utc::now();
    let summary = ThreadSummary {
        id: params.thread_id.clone(),
        title: params.title,
        harness_id: params.spec.id,
        harness_label: params.spec.label,
        model: handle.active_model.or(params.model),
        available_models: handle.initial_models,
        repo_root: params.repo_root,
        cwd: params.cwd,
        worktree_path: params.worktree_path,
        branch: params.branch,
        base_branch: params.base_branch,
        remote_session_id: handle.remote_session_id,
        status: ThreadStatus::Idle,
        diff_stats,
        usage: UsageStats::default(),
        pending_permissions: Vec::new(),
        created_at: now,
        updated_at: now,
        last_error: None,
    };

    state.persist_summary(&summary);

    let pump_task = spawn_event_pump(Arc::clone(state), params.thread_id.clone(), event_rx);
    let managed = ManagedThread {
        summary: summary.clone(),
        items: Vec::new(),
        session: Some(handle.session),
        active_assistant: None,
        active_tools: HashMap::new(),
        pump_task: Some(pump_task),
    };

    {
        let mut map = state.threads.lock().await;
        map.insert(params.thread_id.clone(), managed);
    }

    state.broadcast(DaemonMsg::ThreadCreated {
        summary: summary.clone(),
    });

    if let Some(prompt) = params.initial_prompt
        && !prompt.trim().is_empty()
    {
        send_prompt_internal(state, &params.thread_id, prompt).await?;
    }

    Ok(summary)
}

async fn ensure_live_session(
    state: &Arc<DaemonState>,
    thread_id: &str,
) -> Result<Arc<dyn AgentSession>, DaemonError> {
    let resume_params = {
        let map = state.threads.lock().await;
        let thread = map
            .get(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        if let Some(session) = &thread.session {
            return Ok(Arc::clone(session));
        }
        (
            thread.summary.harness_id.clone(),
            thread.summary.cwd.clone(),
            thread.summary.model.clone(),
            thread.summary.remote_session_id.clone(),
        )
    };

    let (harness_id, cwd, model, resume_session_id) = resume_params;
    let spec = state.resolve_available_harness(&harness_id)?;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let handle = state
        .factory
        .spawn(
            &spec,
            SessionStartOptions {
                thread_id: thread_id.to_string(),
                cwd,
                model,
                resume_session_id,
            },
            event_tx,
        )
        .await?;

    let pump_task = spawn_event_pump(Arc::clone(state), thread_id.to_string(), event_rx);
    let session = Arc::clone(&handle.session);

    {
        let mut map = state.threads.lock().await;
        let thread = map
            .get_mut(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        if let Some(remote_id) = handle.remote_session_id {
            thread.summary.remote_session_id = Some(remote_id);
        }
        if !handle.initial_models.is_empty() {
            thread.summary.available_models = handle.initial_models;
        }
        if handle.active_model.is_some() {
            thread.summary.model = handle.active_model;
        }
        thread.session = Some(handle.session);
        thread.pump_task = Some(pump_task);
        state.persist_summary(&thread.summary);
    }

    Ok(session)
}

async fn send_prompt_internal(
    state: &Arc<DaemonState>,
    thread_id: &str,
    prompt: String,
) -> Result<(), DaemonError> {
    let session = ensure_live_session(state, thread_id).await?;

    let summary = {
        let mut map = state.threads.lock().await;
        let thread = map
            .get_mut(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        let now = Utc::now();
        let user_item = TranscriptItem::User {
            text: prompt.clone(),
            timestamp: now,
        };
        thread.items.push(user_item.clone());
        if let Err(err) = state.store.append_item(thread_id, &user_item) {
            warn!(thread_id = %thread_id, error = %err, "failed to persist user prompt");
        }
        if thread.summary.title == "New thread"
            && let Some(derived) = derive_title_from_prompt(&prompt)
        {
            thread.summary.title = derived;
        }
        thread.summary.status = ThreadStatus::Running;
        thread.summary.last_error = None;
        thread.summary.updated_at = now;
        state.persist_summary(&thread.summary);
        thread.summary.clone()
    };

    state.broadcast(DaemonMsg::ThreadUpdated { summary });

    if let Err(err) = session.send_prompt(prompt).await {
        let msg = err.to_string();
        let updated = {
            let mut map = state.threads.lock().await;
            if let Some(thread) = map.get_mut(thread_id) {
                thread.summary.status = ThreadStatus::Error;
                thread.summary.last_error = Some(msg.clone());
                thread.summary.updated_at = Utc::now();
                state.persist_summary(&thread.summary);
                Some(thread.summary.clone())
            } else {
                None
            }
        };
        state.broadcast(DaemonMsg::Event {
            thread_id: thread_id.to_string(),
            event: ThreadEvent::Error { message: msg },
        });
        if let Some(summary) = updated {
            state.broadcast(DaemonMsg::ThreadUpdated { summary });
        }
        return Err(DaemonError::Adapter(err));
    }

    Ok(())
}

async fn handle_cancel_turn(state: &Arc<DaemonState>, thread_id: &str) -> Result<(), DaemonError> {
    let session = {
        let map = state.threads.lock().await;
        let thread = map
            .get(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        thread.session.clone()
    };

    if let Some(session) = session {
        session.cancel().await?;
    }
    Ok(())
}

async fn handle_resolve_permission(
    state: &Arc<DaemonState>,
    thread_id: &str,
    permission_id: String,
    allow: bool,
    option_id: Option<String>,
) -> Result<(), DaemonError> {
    let session = {
        let map = state.threads.lock().await;
        let thread = map
            .get(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        thread.session.clone().ok_or_else(|| {
            DaemonError::Other(format!("thread '{thread_id}' has no active session"))
        })?
    };

    session
        .respond_permission(permission_id.clone(), allow, option_id)
        .await?;

    let updated = {
        let mut map = state.threads.lock().await;
        if let Some(thread) = map.get_mut(thread_id) {
            thread
                .summary
                .pending_permissions
                .retain(|p| p.id != permission_id);
            if thread.summary.pending_permissions.is_empty()
                && thread.summary.status == ThreadStatus::WaitingApproval
            {
                thread.summary.status = ThreadStatus::Running;
            }
            thread.summary.updated_at = Utc::now();
            state.persist_summary(&thread.summary);
            Some(thread.summary.clone())
        } else {
            None
        }
    };

    if let Some(summary) = updated {
        state.broadcast(DaemonMsg::ThreadUpdated { summary });
    }
    Ok(())
}

async fn handle_set_model(
    state: &Arc<DaemonState>,
    thread_id: &str,
    model_id: String,
) -> Result<(), DaemonError> {
    let session = {
        let map = state.threads.lock().await;
        let thread = map
            .get(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        thread.session.clone()
    };

    if let Some(session) = session {
        session.set_model(model_id.clone()).await?;
    }

    let updated = {
        let mut map = state.threads.lock().await;
        let thread = map
            .get_mut(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        thread.summary.model = Some(model_id);
        thread.summary.updated_at = Utc::now();
        state.persist_summary(&thread.summary);
        thread.summary.clone()
    };

    state.broadcast(DaemonMsg::ThreadUpdated { summary: updated });
    Ok(())
}

async fn handle_cross_review(
    state: &Arc<DaemonState>,
    source_thread_id: &str,
    reviewer_harness_id: &str,
) -> Result<ThreadSummary, DaemonError> {
    let spec = state.resolve_available_harness(reviewer_harness_id)?;

    let source = {
        let map = state.threads.lock().await;
        let thread = map
            .get(source_thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(source_thread_id.to_string()))?;
        thread.summary.clone()
    };

    let (stats, diff) = tokio::join!(
        worktree::diff_stats(&source.cwd),
        worktree::unified_diff(&source.cwd)
    );
    let diff_excerpt = truncate_str_bytes(&diff, REVIEW_DIFF_CAP_BYTES);
    let branch_label = source.branch.as_deref().unwrap_or("(detached)");
    let base_label = source.base_branch.as_deref().unwrap_or("HEAD");

    let prompt = format!(
        "You are performing a strict adversarial code review of work produced in another agent thread.\n\
         \n\
         - Source thread: {} ({})\n\
         - Branch: {} (base: {})\n\
         - Workspace: {}\n\
         - Diff stats: {} files changed, +{} insertions, -{} deletions\n\
         \n\
         INSTRUCTIONS:\n\
         1. Audit the changes below and inspect relevant files in the workspace.\n\
         2. Focus on real bugs, logic errors, edge cases, race conditions, security flaws, and regressions.\n\
         3. Cite exact file paths, line numbers, and concrete failure scenarios.\n\
         4. Do NOT edit any files or make commits; this is a read-only code review.\n\
         \n\
         ```diff\n\
         {}\n\
         ```",
        source.title,
        source.harness_label,
        branch_label,
        base_label,
        source.cwd.display(),
        stats.files_changed,
        stats.insertions,
        stats.deletions,
        if diff_excerpt.trim().is_empty() {
            "(no uncommitted diff against HEAD; inspect recent commits on the branch)"
        } else {
            diff_excerpt
        }
    );

    spawn_attached_thread(
        state,
        SpawnThreadParams {
            thread_id: generate_thread_id(),
            spec,
            repo_root: source.repo_root,
            cwd: source.cwd,
            worktree_path: source.worktree_path,
            branch: source.branch,
            base_branch: source.base_branch,
            title: format!("Review: {}", source.title),
            model: None,
            initial_prompt: Some(prompt),
        },
    )
    .await
}

async fn handle_handoff(
    state: &Arc<DaemonState>,
    source_thread_id: &str,
    target_harness_id: &str,
) -> Result<ThreadSummary, DaemonError> {
    let spec = state.resolve_available_harness(target_harness_id)?;

    let (source, items) = {
        let map = state.threads.lock().await;
        let thread = map
            .get(source_thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(source_thread_id.to_string()))?;
        (thread.summary.clone(), thread.snapshot_items())
    };

    let (stats, diff) = tokio::join!(
        worktree::diff_stats(&source.cwd),
        worktree::unified_diff(&source.cwd)
    );
    let diff_excerpt = truncate_str_bytes(&diff, HANDOFF_DIFF_CAP_BYTES);
    let transcript_brief = distill_transcript(&items);
    let branch_label = source.branch.as_deref().unwrap_or("(detached)");

    let prompt = format!(
        "# Agent Handoff Brief\n\
         \n\
         You are taking over an active task directly on the existing workspace/worktree.\n\
         \n\
         - Previous thread: {} ({})\n\
         - Branch: {}\n\
         - Workspace: {}\n\
         - Diff stats: {} files changed, +{} insertions, -{} deletions\n\
         \n\
         ## Recent Conversation & Tool Context\n\
         {}\n\
         \n\
         ## Current Uncommitted Diff\n\
         ```diff\n\
         {}\n\
         ```\n\
         \n\
         Please review the state above and continue seamlessly from where the previous agent left off.",
        source.title,
        source.harness_label,
        branch_label,
        source.cwd.display(),
        stats.files_changed,
        stats.insertions,
        stats.deletions,
        if transcript_brief.is_empty() {
            "(no prior transcript entries)".to_string()
        } else {
            transcript_brief
        },
        if diff_excerpt.trim().is_empty() {
            "(working tree clean)"
        } else {
            diff_excerpt
        }
    );

    spawn_attached_thread(
        state,
        SpawnThreadParams {
            thread_id: generate_thread_id(),
            spec,
            repo_root: source.repo_root,
            cwd: source.cwd,
            worktree_path: source.worktree_path,
            branch: source.branch,
            base_branch: source.base_branch,
            title: format!("Handoff: {}", source.title),
            model: None,
            initial_prompt: Some(prompt),
        },
    )
    .await
}

async fn handle_worktree_commit(
    state: &Arc<DaemonState>,
    thread_id: &str,
    message: &str,
) -> Result<String, DaemonError> {
    let cwd = {
        let map = state.threads.lock().await;
        let thread = map
            .get(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        thread.summary.cwd.clone()
    };

    let commit_summary = worktree::commit_all(&cwd, message).await?;
    let stats = worktree::diff_stats(&cwd).await;

    let updated = {
        let mut map = state.threads.lock().await;
        if let Some(thread) = map.get_mut(thread_id) {
            thread.summary.diff_stats = stats;
            thread.summary.updated_at = Utc::now();
            state.persist_summary(&thread.summary);
            Some(thread.summary.clone())
        } else {
            None
        }
    };

    state.broadcast(DaemonMsg::Event {
        thread_id: thread_id.to_string(),
        event: ThreadEvent::DiffUpdated { stats },
    });
    if let Some(summary) = updated {
        state.broadcast(DaemonMsg::ThreadUpdated { summary });
    }

    Ok(commit_summary)
}

async fn handle_worktree_merge(
    state: &Arc<DaemonState>,
    thread_id: &str,
) -> Result<String, DaemonError> {
    let (repo_root, branch, base_branch) = {
        let map = state.threads.lock().await;
        let thread = map
            .get(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        let branch = thread.summary.branch.clone().ok_or_else(|| {
            DaemonError::Git("thread does not have an isolated worktree branch".into())
        })?;
        let base_branch = thread.summary.base_branch.clone().ok_or_else(|| {
            DaemonError::Git("thread does not have a base branch to merge into".into())
        })?;
        if branch == base_branch {
            return Err(DaemonError::Git(format!(
                "thread branch '{branch}' is already the base branch"
            )));
        }
        (thread.summary.repo_root.clone(), branch, base_branch)
    };

    worktree::merge_into_base(&repo_root, &branch, &base_branch).await
}

async fn handle_close_thread(
    state: &Arc<DaemonState>,
    thread_id: &str,
    remove_wt: bool,
) -> Result<(), DaemonError> {
    let (mut thread, worktree_shared) = {
        let mut map = state.threads.lock().await;
        let thread = map
            .remove(thread_id)
            .ok_or_else(|| DaemonError::ThreadNotFound(thread_id.to_string()))?;
        let shared = thread.summary.worktree_path.as_ref().is_some_and(|wt| {
            map.values()
                .any(|other| other.summary.worktree_path.as_ref() == Some(wt))
        });
        (thread, shared)
    };

    if let Some(pump) = thread.pump_task.take() {
        pump.abort();
    }
    if let Some(session) = thread.session.take()
        && let Err(err) = session.shutdown().await
    {
        warn!(thread_id = %thread_id, error = %err, "adapter shutdown error on close");
    }

    if remove_wt
        && !worktree_shared
        && let Some(wt_path) = thread.summary.worktree_path.as_deref()
        && let Err(err) = worktree::remove_worktree(
            &thread.summary.repo_root,
            wt_path,
            thread.summary.branch.as_deref(),
        )
        .await
    {
        warn!(thread_id = %thread_id, error = %err, "failed to remove worktree on close");
    }

    if let Err(err) = state.store.delete_thread(thread_id) {
        warn!(thread_id = %thread_id, error = %err, "failed to delete thread ledger on close");
    }

    state.broadcast(DaemonMsg::ThreadRemoved {
        thread_id: thread_id.to_string(),
    });
    Ok(())
}

fn spawn_event_pump(
    state: Arc<DaemonState>,
    thread_id: ThreadId,
    mut rx: mpsc::UnboundedReceiver<ThreadEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let cancel = state.cancel.clone();
        loop {
            let next_event = tokio::select! {
                () = cancel.cancelled() => break,
                ev = rx.recv() => ev,
            };
            let Some(event) = next_event else {
                break;
            };
            process_thread_event(&state, &thread_id, event).await;
        }
    })
}

async fn process_thread_event(state: &Arc<DaemonState>, thread_id: &str, event: ThreadEvent) {
    let now = Utc::now();
    match event {
        ThreadEvent::TurnStarted => {
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    t.summary.status = ThreadStatus::Running;
                    t.summary.last_error = None;
                    t.summary.updated_at = now;
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::TurnStarted,
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
        ThreadEvent::TextDelta { text } => {
            {
                let mut map = state.threads.lock().await;
                if let Some(t) = map.get_mut(thread_id) {
                    let active = t.active_assistant.get_or_insert_with(|| ActiveAssistant {
                        text: String::new(),
                        thinking: String::new(),
                        timestamp: now,
                    });
                    active.text.push_str(&text);
                    t.summary.updated_at = now;
                }
            }
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::TextDelta { text },
            });
        }
        ThreadEvent::ThinkingDelta { text } => {
            {
                let mut map = state.threads.lock().await;
                if let Some(t) = map.get_mut(thread_id) {
                    let active = t.active_assistant.get_or_insert_with(|| ActiveAssistant {
                        text: String::new(),
                        thinking: String::new(),
                        timestamp: now,
                    });
                    active.thinking.push_str(&text);
                    t.summary.updated_at = now;
                }
            }
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::ThinkingDelta { text },
            });
        }
        ThreadEvent::ToolStart { call_id, title } => {
            {
                let mut map = state.threads.lock().await;
                if let Some(t) = map.get_mut(thread_id) {
                    t.flush_active_assistant(&state.store);
                    let idx = t.items.len();
                    t.items.push(TranscriptItem::Tool {
                        call_id: call_id.clone(),
                        title: title.clone(),
                        status: ToolCallStatus::Running,
                        output: None,
                        diff: None,
                        timestamp: now,
                    });
                    t.active_tools.insert(call_id.clone(), idx);
                    t.summary.updated_at = now;
                }
            }
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::ToolStart { call_id, title },
            });
        }
        ThreadEvent::ToolUpdate {
            call_id,
            title,
            status,
            output,
            diff,
        } => {
            let should_refresh_diff = status != ToolCallStatus::Running || diff.is_some();
            let cwd = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    let idx = if let Some(&existing_idx) = t.active_tools.get(&call_id) {
                        existing_idx
                    } else {
                        t.flush_active_assistant(&state.store);
                        let new_idx = t.items.len();
                        t.items.push(TranscriptItem::Tool {
                            call_id: call_id.clone(),
                            title: title.clone().unwrap_or_else(|| call_id.clone()),
                            status,
                            output: None,
                            diff: None,
                            timestamp: now,
                        });
                        t.active_tools.insert(call_id.clone(), new_idx);
                        new_idx
                    };

                    if let Some(TranscriptItem::Tool {
                        title: item_title,
                        status: item_status,
                        output: item_output,
                        diff: item_diff,
                        ..
                    }) = t.items.get_mut(idx)
                    {
                        if let Some(new_title) = &title {
                            *item_title = new_title.clone();
                        }
                        *item_status = status;
                        if let Some(new_out) = &output {
                            if status == ToolCallStatus::Running {
                                match item_output {
                                    Some(existing) => existing.push_str(new_out),
                                    None => *item_output = Some(new_out.clone()),
                                }
                            } else if !new_out.is_empty() {
                                *item_output = Some(new_out.clone());
                            }
                        }
                        if let Some(new_diff) = &diff {
                            *item_diff = Some(new_diff.clone());
                        }
                    }

                    if status != ToolCallStatus::Running {
                        t.active_tools.remove(&call_id);
                        if let Some(finalized) = t.items.get(idx)
                            && let Err(err) = state.store.append_item(thread_id, finalized)
                        {
                            warn!(thread_id = %thread_id, error = %err, "failed to persist tool item");
                        }
                    }

                    t.summary.updated_at = now;
                    t.summary.cwd.clone()
                })
            };

            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::ToolUpdate {
                    call_id,
                    title,
                    status,
                    output,
                    diff,
                },
            });

            if should_refresh_diff && let Some(cwd) = cwd {
                refresh_and_broadcast_diff(state, thread_id, &cwd).await;
            }
        }
        ThreadEvent::PermissionRequested { mut request } => {
            if request.thread_id.is_empty() {
                request.thread_id = thread_id.to_string();
            }
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    if !t
                        .summary
                        .pending_permissions
                        .iter()
                        .any(|p| p.id == request.id)
                    {
                        t.summary.pending_permissions.push(request.clone());
                    }
                    t.summary.status = ThreadStatus::WaitingApproval;
                    t.summary.updated_at = now;
                    state.persist_summary(&t.summary);
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::PermissionRequested { request },
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
        ThreadEvent::PermissionResolved {
            permission_id,
            allowed,
        } => {
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    t.summary
                        .pending_permissions
                        .retain(|p| p.id != permission_id);
                    if t.summary.pending_permissions.is_empty()
                        && t.summary.status == ThreadStatus::WaitingApproval
                    {
                        t.summary.status = ThreadStatus::Running;
                    }
                    t.summary.updated_at = now;
                    state.persist_summary(&t.summary);
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::PermissionResolved {
                    permission_id,
                    allowed,
                },
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
        ThreadEvent::TitleUpdated { title } => {
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    t.summary.title = title.clone();
                    t.summary.updated_at = now;
                    state.persist_summary(&t.summary);
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::TitleUpdated { title },
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
        ThreadEvent::UsageUpdated { usage } => {
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    t.summary.usage = usage;
                    t.summary.updated_at = now;
                    state.persist_summary(&t.summary);
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::UsageUpdated { usage },
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
        ThreadEvent::ModelsUpdated { active, models } => {
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    if active.is_some() {
                        t.summary.model = active.clone();
                    }
                    t.summary.available_models = models.clone();
                    t.summary.updated_at = now;
                    state.persist_summary(&t.summary);
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::ModelsUpdated { active, models },
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
        ThreadEvent::DiffUpdated { stats } => {
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    t.summary.diff_stats = stats;
                    t.summary.updated_at = now;
                    state.persist_summary(&t.summary);
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::DiffUpdated { stats },
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
        ThreadEvent::StatusChanged { status } => {
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    t.summary.status = status;
                    t.summary.updated_at = now;
                    state.persist_summary(&t.summary);
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::StatusChanged { status },
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
        ThreadEvent::TurnDone { stop_reason } => {
            let cwd = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    t.flush_active_assistant(&state.store);
                    t.flush_active_tools(&state.store);
                    t.summary.status = ThreadStatus::Idle;
                    t.summary.updated_at = now;
                    t.summary.cwd.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::TurnDone { stop_reason },
            });
            if let Some(cwd) = cwd {
                refresh_and_broadcast_diff(state, thread_id, &cwd).await;
            }
        }
        ThreadEvent::Error { message } => {
            let updated = {
                let mut map = state.threads.lock().await;
                map.get_mut(thread_id).map(|t| {
                    t.flush_active_assistant(&state.store);
                    t.summary.status = ThreadStatus::Error;
                    t.summary.last_error = Some(message.clone());
                    t.summary.updated_at = now;
                    state.persist_summary(&t.summary);
                    t.summary.clone()
                })
            };
            state.broadcast(DaemonMsg::Event {
                thread_id: thread_id.to_string(),
                event: ThreadEvent::Error { message },
            });
            if let Some(summary) = updated {
                state.broadcast(DaemonMsg::ThreadUpdated { summary });
            }
        }
    }
}

async fn refresh_and_broadcast_diff(state: &Arc<DaemonState>, thread_id: &str, cwd: &Path) {
    let stats = worktree::diff_stats(cwd).await;
    let updated = {
        let mut map = state.threads.lock().await;
        map.get_mut(thread_id).map(|t| {
            t.summary.diff_stats = stats;
            t.summary.updated_at = Utc::now();
            state.persist_summary(&t.summary);
            t.summary.clone()
        })
    };
    state.broadcast(DaemonMsg::Event {
        thread_id: thread_id.to_string(),
        event: ThreadEvent::DiffUpdated { stats },
    });
    if let Some(summary) = updated {
        state.broadcast(DaemonMsg::ThreadUpdated { summary });
    }
}

fn derive_title_from_prompt(prompt: &str) -> Option<String> {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut title = String::new();
    for ch in first_line.chars().take(60) {
        title.push(ch);
    }
    if first_line.chars().count() > 60 {
        title.push_str("...");
    }
    Some(title)
}

fn truncate_str_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn distill_transcript(items: &[TranscriptItem]) -> String {
    let start = items.len().saturating_sub(HANDOFF_MAX_ITEMS);
    let mut out = String::new();
    for item in &items[start..] {
        match item {
            TranscriptItem::User { text, .. } => {
                out.push_str("- **User**: ");
                push_clipped(&mut out, text, HANDOFF_ITEM_CHAR_CAP);
                out.push('\n');
            }
            TranscriptItem::Assistant { text, .. } => {
                out.push_str("- **Assistant**: ");
                push_clipped(&mut out, text, HANDOFF_ITEM_CHAR_CAP);
                out.push('\n');
            }
            TranscriptItem::Tool {
                title,
                status,
                output,
                ..
            } => {
                out.push_str(&format!("- **Tool** ({status:?}) `{title}`"));
                if let Some(output_text) = output
                    && !output_text.trim().is_empty()
                {
                    out.push_str(": ");
                    push_clipped(&mut out, output_text.trim(), 300);
                }
                out.push('\n');
            }
            TranscriptItem::System { text, .. } => {
                out.push_str("- **System**: ");
                push_clipped(&mut out, text, 300);
                out.push('\n');
            }
        }
    }
    out
}

fn push_clipped(dst: &mut String, text: &str, max_chars: usize) {
    for (count, ch) in text.chars().enumerate() {
        if count >= max_chars {
            dst.push_str("...");
            return;
        }
        dst.push(ch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use neo_protocol::{
        HarnessProtocol, ModelInfo, PermissionOption, PermissionRequest, ThreadStatus,
    };

    use crate::client::DaemonClient;

    #[derive(Debug, Clone)]
    struct RecordedPrompt {
        harness_id: String,
        cwd: PathBuf,
        prompt: String,
    }

    #[derive(Debug, Clone)]
    struct RecordedPermission {
        thread_id: ThreadId,
        permission_id: String,
        allow: bool,
        option_id: Option<String>,
    }

    struct MockSession {
        thread_id: ThreadId,
        harness_id: String,
        cwd: PathBuf,
        events: mpsc::UnboundedSender<ThreadEvent>,
        prompts: Arc<StdMutex<Vec<RecordedPrompt>>>,
        permissions: Arc<StdMutex<Vec<RecordedPermission>>>,
        shutdown_count: Arc<StdMutex<usize>>,
    }

    impl AgentSession for MockSession {
        fn send_prompt<'a>(&'a self, prompt: String) -> BoxFuture<'a, Result<(), AdapterError>> {
            Box::pin(async move {
                self.prompts.lock().unwrap().push(RecordedPrompt {
                    harness_id: self.harness_id.clone(),
                    cwd: self.cwd.clone(),
                    prompt: prompt.clone(),
                });

                let _ = self.events.send(ThreadEvent::TurnStarted);
                if prompt.trim().starts_with("NEED_PERMISSION") {
                    let _ = self.events.send(ThreadEvent::PermissionRequested {
                        request: PermissionRequest {
                            id: "perm-1".to_string(),
                            thread_id: self.thread_id.clone(),
                            title: "Run tests".to_string(),
                            kind: "command".to_string(),
                            detail: "cargo test".to_string(),
                            options: vec![
                                PermissionOption {
                                    id: "allow-once".to_string(),
                                    label: "Allow once".to_string(),
                                    allow: true,
                                },
                                PermissionOption {
                                    id: "deny".to_string(),
                                    label: "Deny".to_string(),
                                    allow: false,
                                },
                            ],
                        },
                    });
                    return Ok(());
                }

                let _ = self.events.send(ThreadEvent::ThinkingDelta {
                    text: "analyzing...".to_string(),
                });
                let _ = self.events.send(ThreadEvent::TextDelta {
                    text: format!("[{}] reply to: ", self.harness_id),
                });
                let _ = self.events.send(ThreadEvent::TextDelta {
                    text: prompt.lines().next().unwrap_or_default().to_string(),
                });
                let _ = self.events.send(ThreadEvent::TurnDone {
                    stop_reason: "end_turn".to_string(),
                });
                Ok(())
            })
        }

        fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<(), AdapterError>> {
            Box::pin(async move {
                let _ = self.events.send(ThreadEvent::TurnDone {
                    stop_reason: "cancelled".to_string(),
                });
                Ok(())
            })
        }

        fn respond_permission<'a>(
            &'a self,
            permission_id: String,
            allow: bool,
            option_id: Option<String>,
        ) -> BoxFuture<'a, Result<(), AdapterError>> {
            Box::pin(async move {
                self.permissions.lock().unwrap().push(RecordedPermission {
                    thread_id: self.thread_id.clone(),
                    permission_id: permission_id.clone(),
                    allow,
                    option_id,
                });
                let _ = self.events.send(ThreadEvent::PermissionResolved {
                    permission_id,
                    allowed: allow,
                });
                let _ = self.events.send(ThreadEvent::TextDelta {
                    text: if allow {
                        "permission granted".to_string()
                    } else {
                        "permission denied".to_string()
                    },
                });
                let _ = self.events.send(ThreadEvent::TurnDone {
                    stop_reason: "end_turn".to_string(),
                });
                Ok(())
            })
        }

        fn set_model<'a>(&'a self, model_id: String) -> BoxFuture<'a, Result<(), AdapterError>> {
            Box::pin(async move {
                let _ = self.events.send(ThreadEvent::ModelsUpdated {
                    active: Some(model_id),
                    models: vec![],
                });
                Ok(())
            })
        }

        fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), AdapterError>> {
            Box::pin(async move {
                *self.shutdown_count.lock().unwrap() += 1;
                Ok(())
            })
        }
    }

    #[derive(Default)]
    struct MockSessionFactory {
        prompts: Arc<StdMutex<Vec<RecordedPrompt>>>,
        permissions: Arc<StdMutex<Vec<RecordedPermission>>>,
        shutdown_count: Arc<StdMutex<usize>>,
        spawn_count: Arc<StdMutex<usize>>,
    }

    impl SessionFactory for MockSessionFactory {
        fn spawn<'a>(
            &'a self,
            spec: &'a HarnessSpec,
            opts: SessionStartOptions,
            events: mpsc::UnboundedSender<ThreadEvent>,
        ) -> BoxFuture<'a, Result<SessionHandle, AdapterError>> {
            let prompts = Arc::clone(&self.prompts);
            let permissions = Arc::clone(&self.permissions);
            let shutdown_count = Arc::clone(&self.shutdown_count);
            let spawn_count = Arc::clone(&self.spawn_count);
            let harness_id = spec.id.clone();

            Box::pin(async move {
                *spawn_count.lock().unwrap() += 1;
                let session: Arc<dyn AgentSession> = Arc::new(MockSession {
                    thread_id: opts.thread_id.clone(),
                    harness_id: harness_id.clone(),
                    cwd: opts.cwd.clone(),
                    events,
                    prompts,
                    permissions,
                    shutdown_count,
                });
                Ok(SessionHandle {
                    remote_session_id: Some(format!("remote-{harness_id}-{}", opts.thread_id)),
                    initial_models: vec![ModelInfo {
                        id: "mock-model-1".to_string(),
                        name: "Mock Model 1".to_string(),
                    }],
                    active_model: opts.model.or_else(|| Some("mock-model-1".to_string())),
                    session,
                })
            })
        }
    }

    async fn init_git_repo(dir: &Path) {
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Neo Test"][..],
            &["config", "user.email", "neo@example.com"][..],
            &["config", "commit.gpgsign", "false"][..],
        ] {
            let status = tokio::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        tokio::fs::write(dir.join("hello.rs"), "fn main() {}\n")
            .await
            .unwrap();
        for args in [&["add", "-A"][..], &["commit", "-m", "init"][..]] {
            let status = tokio::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
    }

    fn test_harnesses() -> Vec<HarnessSpec> {
        vec![
            HarnessSpec {
                id: "agy".to_string(),
                label: "Antigravity (ACP)".to_string(),
                protocol: HarnessProtocol::Acp,
                command: vec!["agy".to_string(), "acp".to_string()],
                available: true,
            },
            HarnessSpec {
                id: "codex".to_string(),
                label: "Codex (app-server)".to_string(),
                protocol: HarnessProtocol::CodexAppServer,
                command: vec!["codex".to_string(), "app-server".to_string()],
                available: true,
            },
        ]
    }

    async fn recv_until<F>(client: &mut DaemonClient, mut pred: F) -> DaemonMsg
    where
        F: FnMut(&DaemonMsg) -> bool,
    {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(msg) = client.recv().await {
                if pred(&msg) {
                    return msg;
                }
            }
            panic!("daemon client closed before matching message arrived");
        })
        .await
        .expect("timed out waiting for expected DaemonMsg")
    }

    #[tokio::test]
    async fn full_daemon_lifecycle_streaming_permissions_review_handoff_and_shutdown() {
        let state_dir = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        init_git_repo(repo_dir.path()).await;

        let socket_path = state_dir.path().join("d.sock");
        let factory = Arc::new(MockSessionFactory::default());
        let daemon = Daemon::with_factory(
            DaemonConfig {
                socket_path: socket_path.clone(),
                state_dir: state_dir.path().to_path_buf(),
                workspace_config: WorkspaceConfig::default(),
                version: "2.0.0-test".to_string(),
            },
            factory.clone(),
        )
        .with_harnesses(test_harnesses());

        let cancel = CancellationToken::new();
        let serve_cancel = cancel.clone();
        let server_handle = tokio::spawn(async move { daemon.serve(serve_cancel).await });

        // Wait for socket to become connectable.
        let mut client1 = loop {
            match DaemonClient::connect(&socket_path).await {
                Ok(c) => break c,
                Err(_) => tokio::time::sleep(Duration::from_millis(15)).await,
            }
        };
        let mut client2 = DaemonClient::connect(&socket_path).await.unwrap();

        // 1. Hello & Ping
        client1.send(&ClientCmd::Hello).await.unwrap();
        let welcome = recv_until(&mut client1, |m| matches!(m, DaemonMsg::Welcome { .. })).await;
        match welcome {
            DaemonMsg::Welcome {
                version,
                harnesses,
                threads,
            } => {
                assert_eq!(version, "2.0.0-test");
                assert_eq!(harnesses.len(), 2);
                assert!(threads.is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }

        client2.send(&ClientCmd::Ping).await.unwrap();
        let pong = recv_until(&mut client2, |m| matches!(m, DaemonMsg::Pong)).await;
        assert_eq!(pong, DaemonMsg::Pong);

        // 2. CreateThread with real git worktree
        client1
            .send(&ClientCmd::CreateThread {
                harness_id: "agy".to_string(),
                cwd: repo_dir.path().to_path_buf(),
                use_worktree: true,
                title: Some("Implement feature".to_string()),
                model: None,
                initial_prompt: None,
            })
            .await
            .unwrap();

        let created_c1 = recv_until(&mut client1, |m| {
            matches!(m, DaemonMsg::ThreadCreated { .. })
        })
        .await;
        let created_c2 = recv_until(&mut client2, |m| {
            matches!(m, DaemonMsg::ThreadCreated { .. })
        })
        .await;

        let summary = match created_c1 {
            DaemonMsg::ThreadCreated { summary } => summary,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(
            created_c2,
            DaemonMsg::ThreadCreated {
                summary: summary.clone()
            }
        );
        let thread_id = summary.id.clone();
        let wt_path = summary.worktree_path.clone().unwrap();
        assert!(wt_path.is_dir());
        assert_eq!(summary.cwd, wt_path);
        assert_eq!(
            summary.branch.as_deref(),
            Some(format!("neo/{thread_id}").as_str())
        );

        // 3. SendPrompt -> live streaming broadcast to BOTH concurrent clients
        client1
            .send(&ClientCmd::SendPrompt {
                thread_id: thread_id.clone(),
                prompt: "Hello world".to_string(),
            })
            .await
            .unwrap();

        let ev1 = recv_until(&mut client1, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id: tid,
                    event: ThreadEvent::TurnDone { .. }
                } if tid == &thread_id
            )
        })
        .await;
        let ev2 = recv_until(&mut client2, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id: tid,
                    event: ThreadEvent::TurnDone { .. }
                } if tid == &thread_id
            )
        })
        .await;
        assert_eq!(ev1, ev2);

        // 4. Global permission request -> ResolvePermission allow
        client1
            .send(&ClientCmd::SendPrompt {
                thread_id: thread_id.clone(),
                prompt: "NEED_PERMISSION".to_string(),
            })
            .await
            .unwrap();

        let perm_msg = recv_until(&mut client2, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id: tid,
                    event: ThreadEvent::PermissionRequested { .. }
                } if tid == &thread_id
            )
        })
        .await;
        let perm_id = match perm_msg {
            DaemonMsg::Event {
                event: ThreadEvent::PermissionRequested { request },
                ..
            } => request.id,
            other => panic!("unexpected: {other:?}"),
        };

        // Client 2 resolves permission for the thread started by client 1!
        client2
            .send(&ClientCmd::ResolvePermission {
                thread_id: thread_id.clone(),
                permission_id: perm_id.clone(),
                allow: true,
                option_id: Some("allow-once".to_string()),
            })
            .await
            .unwrap();

        recv_until(&mut client1, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id: tid,
                    event: ThreadEvent::TurnDone { .. }
                } if tid == &thread_id
            )
        })
        .await;
        {
            let recorded = factory.permissions.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].thread_id, thread_id);
            assert_eq!(recorded[0].permission_id, perm_id);
            assert!(recorded[0].allow);
            assert_eq!(recorded[0].option_id.as_deref(), Some("allow-once"));
        }

        // Also verify permission deny flow.
        client1
            .send(&ClientCmd::SendPrompt {
                thread_id: thread_id.clone(),
                prompt: "NEED_PERMISSION_DENY".to_string(),
            })
            .await
            .unwrap();
        let perm_msg2 = recv_until(&mut client2, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id: tid,
                    event: ThreadEvent::PermissionRequested { .. }
                } if tid == &thread_id
            )
        })
        .await;
        let perm_id2 = match perm_msg2 {
            DaemonMsg::Event {
                event: ThreadEvent::PermissionRequested { request },
                ..
            } => request.id,
            other => panic!("unexpected: {other:?}"),
        };
        client2
            .send(&ClientCmd::ResolvePermission {
                thread_id: thread_id.clone(),
                permission_id: perm_id2.clone(),
                allow: false,
                option_id: Some("deny".to_string()),
            })
            .await
            .unwrap();
        recv_until(&mut client1, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id: tid,
                    event: ThreadEvent::TurnDone { .. }
                } if tid == &thread_id
            )
        })
        .await;
        {
            let recorded = factory.permissions.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[1].thread_id, thread_id);
            assert_eq!(recorded[1].permission_id, perm_id2);
            assert!(!recorded[1].allow);
            assert_eq!(recorded[1].option_id.as_deref(), Some("deny"));
        }

        // Modify a file inside the worktree so CrossReview, Handoff, and WorktreeCommit see real git changes.
        tokio::fs::write(
            wt_path.join("hello.rs"),
            "fn main() { println!(\"hi\"); }\n",
        )
        .await
        .unwrap();

        // 5. CrossReview spawns a second harness (`codex`) on the EXACT same worktree
        client1
            .send(&ClientCmd::CrossReview {
                source_thread_id: thread_id.clone(),
                reviewer_harness_id: "codex".to_string(),
            })
            .await
            .unwrap();

        let review_created = recv_until(&mut client1, |m| {
            matches!(
                m,
                DaemonMsg::ThreadCreated { summary } if summary.harness_id == "codex" && summary.title.starts_with("Review:")
            )
        })
        .await;
        let review_summary = match review_created {
            DaemonMsg::ThreadCreated { summary } => summary,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(review_summary.cwd, wt_path);
        assert_eq!(
            review_summary.worktree_path.as_deref(),
            Some(wt_path.as_path())
        );
        recv_until(&mut client1, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id: tid,
                    event: ThreadEvent::TurnDone { .. }
                } if tid == &review_summary.id
            )
        })
        .await;

        // Verify the review prompt included the diff and read-only instructions.
        {
            let prompts = factory.prompts.lock().unwrap();
            let review_prompt = prompts
                .iter()
                .find(|p| p.harness_id == "codex" && p.prompt.contains("adversarial code review"))
                .expect("review prompt recorded");
            assert_eq!(review_prompt.cwd, wt_path);
            assert!(review_prompt.prompt.contains("println!"));
            assert!(review_prompt.prompt.contains("Do NOT edit any files"));
        }

        // 6. Handoff transfers distilled context + diff to second harness on the same worktree
        client1
            .send(&ClientCmd::Handoff {
                source_thread_id: thread_id.clone(),
                target_harness_id: "codex".to_string(),
            })
            .await
            .unwrap();

        let handoff_created = recv_until(&mut client1, |m| {
            matches!(
                m,
                DaemonMsg::ThreadCreated { summary } if summary.harness_id == "codex" && summary.title.starts_with("Handoff:")
            )
        })
        .await;
        let handoff_summary = match handoff_created {
            DaemonMsg::ThreadCreated { summary } => summary,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(handoff_summary.cwd, wt_path);
        assert_eq!(
            handoff_summary.worktree_path.as_deref(),
            Some(wt_path.as_path())
        );
        recv_until(&mut client1, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id: tid,
                    event: ThreadEvent::TurnDone { .. }
                } if tid == &handoff_summary.id
            )
        })
        .await;
        {
            let prompts = factory.prompts.lock().unwrap();
            let handoff_prompt = prompts
                .iter()
                .find(|p| p.harness_id == "codex" && p.prompt.contains("Agent Handoff Brief"))
                .expect("handoff prompt recorded");
            assert!(handoff_prompt.prompt.contains("Hello world"));
            assert!(handoff_prompt.prompt.contains("println!"));
        }

        // 7. WorktreeCommit commits changes and clears diff_stats
        client1
            .send(&ClientCmd::WorktreeCommit {
                thread_id: thread_id.clone(),
                message: "feat: print greeting".to_string(),
            })
            .await
            .unwrap();
        let commit_res = recv_until(&mut client1, |m| {
            matches!(m, DaemonMsg::ActionResult { .. })
        })
        .await;
        match commit_res {
            DaemonMsg::ActionResult { ok, message } => {
                assert!(ok, "commit failed: {message}");
                assert!(message.contains("feat: print greeting"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 8. Close review & handoff threads, then close main thread with remove_worktree = true
        for tid in [&review_summary.id, &handoff_summary.id] {
            client1
                .send(&ClientCmd::CloseThread {
                    thread_id: tid.clone(),
                    remove_worktree: false,
                })
                .await
                .unwrap();
            recv_until(
                &mut client1,
                |m| matches!(m, DaemonMsg::ThreadRemoved { thread_id: id } if id == tid),
            )
            .await;
        }

        client1
            .send(&ClientCmd::CloseThread {
                thread_id: thread_id.clone(),
                remove_worktree: true,
            })
            .await
            .unwrap();
        recv_until(
            &mut client2,
            |m| matches!(m, DaemonMsg::ThreadRemoved { thread_id: id } if id == &thread_id),
        )
        .await;
        assert!(!wt_path.exists());

        // 9. Clean ShutdownDaemon
        client1.send(&ClientCmd::ShutdownDaemon).await.unwrap();
        let shut = recv_until(&mut client1, |m| {
            matches!(m, DaemonMsg::ActionResult { ok: true, .. })
        })
        .await;
        assert!(matches!(shut, DaemonMsg::ActionResult { ok: true, .. }));

        server_handle.await.unwrap().unwrap();
        assert!(!socket_path.exists());
        assert_eq!(*factory.shutdown_count.lock().unwrap(), 3);
    }

    #[tokio::test]
    async fn daemon_reloads_persisted_threads_and_lazily_resumes_on_send_prompt() {
        let state_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let socket_path = state_dir.path().join("resume.sock");

        // Pre-seed a persisted thread with stale Running status on disk.
        let store = ThreadStore::new(state_dir.path().join("threads"));
        let now = Utc::now();
        let persisted = ThreadSummary {
            id: "persisted-1".to_string(),
            title: "Previous session".to_string(),
            harness_id: "agy".to_string(),
            harness_label: "Antigravity (ACP)".to_string(),
            model: Some("mock-model-1".to_string()),
            available_models: Vec::new(),
            repo_root: work_dir.path().to_path_buf(),
            cwd: work_dir.path().to_path_buf(),
            worktree_path: None,
            branch: None,
            base_branch: None,
            remote_session_id: Some("remote-old".to_string()),
            status: ThreadStatus::Running,
            diff_stats: neo_protocol::DiffStats::default(),
            usage: UsageStats::default(),
            pending_permissions: Vec::new(),
            created_at: now,
            updated_at: now,
            last_error: None,
        };
        store.save_summary(&persisted).unwrap();
        store
            .append_item(
                "persisted-1",
                &TranscriptItem::User {
                    text: "earlier question".to_string(),
                    timestamp: now,
                },
            )
            .unwrap();

        let factory = Arc::new(MockSessionFactory::default());
        let daemon = Daemon::with_factory(
            DaemonConfig {
                socket_path: socket_path.clone(),
                state_dir: state_dir.path().to_path_buf(),
                workspace_config: WorkspaceConfig::default(),
                version: "2.0.0-test".to_string(),
            },
            factory.clone(),
        )
        .with_harnesses(test_harnesses());

        let cancel = CancellationToken::new();
        let serve_cancel = cancel.clone();
        let server_handle = tokio::spawn(async move { daemon.serve(serve_cancel).await });

        let mut client = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match DaemonClient::connect(&socket_path).await {
                    Ok(c) => break c,
                    Err(_) => tokio::time::sleep(Duration::from_millis(15)).await,
                }
            }
        })
        .await
        .expect("timed out connecting to daemon after stale socket cleanup");

        // ListThreads shows reloaded thread with stale Running reset to Idle,
        // and NO adapter process has been spawned yet!
        client.send(&ClientCmd::ListThreads).await.unwrap();
        let listed = recv_until(&mut client, |m| matches!(m, DaemonMsg::Threads { .. })).await;
        match listed {
            DaemonMsg::Threads { threads } => {
                assert_eq!(threads.len(), 1);
                assert_eq!(threads[0].id, "persisted-1");
                assert_eq!(threads[0].status, ThreadStatus::Idle);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(*factory.spawn_count.lock().unwrap(), 0);

        // GetThread returns persisted transcript items.
        client
            .send(&ClientCmd::GetThread {
                thread_id: "persisted-1".to_string(),
            })
            .await
            .unwrap();
        let detail = recv_until(&mut client, |m| matches!(m, DaemonMsg::ThreadDetail { .. })).await;
        match detail {
            DaemonMsg::ThreadDetail { items, .. } => {
                assert_eq!(items.len(), 1);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // SendPrompt lazily spawns/resumes the session!
        client
            .send(&ClientCmd::SendPrompt {
                thread_id: "persisted-1".to_string(),
                prompt: "continue please".to_string(),
            })
            .await
            .unwrap();
        recv_until(&mut client, |m| {
            matches!(
                m,
                DaemonMsg::Event {
                    thread_id,
                    event: ThreadEvent::TurnDone { .. }
                } if thread_id == "persisted-1"
            )
        })
        .await;
        assert_eq!(*factory.spawn_count.lock().unwrap(), 1);

        client.send(&ClientCmd::ShutdownDaemon).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server_handle)
            .await
            .expect("timed out waiting for server_handle shutdown")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn stale_socket_cleanup_worktree_merge_set_model_and_client_probe() {
        let state_dir = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        init_git_repo(repo_dir.path()).await;

        let socket_path = state_dir.path().join("stale.sock");
        // Create a stale socket by binding and dropping a listener, then confirm it is
        // genuinely refusing connections before starting the daemon.
        {
            let _stale = UnixListener::bind(&socket_path).unwrap();
        }
        assert!(socket_path.exists());
        tokio::time::timeout(Duration::from_secs(2), async {
            while UnixStream::connect(&socket_path).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stale socket never stopped accepting");

        let factory = Arc::new(MockSessionFactory::default());
        let daemon = Daemon::with_factory(
            DaemonConfig {
                socket_path: socket_path.clone(),
                state_dir: state_dir.path().to_path_buf(),
                workspace_config: WorkspaceConfig::default(),
                version: "2.0.0-test".to_string(),
            },
            factory,
        )
        .with_harnesses(test_harnesses());

        let cancel = CancellationToken::new();
        let serve_cancel = cancel.clone();
        let server_handle = tokio::spawn(async move { daemon.serve(serve_cancel).await });

        let mut client = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(mut c) = DaemonClient::connect(&socket_path).await
                    && c.send(&ClientCmd::Ping).await.is_ok()
                    && c.recv().await == Some(DaemonMsg::Pong)
                {
                    break c;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("timed out connecting to daemon after stale socket cleanup");

        // ensure_daemon_running succeeds immediately against an active daemon socket.
        crate::client::ensure_daemon_running(&socket_path, Path::new("/nonexistent/neo"))
            .await
            .unwrap();

        // Trying to start a second daemon on the same active socket fails with SocketInUse.
        let dup_cancel = CancellationToken::new();
        let dup_daemon = Daemon::with_factory(
            DaemonConfig {
                socket_path: socket_path.clone(),
                state_dir: state_dir.path().to_path_buf(),
                workspace_config: WorkspaceConfig::default(),
                version: "2.0.0-test".to_string(),
            },
            Arc::new(MockSessionFactory::default()),
        );
        let dup_res =
            tokio::time::timeout(Duration::from_secs(2), dup_daemon.serve(dup_cancel.clone()))
                .await;
        let dup_err = match dup_res {
            Ok(Err(err)) => err,
            Ok(Ok(())) => panic!("dup_daemon unexpectedly returned Ok(())"),
            Err(_) => {
                dup_cancel.cancel();
                let finished = server_handle.is_finished();
                let res = if finished {
                    Some(server_handle.await)
                } else {
                    None
                };
                panic!(
                    "dup_daemon unexpectedly bound socket! server_handle finished = {finished}, result = {res:?}"
                );
            }
        };
        assert!(matches!(dup_err, DaemonError::SocketInUse(_)));

        // Create thread on worktree, set model, edit file, inspect GetDiff, commit, and WorktreeMerge.
        client
            .send(&ClientCmd::CreateThread {
                harness_id: "agy".to_string(),
                cwd: repo_dir.path().to_path_buf(),
                use_worktree: true,
                title: Some("Merge test".to_string()),
                model: None,
                initial_prompt: None,
            })
            .await
            .unwrap();
        let summary = match recv_until(&mut client, |m| {
            matches!(m, DaemonMsg::ThreadCreated { .. })
        })
        .await
        {
            DaemonMsg::ThreadCreated { summary } => summary,
            other => panic!("unexpected: {other:?}"),
        };
        let tid = summary.id.clone();
        let wt_path = summary.worktree_path.clone().unwrap();

        client
            .send(&ClientCmd::SetModel {
                thread_id: tid.clone(),
                model_id: "model-v2".to_string(),
            })
            .await
            .unwrap();
        let updated = recv_until(&mut client, |m| {
            matches!(m, DaemonMsg::ThreadUpdated { summary } if summary.model.as_deref() == Some("model-v2"))
        })
        .await;
        assert!(matches!(updated, DaemonMsg::ThreadUpdated { .. }));

        tokio::fs::write(wt_path.join("merged.txt"), "from worktree\n")
            .await
            .unwrap();

        client
            .send(&ClientCmd::GetDiff {
                thread_id: tid.clone(),
            })
            .await
            .unwrap();
        let diff_msg = recv_until(&mut client, |m| matches!(m, DaemonMsg::Diff { .. })).await;
        match diff_msg {
            DaemonMsg::Diff { stats, unified, .. } => {
                assert_eq!(stats.files_changed, 1);
                assert!(unified.contains("merged.txt"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        client
            .send(&ClientCmd::WorktreeCommit {
                thread_id: tid.clone(),
                message: "add merged.txt".to_string(),
            })
            .await
            .unwrap();
        let commit_ok = recv_until(&mut client, |m| {
            matches!(m, DaemonMsg::ActionResult { ok: true, .. })
        })
        .await;
        assert!(matches!(
            commit_ok,
            DaemonMsg::ActionResult { ok: true, .. }
        ));

        client
            .send(&ClientCmd::WorktreeMerge {
                thread_id: tid.clone(),
            })
            .await
            .unwrap();
        let merge_ok = recv_until(&mut client, |m| {
            matches!(m, DaemonMsg::ActionResult { ok: true, .. })
        })
        .await;
        assert!(matches!(merge_ok, DaemonMsg::ActionResult { ok: true, .. }));
        assert_eq!(
            tokio::fs::read_to_string(repo_dir.path().join("merged.txt"))
                .await
                .unwrap(),
            "from worktree\n"
        );

        client.send(&ClientCmd::ShutdownDaemon).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server_handle)
            .await
            .expect("timed out waiting for server_handle shutdown")
            .unwrap()
            .unwrap();
    }
}
