//! Core domain types shared across protocol adapters, daemon, and terminal UI.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub type ThreadId = String;
pub type PermissionId = String;

/// Wire protocol spoken by a local coding-agent binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HarnessProtocol {
    /// Standard Agent Client Protocol (JSON-RPC 2.0 over stdio), e.g. `agy acp`.
    Acp,
    /// OpenAI Codex persistent app-server (`codex app-server --listen stdio://`).
    CodexAppServer,
}

impl std::fmt::Display for HarnessProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Acp => write!(f, "acp"),
            Self::CodexAppServer => write!(f, "codex-app-server"),
        }
    }
}

/// One discovered or configured local coding-agent harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessSpec {
    pub id: String,
    pub label: String,
    pub protocol: HarnessProtocol,
    pub command: Vec<String>,
    #[serde(default)]
    pub available: bool,
}

/// Live lifecycle status of a managed agent thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    #[default]
    Idle,
    Running,
    WaitingApproval,
    Error,
}

impl std::fmt::Display for ThreadStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => write!(f, "idle"),
            Self::Running => write!(f, "running"),
            Self::WaitingApproval => write!(f, "approval"),
            Self::Error => write!(f, "error"),
        }
    }
}

/// Selectable model advertised by a harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
}

/// Compact git diff summary for a thread's workspace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStats {
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
}

impl DiffStats {
    pub fn is_empty(&self) -> bool {
        self.files_changed == 0 && self.insertions == 0 && self.deletions == 0
    }
}

/// Token accounting reported by a harness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageStats {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

/// One selectable option for a host permission prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub id: String,
    pub label: String,
    pub allow: bool,
}

/// A pending host approval request emitted by an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub id: PermissionId,
    pub thread_id: ThreadId,
    pub title: String,
    pub kind: String,
    pub detail: String,
    pub options: Vec<PermissionOption>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Running,
    Completed,
    Failed,
}

/// Persisted transcript entry rendered in the workspace and `neo logs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscriptItem {
    User {
        text: String,
        timestamp: DateTime<Utc>,
    },
    Assistant {
        text: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        thinking: String,
        timestamp: DateTime<Utc>,
    },
    Tool {
        call_id: String,
        title: String,
        status: ToolCallStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        timestamp: DateTime<Utc>,
    },
    System {
        text: String,
        timestamp: DateTime<Utc>,
    },
}

/// Summary metadata for a managed thread shown in the sidebar and `neo ls`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: ThreadId,
    pub title: String,
    pub harness_id: String,
    pub harness_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub available_models: Vec<ModelInfo>,
    pub repo_root: PathBuf,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub status: ThreadStatus,
    pub diff_stats: DiffStats,
    pub usage: UsageStats,
    #[serde(default)]
    pub pending_permissions: Vec<PermissionRequest>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Normalized streaming event emitted by any backend adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ThreadEvent {
    TurnStarted,
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolStart {
        call_id: String,
        title: String,
    },
    ToolUpdate {
        call_id: String,
        title: Option<String>,
        status: ToolCallStatus,
        output: Option<String>,
        diff: Option<String>,
    },
    PermissionRequested {
        request: PermissionRequest,
    },
    PermissionResolved {
        permission_id: PermissionId,
        allowed: bool,
    },
    TitleUpdated {
        title: String,
    },
    UsageUpdated {
        usage: UsageStats,
    },
    ModelsUpdated {
        active: Option<String>,
        models: Vec<ModelInfo>,
    },
    DiffUpdated {
        stats: DiffStats,
    },
    StatusChanged {
        status: ThreadStatus,
    },
    TurnDone {
        stop_reason: String,
    },
    Error {
        message: String,
    },
}

/// Generates a compact, filesystem-safe thread ID.
pub fn generate_thread_id() -> ThreadId {
    let now = Utc::now().format("%Y%m%d-%H%M%S");
    let suffix: u32 = fastrand::u32(..);
    format!("{now}-{:06x}", suffix & 0x00ff_ffff)
}

/// Validates that a thread ID cannot traverse directories.
pub fn is_valid_thread_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
