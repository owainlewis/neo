# Neo

A fast, keyboard-first terminal control plane for coding agents written in Rust.

Drive Antigravity (`agy acp`), Codex (`codex app-server`), and any future ACP-compliant coding agent through one unified terminal workspace using your existing local subscriptions with zero switching cost.

## Highlights

- **Structured bidirectional protocols, zero PTY scraping:** Speaks native ACP v1 (`agy acp` and any ACP binary) and OpenAI's persistent `codex app-server --listen stdio://`.
- **Auto-started local daemon:** `neo` connects to `~/.neo/daemon.sock` automatically. Closing your terminal or dropping SSH never kills running threads.
- **Git worktrees and live diffs:** Every thread can run in its own branch and worktree with live `+ins -del` counts, toggleable unified diffs (`d`), and one-key commit, merge, or shell drop-in (`o`).
- **Global approval inbox:** Pending permission requests from any background thread surface immediately so agents never stall silently.
- **Zero-cost harness switching:** Press `R` for cross-agent review or `H` to hand off an active worktree from one harness to another.

## Quick Start

```sh
cargo run -- doctor   # verify installed harnesses (agy, codex, ACP)
cargo run             # launch the terminal workspace
cargo run -- ls       # list active threads from any shell
cargo run -- logs <id>
cargo run -- diff <id>
```
