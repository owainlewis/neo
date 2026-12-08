# Neo Workspace Instructions

Neo is a single-crate ultra-minimalist coding agent harness written in Rust (`src/`):

- `src/prompt.md`: ~180-word purely descriptive runtime prompt. Do not add workflow rules or behavioral lectures.
- `src/auth.rs`: Official OpenAI Sign in with ChatGPT (PKCE loopback OAuth via `dynamic_agent_client`) and local API key storage (`~/.neo/auth.json`, mode `0600`).
- `src/session.rs`: Session layout (`~/.neo/sessions/<id>/`), config, folder trust, `AGENTS.md` / skills injection, optional `--worktree`, out-of-band traces, and stats.
- `src/bash.rs`: The default execution tool (`bash -c`), process-group isolation and timeout kill, output spooling + middle truncation, default secret env scrubbing, optional OS sandbox (`sandbox-exec` / `bwrap`), and bounded `pre_bash` hook.
- `src/providers/`: Direct streaming HTTP+SSE clients for OpenAI Responses, Anthropic Messages, and OpenAI-compatible Chat Completions.
- `src/agent.rs`: Single ReAct loop, editable `transcript.json` with SHA check and `transcript.last_good.json` rollback, `repair_tool_pairs`, image attachment ingestion, and per-turn meter line.
- `src/repl.rs`: Minimal transparent-background `ratatui` TUI (lambda prompt, 3-zone layout, streaming Markdown, slash commands and skills).
- `src/mcp.rs`: Lazy CLI MCP client (`neo mcp tools` / `neo mcp call`), never injected into tool schemas.
- `src/acp.rs`: Thin ACP v1 stdio server (`neo acp`).

Rules:

- Use Machinist (`machinist` MCP `run_job` on `owainlewis/neo`) to build code changes into pull requests rather than making direct ad-hoc edits on `main`.
- Keep `bash` as the sole default tool (`subagent` is opt-in via config only). Never add file-edit/read/grep/todo/plan tools, automatic compaction, progress reminders, or approval prompts.
- Keep the single crate compact, `#![forbid(unsafe_code)]`, cross-platform on macOS and Linux, and free of `unwrap`/`expect`/`panic!` outside tests.
- Never call live LLM APIs from tests; use local mock HTTP/SSE servers.

Always verify before finishing:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
