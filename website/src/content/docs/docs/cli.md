---
title: CLI & TUI reference
description: Every Neo subcommand, CLI flag, composable primitive, and interactive TUI slash command.
---

## Subcommands

| Command | Description |
| --- | --- |
| `neo` | Launch interactive transparent-background TUI in the current directory |
| `neo -c` / `--continue` | Resume the most recent session in this directory |
| `neo -p <prompt>` | Run headless with a single prompt (pass `-` to read from stdin) |
| `neo login [provider]` | Sign in with ChatGPT (default) or save a provider API key (`openai`, `anthropic`, `gemini`, `openrouter`, or `<ENV_VAR>`) |
| `neo logout` | Sign out of ChatGPT |
| `neo model [name] [provider]` | View or set default model and provider (`-l`/`--list` queries `/models`) |
| `neo tools [list\|enable\|disable <name>]` | View or toggle optional built-in tools (`bash` default; `subagent` opt-in) |
| `neo plugins [list\|enable\|disable\|info\|init <name>]` | Discover, inspect, toggle, or scaffold zero-VM plugins |
| `neo prompt [show\|path\|init\|reset]` | Inspect, copy to `~/.neo/prompt.md`, or reset the system prompt |
| `neo sessions [-n <limit>] [-a\|--all]` | List recent sessions in this directory (or across all directories with `-a`) |
| `neo doctor` | Check config, auth, prompt, tools, plugins, and sandbox health |
| `neo view <image> [--session <dir>]` | Queue a PNG, JPEG, GIF, or WebP image from `bash` for the next turn |
| `neo mcp servers \| tools <srv> \| call <srv> <tool> [json]` | Query configured and plugin MCP servers lazily from `bash` |
| `neo acp` | Expose Neo over ACP v1 JSON-RPC on stdio for editors |
| `neo stats [-n <limit>]` | Print token efficiency, cache hit rate, and cost summary across recent sessions |
| `neo version` | Print Neo version |

## Run flags

| Flag | Description |
| --- | --- |
| `-p, --prompt <text>` | Headless single-prompt run (`-` reads stdin) |
| `--json` | Stream NDJSON events and final usage/cost to stdout (requires `-p`) |
| `--trust` | Trust the working directory for this run without writing `~/.neo/trusted.json` |
| `-c, --continue` | Resume the most recent session in the current directory |
| `--provider <name>` | `openai-responses`, `anthropic`, `openai-chat`, `gemini`, or `openrouter` |
| `-m, --model <name>` | Override the active model |
| `--api-base <url>` | Override the provider API base URL |
| `--api-key-env <var>` | Environment variable holding the API key |
| `--auth <mode>` | `auto`, `chatgpt`, `api_key`, or `none` |
| `--effort <level>` | Reasoning effort: `low`, `medium`, or `high` |
| `--subagents` | Enable the opt-in `subagent` tool for this run |
| `--tools <list>` | Comma-separated enabled tools (default `bash`; optional `subagent`) |
| `--system-prompt <text>` | Replace the default system prompt with inline text |
| `--system-prompt-file <path>` | Replace the default system prompt with a Markdown/text file |
| `--append-system-prompt <text>` | Append extra instructions to the active system prompt |
| `--agents-file <path>` | Project instructions file relative to workdir or absolute (default `AGENTS.md`; `""` disables) |
| `--enable-plugin <name>` | Enable a plugin for this run (repeatable) |
| `--disable-plugin <name>` | Disable a plugin for this run (repeatable) |
| `--worktree` | Run inside a separate Git worktree under `~/.neo/worktrees/` |
| `--sandbox` | Restrict `bash` writes to the [allowed locations](/docs/safety/) |
| `--allow-env <var>` | Pass specific env var(s) into `bash` despite secret scrubbing (repeatable) |
| `--max-turns <n>` | Maximum turns per prompt (default `200`) |
| `--max-cost <usd>` | Stop automatically when cumulative session cost reaches this cap |
| `--session <dir>` | Use an explicit session directory |

## Interactive TUI slash commands

| Command | Action |
| --- | --- |
| `/model [num\|name] [--save]` | Switch model or provider live (converts `transcript.json` automatically) |
| `/prompt [set\|append\|file\|reset] [--save]` | Inspect or customize the system prompt live |
| `/tools [enable\|disable <tool>] [--save]` | List or toggle optional built-in tools |
| `/plugins [enable\|disable\|info <name>] [--save]` | List or toggle modular plugins live |
| `/skills` | List available skills from user, trusted project, and enabled plugins (`/<skill> [args]` invokes one) |
| `/effort [low\|medium\|high] [--save]` | Set reasoning effort |
| `/sandbox [--save]` | Toggle OS write sandbox |
| `/verbose` | Toggle bash command and output previews |
| `/sessions` | List recent sessions in this directory |
| `/context` | Show `transcript.json` path, context size, edits, and active instruction files |
| `/stats` | Show full session meter |
| `/login` | Sign in with ChatGPT |
| `/new` / `/clear` / `/help` / `/exit` | Session and viewport controls |

## TUI keyboard shortcuts

| Key | Action |
| --- | --- |
| `Enter` | Send prompt or run slash command |
| `Shift+Enter` / `Alt+Enter` | Insert newline in composer |
| `Tab` | Complete slash command or `/<skill>` name |
| `Up` / `Down` | Cycle composer input history |
| `PgUp` / `PgDn`, `Shift+Up` / `Shift+Down` | Scroll transcript history |
| `Ctrl+Home` / `Ctrl+End` | Jump to the top or bottom of the transcript |
| `Esc` | Interrupt an active turn or, when idle, jump to the bottom of a scrolled transcript |
| `Ctrl+C` | Interrupt active turn; when idle, clear input (press twice to exit) |
| `Ctrl+D` | Exit when idle with an empty composer. Otherwise delete the character under the cursor, if any. |
