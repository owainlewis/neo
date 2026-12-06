//! Workspace configuration and automatic local harness discovery.

use std::env;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::types::{HarnessProtocol, HarnessSpec};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to resolve home directory (HOME not set)")]
    NoHomeDir,

    #[error("failed to read config {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("invalid YAML in {path}: {source}")]
    Parse {
        path: PathBuf,
        source: serde_yaml_ng::Error,
    },
}

/// User-declared custom harness entry in `~/.neo/workspace.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomHarnessEntry {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default = "default_acp_protocol")]
    pub protocol: HarnessProtocol,
    pub command: Vec<String>,
}

fn default_acp_protocol() -> HarnessProtocol {
    HarnessProtocol::Acp
}

/// Top-level Neo control-plane configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    /// Preferred harness id when starting a new thread (e.g. `agy`, `codex`).
    pub default_harness: Option<String>,
    /// Create an isolated git worktree by default for new threads.
    pub default_worktree: bool,
    /// Additional ACP or Codex-compatible harnesses configured by the user.
    pub harnesses: Vec<CustomHarnessEntry>,
    #[serde(skip)]
    pub source: String,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            default_harness: None,
            default_worktree: true,
            harnesses: Vec::new(),
            source: "default".to_string(),
        }
    }
}

impl WorkspaceConfig {
    /// Loads configuration from `./.neo/workspace.yaml`, `~/.neo/workspace.yaml`, or defaults.
    pub fn load(cwd: &Path) -> Result<Self, ConfigError> {
        let home = env::var_os("HOME").map(PathBuf::from);
        Self::load_from(cwd, home.as_deref())
    }

    pub fn load_from(cwd: &Path, home: Option<&Path>) -> Result<Self, ConfigError> {
        let local = cwd.join(".neo").join("workspace.yaml");
        if local.is_file() {
            return Self::read_file(&local);
        }
        if let Some(home_dir) = home {
            let global = home_dir.join(".neo").join("workspace.yaml");
            if global.is_file() {
                return Self::read_file(&global);
            }
        }
        Ok(Self::default())
    }

    fn read_file(path: &Path) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let mut cfg: Self = if content.trim().is_empty() {
            Self::default()
        } else {
            serde_yaml_ng::from_str(&content).map_err(|source| ConfigError::Parse {
                path: path.to_path_buf(),
                source,
            })?
        };
        cfg.source = path.display().to_string();
        Ok(cfg)
    }

    /// Resolves built-in + custom harnesses, probing `PATH` for availability.
    pub fn resolve_harnesses(&self) -> Vec<HarnessSpec> {
        let path_var = env::var_os("PATH");
        self.resolve_harnesses_with_probe(|bin| find_in_path(bin, path_var.as_deref()))
    }

    /// Resolves harnesses with a custom binary lookup function (deterministic for tests).
    pub fn resolve_harnesses_with_probe<F>(&self, probe: F) -> Vec<HarnessSpec>
    where
        F: Fn(&str) -> bool,
    {
        let mut specs = vec![
            HarnessSpec {
                id: "agy".to_string(),
                label: "Antigravity (ACP)".to_string(),
                protocol: HarnessProtocol::Acp,
                command: vec!["agy".to_string(), "acp".to_string()],
                available: probe("agy"),
            },
            HarnessSpec {
                id: "codex".to_string(),
                label: "Codex (app-server)".to_string(),
                protocol: HarnessProtocol::CodexAppServer,
                command: vec![
                    "codex".to_string(),
                    "app-server".to_string(),
                    "--listen".to_string(),
                    "stdio://".to_string(),
                ],
                available: probe("codex"),
            },
        ];

        // Optional well-known ACP adapters if installed on PATH.
        if probe("claude-agent-acp") {
            specs.push(HarnessSpec {
                id: "claude-acp".to_string(),
                label: "Claude Code (ACP)".to_string(),
                protocol: HarnessProtocol::Acp,
                command: vec!["claude-agent-acp".to_string()],
                available: true,
            });
        }
        if probe("gemini") {
            specs.push(HarnessSpec {
                id: "gemini".to_string(),
                label: "Gemini CLI (ACP)".to_string(),
                protocol: HarnessProtocol::Acp,
                command: vec!["gemini".to_string(), "--experimental-acp".to_string()],
                available: true,
            });
        }

        // User-configured harnesses override matching built-in IDs or append new ones.
        for custom in &self.harnesses {
            if custom.command.is_empty() || custom.id.trim().is_empty() {
                continue;
            }
            let available = probe(&custom.command[0]);
            let spec = HarnessSpec {
                id: custom.id.clone(),
                label: custom
                    .label
                    .clone()
                    .unwrap_or_else(|| format!("{} ({})", custom.id, custom.protocol)),
                protocol: custom.protocol,
                command: custom.command.clone(),
                available,
            };
            if let Some(existing) = specs.iter_mut().find(|s| s.id == spec.id) {
                *existing = spec;
            } else {
                specs.push(spec);
            }
        }

        specs
    }
}

/// Default Neo state directory (`$HOME/.neo`, or `NEO_STATE_DIR` override).
pub fn neo_state_dir() -> Result<PathBuf, ConfigError> {
    if let Some(dir) = env::var_os("NEO_STATE_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    let home = env::var_os("HOME").ok_or(ConfigError::NoHomeDir)?;
    Ok(PathBuf::from(home).join(".neo"))
}

/// Default Unix socket path (`<state_dir>/daemon.sock`).
pub fn default_socket_path() -> Result<PathBuf, ConfigError> {
    Ok(neo_state_dir()?.join("daemon.sock"))
}

/// Checks whether an executable exists on `PATH` (or as a direct path).
pub fn find_in_path(program: &str, path_var: Option<&std::ffi::OsStr>) -> bool {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return is_executable_file(p);
    }
    let Some(paths) = path_var else {
        return false;
    };
    for dir in env::split_paths(paths) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}
