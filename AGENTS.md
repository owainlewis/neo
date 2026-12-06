# Neo Workspace Instructions

Neo is a Terminal-First multi-agent control plane written in Rust (4 crates):

- `crates/neo-protocol`: Shared domain types (`ThreadEvent`, `ThreadSummary`, `ThreadStatus`, `HarnessConfig`), harness auto-discovery, and NDJSON Unix-socket IPC protocol.
- `crates/neo-adapters`: Persistent bidirectional protocol clients (`acp` for `agy acp` and any ACP agent; `codex` for `codex app-server --listen stdio://`). Zero PTY scraping.
- `crates/neo-daemon`: Auto-started local Unix-socket daemon (`~/.neo/daemon.sock`), git worktree manager, append-only JSONL thread store, global approval queue, and cross-agent review/handoff.
- `crates/neo-cli`: Single `neo` binary with the keyboard-first `ratatui` workspace UI, `neo daemon`, `neo ls`, `neo logs`, `neo diff`, `neo doctor`, and `neo version`.

Always verify before finishing:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Keep all code `#![forbid(unsafe_code)]`, cross-platform on macOS and Linux, and free of `unwrap`/`expect`/`panic!` outside tests.
