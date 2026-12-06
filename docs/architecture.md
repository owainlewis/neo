# Neo Architecture (Terminal-First Agent Control Plane)

Neo splits the terminal interface from a lightweight auto-started local daemon that manages persistent structured-protocol sessions and isolated git worktrees.

## Crates

| Crate | Responsibility |
| --- | --- |
| `neo-protocol` | Normalized domain types (`ThreadEvent`, `ThreadSummary`, `ThreadStatus`, `HarnessSpec`), `WorkspaceConfig` harness auto-discovery, and Unix-socket NDJSON IPC (`ClientCmd`, `DaemonMsg`). |
| `neo-adapters` | Persistent bidirectional stdio protocol clients: universal ACP v1 (`agy acp`, `claude-agent-acp`, any ACP binary) and native `codex app-server`. |
| `neo-daemon` | Local Unix-socket server (`~/.neo/daemon.sock`), git worktree manager, append-only JSONL thread store (`~/.neo/threads/<id>.jsonl`), global approval router, and cross-agent review/handoff. |
| `neo-cli` | Single `neo` binary: auto-start/attach daemon, keyboard-first `ratatui` workspace UI, `neo ls`, `neo logs`, `neo diff`, `neo doctor`, `neo daemon`, `neo version`. |
