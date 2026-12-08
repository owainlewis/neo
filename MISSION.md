# Neo Mission (Ultra-Minimalist Agent Harness)

## Purpose

Neo is an ultra-minimalist coding agent harness written in Rust. It gives frontier models a ~180-word runtime description, one `bash` tool, editable context, and a per-turn resource meter, leaving strategy, tool composition, and memory management to the model.

## Priorities

In order:

1. Minimal model-facing surface: `bash` as the sole default execution tool (with optional opt-in `subagent` via config), descriptive runtime prompt with zero workflow rules, editable provider-native `transcript.json` with safe rollback, and a per-turn token/cost/time meter.
2. Minimal codebase: single Rust crate (`#![forbid(unsafe_code)]`), sub-10 ms startup, single static binary under 10 MB, zero background daemon or web/Electron stack.
3. Practical auth: official OpenAI Sign in with ChatGPT (`neo login`) for ChatGPT Plus/Pro subscriptions, plus standard API keys for OpenAI, Anthropic, Gemini, OpenRouter, and OpenAI-compatible gateways.
4. Boundary-first host safety: secret env scrubbing by default, folder trust before loading repo `AGENTS.md` or skills, optional `--worktree` git isolation, optional `--sandbox` (`sandbox-exec` / `bwrap`), and optional `pre_bash` hook.
5. Composable CLI primitives: `neo view <path>` for images, `neo mcp` for lazy MCP without schema bloat, `neo -p` for headless/subagent runs, `neo acp` for ACP v1 clients, and `neo stats` for token-efficiency tracking.

## Non-goals

- No specialized file-edit, read, grep, glob, todo, or plan tools (`subagent` is the sole opt-in config tool).
- No automatic context compaction or progress-nagging reminders.
- No background daemon, web UI, or Electron desktop app.
- No unauthorized consumer OAuth scraping for Claude Pro/Max or Google AI Ultra.
- No per-command interactive approval popups.
