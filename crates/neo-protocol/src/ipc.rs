//! Line-delimited JSON IPC messages exchanged over `~/.neo/daemon.sock`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::types::{
    DiffStats, HarnessSpec, PermissionId, ThreadEvent, ThreadId, ThreadSummary, TranscriptItem,
};

/// Command sent from a `neo` CLI or TUI client to `neo daemon`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ClientCmd {
    Hello,
    Ping,
    ListThreads,
    GetThread {
        thread_id: ThreadId,
    },
    GetDiff {
        thread_id: ThreadId,
    },
    CreateThread {
        harness_id: String,
        cwd: PathBuf,
        #[serde(default)]
        use_worktree: bool,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        initial_prompt: Option<String>,
    },
    SendPrompt {
        thread_id: ThreadId,
        prompt: String,
    },
    CancelTurn {
        thread_id: ThreadId,
    },
    ResolvePermission {
        thread_id: ThreadId,
        permission_id: PermissionId,
        allow: bool,
        #[serde(default)]
        option_id: Option<String>,
    },
    SetModel {
        thread_id: ThreadId,
        model_id: String,
    },
    /// Spawn a read-only review thread on the same worktree using another harness.
    CrossReview {
        source_thread_id: ThreadId,
        reviewer_harness_id: String,
    },
    /// Hand off the active worktree + distilled context to another harness.
    Handoff {
        source_thread_id: ThreadId,
        target_harness_id: String,
    },
    WorktreeCommit {
        thread_id: ThreadId,
        message: String,
    },
    WorktreeMerge {
        thread_id: ThreadId,
    },
    CloseThread {
        thread_id: ThreadId,
        #[serde(default)]
        remove_worktree: bool,
    },
    ShutdownDaemon,
}

/// Message pushed from `neo daemon` to connected clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum DaemonMsg {
    Welcome {
        version: String,
        harnesses: Vec<HarnessSpec>,
        threads: Vec<ThreadSummary>,
    },
    Pong,
    Threads {
        threads: Vec<ThreadSummary>,
    },
    ThreadDetail {
        summary: ThreadSummary,
        items: Vec<TranscriptItem>,
        diff: String,
    },
    Diff {
        thread_id: ThreadId,
        stats: DiffStats,
        unified: String,
    },
    ThreadCreated {
        summary: ThreadSummary,
    },
    ThreadUpdated {
        summary: ThreadSummary,
    },
    Event {
        thread_id: ThreadId,
        event: ThreadEvent,
    },
    ThreadRemoved {
        thread_id: ThreadId,
    },
    ActionResult {
        ok: bool,
        message: String,
    },
    Error {
        message: String,
    },
}
