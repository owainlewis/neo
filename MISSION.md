# Neo Mission

## Vision

Neo is a minimal, fast coding agent written in Rust.

Frontier models do not need bloated tool suites, opaque compaction pipelines, or heavyweight runtimes. They need a fast execution loop, a sharp system prompt you control, minimalist tools, and clean extension points you can turn on or off without paying tax when you leave them off.

## Core Principles

In priority order:

1. **Minimal model-facing surface:** `bash` is the sole default tool. Optional tools such as `subagent` are explicitly toggled on or off. Context lives in editable, provider-native `transcript.json` with safe rollback to `transcript.last_good.json`, accompanied by a transparent per-turn token, cost, and elapsed-time meter.
2. **Customizable system prompt:** The default runtime prompt (`src/prompt.md`) is ~180 words of plain runtime facts with zero workflow lectures. Users can replace or append to it globally (`~/.neo/prompt.md`), in config, per run via CLI flags, or live in the TUI (`/prompt`).
3. **Modular, zero-VM plugins:** Plugins are plain directories with a `plugin.json` manifest bundling skills, lazy MCP servers, prompt snippets, hooks, or opt-in tool flags. Enabling or disabling a plugin takes effect immediately without embedding a JavaScript/WASM runtime or inflating the default tool schema.
4. **Native speed and compact codebase:** Single Rust crate (`#![forbid(unsafe_code)]`), no `unwrap`/`expect`/`panic!` outside tests, sub-10 ms startup, stripped release binary under 10 MB, cross-platform on macOS and Linux.
5. **Boundary-first host safety:** Secret environment variables are scrubbed from `bash` by default, repository `AGENTS.md`, skills, and plugins require explicit folder trust, and `--worktree`, `--sandbox` (`sandbox-exec` / `bwrap`), and bounded `pre_bash` hooks isolate execution without approval-popup fatigue.
6. **Practical multi-provider auth and composability:** Official OpenAI Sign in with ChatGPT (`neo login`) plus standard API keys for OpenAI, Anthropic, Gemini, OpenRouter, and compatible gateways; composable primitives (`neo view`, `neo mcp`, `neo -p`, `neo acp`, `neo doctor`, `neo stats`).

## Non-Goals

- No specialized file-read, file-edit, grep, glob, todo, or plan tools in the core agent loop.
- No automatic context compaction or progress-nagging reminders.
- No embedded JavaScript/TypeScript plugin VM, background daemon, web UI, or Electron desktop shell.
- No unauthorized consumer OAuth scraping for third-party subscription plans.
- No per-command interactive approval popups.
