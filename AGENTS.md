# Neo Workspace Instructions

Neo is a minimal, fast coding agent written in Rust (`src/`):

- `src/prompt.md`: ~180-word purely descriptive default system prompt. Do not add workflow rules or behavioral lectures.
- `src/auth.rs`: Official OpenAI Sign in with ChatGPT (PKCE loopback OAuth via `dynamic_agent_client`) and local API key storage (`~/.neo/auth.json`, mode `0600`).
- `src/session.rs`: Session layout (`~/.neo/sessions/<id>/`), strict config loading, customizable system prompt resolution/rendering, folder trust, `AGENTS.md` context injection, explicit-only skill discovery (never auto-injected into `<context>`), optional `--worktree`, out-of-band traces, and stats.
- `src/plugins.rs`: Out-of-process plugin discovery (`~/.neo/plugins/` and trusted `.neo/plugins/`), `plugin.json` manifest validation with strict path containment, enable/disable via `disabled_plugins`, capability merging (skills, lazy MCP, prompt snippets, hooks, opt-in tools), and scaffolding (`neo plugins init`).
- `src/bash.rs`: The sole default execution tool (`bash -c`), process-group isolation and timeout kill, output spooling + middle truncation, default secret env scrubbing, optional OS sandbox (`sandbox-exec` / `bwrap`), and bounded `pre_bash` hook.
- `src/providers/`: Direct streaming HTTP+SSE clients for OpenAI Responses, Anthropic Messages, and OpenAI-compatible Chat Completions.
- `src/agent.rs`: Single ReAct loop, editable `transcript.json` with SHA check and `transcript.last_good.json` rollback, `repair_tool_pairs`, concurrent opt-in `subagent`, image attachment ingestion, and per-turn meter line.
- `src/repl.rs`: Minimal transparent-background `ratatui` TUI (`λ` prompt, 3-zone layout, streaming Markdown, bracketed paste, multi-line composer, Tab completion, resumed-session hydration, slash commands, explicit `/<skill> [args]` and `/skills`, `/context` listing active instruction files).
- `src/mcp.rs`: Lazy CLI MCP client (`neo mcp servers | tools | call`), merging config and enabled plugins without injecting MCP tool schemas.
- `src/acp.rs`: Thin ACP v1 stdio server (`neo acp`).
- `src/main.rs`: CLI entry point (`neo`, `-p`, `-c`, `login`, `logout`, `model`, `tools`, `plugins`, `prompt`, `sessions`, `doctor`, `view`, `mcp`, `acp`, `stats`, `version`).

Rules:

- Use Machinist (`machinist` MCP `run_job` on `owainlewis/neo`) to build code changes into pull requests rather than making direct ad-hoc edits on `main`. Note: GitHub App pushes cannot modify `.github/workflows/*.yml` without `workflows` permission; apply those patches with user `gh` credentials.
- Follow `WORKFLOW.md` and `principles.md` for all code changes and RSI loops: branch from `origin/main`, pass local Code Mode checks (`./check.sh --full`), run a fresh read-only subagent review on `git diff origin/main...HEAD`, open a PR (label `RSI` for autonomous RSI loops), and wait for green macOS and Linux CI before merging. Never push directly to `main`.
- Keep `bash` as the sole default tool (`subagent` is opt-in via config or plugins). Never add file-edit/read/grep/todo/plan tools, embedded JS/WASM plugin VMs, automatic compaction, progress reminders, or approval prompts.
- Keep the single crate compact (`< 10 MB` stripped binary, `< 10 ms` startup), `#![forbid(unsafe_code)]`, cross-platform on macOS and Linux, and free of `unwrap`/`expect`/`panic!` outside tests.
- Never call live LLM APIs from tests; use local mock HTTP/SSE servers.

Always verify before finishing:

```sh
./check.sh         # fast local Code Mode verification (or `just check`)
./check.sh --full  # full RSI gate with release budgets and metrics (or `just rsi-check`)
```
