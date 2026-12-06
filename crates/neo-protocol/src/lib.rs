//! Shared domain, harness config, and Unix-socket IPC protocol for Neo.

pub mod config;
pub mod ipc;
pub mod types;

pub use config::{
    ConfigError, CustomHarnessEntry, WorkspaceConfig, default_socket_path, find_in_path,
    neo_state_dir,
};
pub use ipc::{ClientCmd, DaemonMsg};
pub use types::{
    DiffStats, HarnessProtocol, HarnessSpec, ModelInfo, PermissionId, PermissionOption,
    PermissionRequest, ThreadEvent, ThreadId, ThreadStatus, ThreadSummary, ToolCallStatus,
    TranscriptItem, UsageStats, generate_thread_id, is_valid_thread_id,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn thread_id_generation_and_validation() {
        let id = generate_thread_id();
        assert!(is_valid_thread_id(&id));
        assert!(!is_valid_thread_id(""));
        assert!(!is_valid_thread_id("../escape"));
        assert!(!is_valid_thread_id("a/b"));
    }

    #[test]
    fn ipc_roundtrip_client_and_daemon_messages() {
        let cmd = ClientCmd::CreateThread {
            harness_id: "agy".to_string(),
            cwd: PathBuf::from("/tmp/repo"),
            use_worktree: true,
            title: Some("Fix bug".to_string()),
            model: None,
            initial_prompt: Some("Hello".to_string()),
        };
        let encoded = serde_json::to_string(&cmd).unwrap();
        let decoded: ClientCmd = serde_json::from_str(&encoded).unwrap();
        assert_eq!(cmd, decoded);

        let msg = DaemonMsg::Event {
            thread_id: "t1".to_string(),
            event: ThreadEvent::TextDelta {
                text: "PONG".to_string(),
            },
        };
        let encoded = serde_json::to_string(&msg).unwrap();
        let decoded: DaemonMsg = serde_json::from_str(&encoded).unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn config_resolves_builtin_and_custom_harnesses() {
        let dir = tempfile::tempdir().unwrap();
        let neo_dir = dir.path().join(".neo");
        std::fs::create_dir_all(&neo_dir).unwrap();
        std::fs::write(
            neo_dir.join("workspace.yaml"),
            r#"
default_harness: agy
default_worktree: true
harnesses:
  - id: my-acp
    label: My Custom ACP
    protocol: acp
    command: ["my-acp-bin", "--stdio"]
"#,
        )
        .unwrap();

        let cfg = WorkspaceConfig::load_from(dir.path(), None).unwrap();
        assert_eq!(cfg.default_harness.as_deref(), Some("agy"));
        let specs = cfg.resolve_harnesses_with_probe(|bin| matches!(bin, "agy" | "my-acp-bin"));
        let agy = specs.iter().find(|s| s.id == "agy").unwrap();
        let codex = specs.iter().find(|s| s.id == "codex").unwrap();
        let custom = specs.iter().find(|s| s.id == "my-acp").unwrap();
        assert!(agy.available);
        assert!(!codex.available);
        assert!(custom.available);
        assert_eq!(custom.protocol, HarnessProtocol::Acp);
    }
}
