# Neo Architecture

Neo is a single Rust binary crate (`neo`) built around one ReAct loop and one model-facing tool (`bash`).

## Modules

- `src/main.rs`: CLI argument parsing and subcommand dispatch (`neo`, `-p`, `-c`, `login`, `logout`, `view`, `mcp`, `acp`, `stats`, `version`).
- `src/auth.rs`: Official OpenAI Sign in with ChatGPT PKCE loopback OAuth (`dynamic_agent_client`, `chatgpt.tokens.use.direct`), token refresh with file locking, and mode-`0600` API key storage.
- `src/session.rs`: Session state under `~/.neo/sessions/<id>/`, out-of-band API traces under `~/.neo/traces/<id>/`, folder trust store, `AGENTS.md`/skills context block, and optional `--worktree` creation.
- `src/bash.rs`: Process-group isolated `bash -lc`, model-set `timeout_s`, output spooling to `log/outputs/`, middle truncation, default secret env scrubbing, optional OS sandbox (`sandbox-exec` on macOS, `bwrap` on Linux), and `pre_bash` hook execution.
- `src/providers/`: Direct streaming SSE clients for OpenAI Responses (`openai.rs`), Anthropic Messages (`anthropic.rs`), and OpenAI-compatible Chat Completions (`openai_chat.rs`).
- `src/agent.rs`: ReAct turn loop, editable `transcript.json` SHA detection and rollback, `repair_tool_pairs`, `pending_images.json` ingestion, cost accounting, and per-turn `[harness]` status line.
- `src/repl.rs`: Minimal transparent-background `ratatui` TUI with `λ` prompt, 3-zone layout, streaming Markdown, live `/model` switching, `/skills`, `/effort`, `/tools`, `/sandbox`, `/clear`, and `Esc`/`Ctrl-C` interruption.
- `src/mcp.rs`: Lazy CLI MCP client over stdio and streamable HTTP (`neo mcp tools`, `neo mcp call`).
- `src/acp.rs`: Thin ACP v1 JSON-RPC stdio server (`neo acp`).
