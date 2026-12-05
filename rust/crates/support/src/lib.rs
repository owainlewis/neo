//! Local state and project context for neo.
//!
//! One module per Go package under `internal/`:
//!
//! - [`workspace`]: repository root discovery and in-root path resolution.
//! - [`config`]: `neo.yaml` / `~/.neo/config.yaml` / embedded defaults.
//! - [`session`]: the on-disk session store.
//! - [`profile`]: agent prompt files (`.neo/agents/<name>.md`).
//! - [`projectctx`]: AGENTS.md discovery and the "# Project instructions" section.
//! - [`skills`]: built-in and discovered skills.
//! - [`approval`]: the literal matcher behind `tool_approvals`.
//! - [`auth`]: ChatGPT/Codex subscription credentials, refresh and device login.
//!
//! Shared helpers that reproduce Go standard-library behaviour the files and
//! messages depend on live in [`gofmt`], [`gojson`], [`paths`] and
//! [`timestamp`].
#![forbid(unsafe_code)]

pub mod approval;
pub mod auth;
pub mod config;
pub mod gofmt;
pub mod gojson;
pub mod paths;
pub mod profile;
pub mod projectctx;
pub mod session;
pub mod skills;
pub mod timestamp;
pub mod workspace;

pub use timestamp::Timestamp;

/// Serialises tests that read or change process-wide state (`HOME`, the
/// working directory).
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
