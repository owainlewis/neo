//! Command-line interface definitions for the `neo` control-plane binary.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

/// Neo: Terminal-First multi-agent coding workspace and control plane.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "neo",
    version,
    about = "Terminal-First multi-agent coding control plane"
)]
pub struct Cli {
    /// Override the daemon Unix socket path (defaults to `~/.neo/daemon.sock`).
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Attach the interactive terminal workspace UI (default when no subcommand is given).
    Ui(UiArgs),

    /// Run the local Neo Unix-socket daemon in the foreground.
    Daemon(DaemonArgs),

    /// List managed agent threads.
    Ls(LsArgs),

    /// Create a new agent thread in the daemon.
    New(NewArgs),

    /// Print the plain-text transcript of a thread to stdout.
    Logs(LogsArgs),

    /// Print the unified git diff for a thread's workspace.
    Diff(DiffArgs),

    /// Approve (or deny) the first pending permission request on a thread.
    Approve(ApproveArgs),

    /// Stop the running Neo daemon cleanly.
    StopDaemon,

    /// Check local configuration, harnesses, git, daemon socket, and state directory.
    Doctor,

    /// Print the Neo version string.
    Version,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct UiArgs {
    /// Focus a specific thread ID upon attaching.
    #[arg(long, value_name = "THREAD_ID")]
    pub thread: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct DaemonArgs {
    /// Override the state directory (defaults to `$NEO_STATE_DIR` or `~/.neo`).
    #[arg(long, value_name = "PATH")]
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct LsArgs {
    /// Emit thread summaries as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct NewArgs {
    /// Harness ID to use (e.g. `agy`, `codex`, `claude-acp`).
    #[arg(long, value_name = "ID")]
    pub harness: Option<String>,

    /// Run directly in the current working directory without creating a git worktree.
    #[arg(long)]
    pub no_worktree: bool,

    /// Model ID to request from the harness.
    #[arg(long, value_name = "ID")]
    pub model: Option<String>,

    /// Explicit thread title.
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Immediately attach the TUI focused on the created thread.
    #[arg(long)]
    pub attach: bool,

    /// Optional initial prompt sent to the new thread.
    #[arg(value_name = "PROMPT")]
    pub prompt: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct LogsArgs {
    /// Thread ID to inspect.
    #[arg(value_name = "THREAD_ID")]
    pub thread_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DiffArgs {
    /// Thread ID to inspect.
    #[arg(value_name = "THREAD_ID")]
    pub thread_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ApproveArgs {
    /// Thread ID with a pending permission request.
    #[arg(value_name = "THREAD_ID")]
    pub thread_id: String,

    /// Deny the permission request instead of approving it.
    #[arg(long)]
    pub deny: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[test]
    fn parse_default_and_ui() {
        let cli = parse(&["neo"]);
        assert_eq!(cli.socket, None);
        assert_eq!(cli.command, None);

        let cli = parse(&["neo", "--socket", "/tmp/n.sock", "ui", "--thread", "t1"]);
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/n.sock")));
        assert_eq!(
            cli.command,
            Some(Command::Ui(UiArgs {
                thread: Some("t1".to_string()),
            }))
        );
    }

    #[test]
    fn parse_daemon_accepts_socket_and_state_dir() {
        let cli = parse(&[
            "neo",
            "daemon",
            "--socket",
            "/tmp/d.sock",
            "--state-dir",
            "/tmp/state",
        ]);
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/d.sock")));
        assert_eq!(
            cli.command,
            Some(Command::Daemon(DaemonArgs {
                state_dir: Some(PathBuf::from("/tmp/state")),
            }))
        );
    }

    #[test]
    fn parse_ls_and_new() {
        let cli = parse(&["neo", "ls", "--json"]);
        assert_eq!(cli.command, Some(Command::Ls(LsArgs { json: true })));

        let cli = parse(&[
            "neo",
            "new",
            "--harness",
            "codex",
            "--no-worktree",
            "--model",
            "gpt-5",
            "--title",
            "Refactor parser",
            "--attach",
            "fix",
            "the",
            "bug",
        ]);
        assert_eq!(
            cli.command,
            Some(Command::New(NewArgs {
                harness: Some("codex".to_string()),
                no_worktree: true,
                model: Some("gpt-5".to_string()),
                title: Some("Refactor parser".to_string()),
                attach: true,
                prompt: vec!["fix".to_string(), "the".to_string(), "bug".to_string()],
            }))
        );
    }

    #[test]
    fn parse_logs_diff_approve_doctor_stop_version() {
        assert_eq!(
            parse(&["neo", "logs", "t-123"]).command,
            Some(Command::Logs(LogsArgs {
                thread_id: "t-123".to_string(),
            }))
        );
        assert_eq!(
            parse(&["neo", "diff", "t-123"]).command,
            Some(Command::Diff(DiffArgs {
                thread_id: "t-123".to_string(),
            }))
        );
        assert_eq!(
            parse(&["neo", "approve", "t-123"]).command,
            Some(Command::Approve(ApproveArgs {
                thread_id: "t-123".to_string(),
                deny: false,
            }))
        );
        assert_eq!(
            parse(&["neo", "approve", "t-123", "--deny"]).command,
            Some(Command::Approve(ApproveArgs {
                thread_id: "t-123".to_string(),
                deny: true,
            }))
        );
        assert_eq!(
            parse(&["neo", "stop-daemon"]).command,
            Some(Command::StopDaemon)
        );
        assert_eq!(parse(&["neo", "doctor"]).command, Some(Command::Doctor));
        assert_eq!(parse(&["neo", "version"]).command, Some(Command::Version));
    }
}
