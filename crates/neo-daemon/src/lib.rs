//! Local Unix-socket daemon, git worktree manager, and JSONL thread store.

#![forbid(unsafe_code)]

use std::path::PathBuf;

use neo_adapters::AdapterError;
use thiserror::Error;

pub mod client;
pub mod server;
pub mod store;
pub mod worktree;

pub use client::{DaemonClient, DaemonReader, DaemonWriter, ensure_daemon_running};
pub use server::{Daemon, DaemonConfig, DefaultSessionFactory, SessionFactory};
pub use store::{ThreadRecord, ThreadStore};
pub use worktree::WorktreeInfo;

/// Errors returned by daemon, worktree, store, and IPC client operations.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),

    #[error("git error: {0}")]
    Git(String),

    #[error("invalid thread id: {0}")]
    InvalidThreadId(String),

    #[error("thread not found: {0}")]
    ThreadNotFound(String),

    #[error("unknown harness: {0}")]
    HarnessNotFound(String),

    #[error("harness unavailable: {0}")]
    HarnessUnavailable(String),

    #[error("daemon socket already in use: {0}")]
    SocketInUse(PathBuf),

    #[error("timed out waiting for daemon to listen on {0}")]
    DaemonStartTimeout(PathBuf),

    #[error("{0}")]
    Other(String),
}
