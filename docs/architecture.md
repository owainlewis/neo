# Neo Architecture

Neo is a single Rust binary crate (`neo`, `#![forbid(unsafe_code)]`) built around one ReAct loop, a customizable system prompt, one default execution tool (`bash`), and modular out-of-process plugins.

## Module Map

- `src/main.rs`: CLI argument parsing and subcommand dispatch (`neo`, `-p`, `-c`, `login`, `logout`, `model`, `tools`, `plugins`, `prompt`, `sessions`, `doctor`, `view`, `mcp`, `acp`, `stats`, `version`).
- `src/session.rs`: Session layout (`~/.neo/sessions/<id>/`), strict config loading (`~/.neo/config.json`, `<session>/config.json`), prompt resolution and rendering, folder trust (`~/.neo/trusted.json`), `AGENTS.md` context injection, explicit-only skill discovery, `--worktree` git isolation, out-of-band API traces (`~/.neo/traces/<id>/`), and image queue (`pending_images.json`).
- `src/plugins.rs`: Out-of-process plugin discovery (`~/.neo/plugins/` and trusted `<workdir>/.neo/plugins/`), manifest parsing (`plugin.json`), strict directory-containment path checks, enable/disable filtering (`disabled_plugins`), capability merging (skills, lazy MCP servers, prompt snippets, `pre_bash` hook, opt-in tools), and `neo plugins init` scaffolding.
- `src/auth.rs`: Official OpenAI Sign in with ChatGPT PKCE loopback OAuth (`dynamic_agent_client`, `chatgpt.tokens.use.direct`, `127.0.0.1:1455/auth/callback`), deadlock-free async token refresh with file locking, and mode-`0600` API key storage (`~/.neo/auth.json`).
- `src/bash.rs`: Non-login `bash -c` execution with process-group isolation (`killpg` on timeout or cancel), output spooling (`log/outputs/`) with middle truncation, default secret environment variable scrubbing, optional OS write sandbox (`sandbox-exec` on macOS, `bwrap` on Linux), and bounded 15-second `pre_bash` hook execution.
- `src/providers/`: Direct streaming HTTP+SSE clients for OpenAI Responses (`openai.rs`), Anthropic Messages (`anthropic.rs`), and OpenAI-compatible Chat Completions (`openai_chat.rs`), plus shared `SseParser`, cross-provider transcript conversion, model discovery, and pricing (`mod.rs`).
- `src/agent.rs`: Single ReAct turn loop, editable provider-native `transcript.json` with SHA-256 edit detection and tail-preserving rollback to `transcript.last_good.json`, `repair_tool_pairs`, concurrent in-process `subagent` execution with depth cap and rolled-up usage, live `switch_model`, and per-turn `[harness]` meter.
- `src/repl.rs`: Transparent-background `ratatui` TUI with `λ` prompt, 3-zone layout, streaming Markdown, collapsible single-line tool/subagent rows, bracketed paste, multi-line composer, slash command and skill Tab completion, resumed-session hydration, and non-blocking turns with `Esc`/`Ctrl-C` cancel.
- `src/mcp.rs`: Lazy CLI MCP client over stdio and streamable HTTP (`neo mcp servers | tools | call`), merging `~/.neo/config.json` and enabled plugins without injecting MCP schemas into model tool definitions.
- `src/acp.rs`: Thin ACP v1 JSON-RPC stdio server (`neo acp`) with live `session/cancel`.

## Prompt and Plugin Pipeline

On session start (and whenever `/prompt`, `/plugins`, or `/tools` changes live):

1. Base system prompt resolves in priority order: inline `system_prompt` > `system_prompt_file` > `~/.neo/prompt.md` > embedded `src/prompt.md`.
2. Enabled plugins are discovered from `~/.neo/plugins/` and, only if the workspace is trusted, `<workdir>/.neo/plugins/`. Plugins listed in `disabled_plugins` or with invalid manifests are excluded.
3. Effective tools merge `cfg.tools` (`bash` always first) with optional tools requested by enabled plugins, bounded by `max_subagent_depth`.
4. `system_prompt_append` and enabled plugin prompt snippets are appended, and `{tools_line}`, `{transcript_path}`, `{neo_bin}` are expanded.
5. On the first user turn, `<context>` injects environment metadata, user `~/.neo/AGENTS.md`, the trusted workspace instructions file (`agents_file`, default `AGENTS.md` in workdir root), and effective MCP server names. Skills are explicit-only: they run solely via `/<skill> [args]` (listed by `/skills`) and are never auto-injected into `<context>`. `/context` reports which instruction files are active.

## Disk Layout

```text
~/.neo/
  auth.json                 # Mode 0600 OAuth tokens and API keys
  config.json               # Global defaults (model, tools, prompt, disabled_plugins, mcp_servers)
  prompt.md                 # Optional global custom system prompt
  trusted.json              # Canonical paths of trusted workspaces
  history.txt               # Interactive composer history
  plugins/<name>/           # User plugins (plugin.json, prompt.md, skills/, hooks/)
  skills/<name>/SKILL.md    # User skills
  worktrees/<id>/           # Optional --worktree checkouts
  sessions/<stamp>-<id>/
    config.json             # Frozen per-session configuration
    prompt.md               # Editable per-session base prompt
    transcript.json         # Editable provider-native conversation history
    pending_images.json     # Images queued by `neo view`
    .state/
      meta.json             # Turn, token, cost, and SHA metadata
      transcript.last_good.json
    log/
      journal.jsonl         # Structured event journal
      outputs/              # Full spooled stdout/stderr per bash call
  traces/<stamp>-<id>/      # Out-of-band raw request/response traces
```

## Security Boundaries

- **Environment scrubbing:** `bash` and `pre_bash_hook` strip env vars matching `*KEY*`, `*SECRET*`, `*TOKEN*`, `*PASSWORD*`, `*CREDENTIAL*`, `*PRIVATE*`, and `*AUTH*` unless explicitly listed in `allow_env`, and `bash` runs non-login `bash -c` so login profiles cannot silently re-export secrets. Scrubbing is name-pattern-based and does not hide non-matching env var names or credential files on disk.
- **Folder trust:** Project instructions (`AGENTS.md` by default, configurable via `agents_file`), `.neo/skills`, and `.neo/plugins` are never loaded until the directory is recorded in `~/.neo/trusted.json` or explicitly trusted for one run with `--trust`. Relative `agents_file` symlinks escaping the workspace are rejected.
- **Plugin path containment:** Relative paths inside `plugin.json` (`prompt`, `skills_dir`, `pre_bash_hook`) are canonicalized and rejected if they traverse or symlink outside the plugin directory.
- **OS write sandbox:** `--sandbox` restricts filesystem writes to the workdir, session dir, linked git worktree metadata, and session-local `TMPDIR` using `sandbox-exec` (macOS) or `bwrap` (Linux). Reads remain unrestricted so compilers, toolchains, and system libraries work normally.
