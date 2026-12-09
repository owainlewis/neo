# Neo

A minimal, fast coding agent written in Rust.

Neo gives frontier models a sharp ~180-word runtime prompt you can customize, one default `bash` tool, editable native context (`transcript.json`), and modular opt-in tools and plugins you can enable or disable at will.

## Vision

Most coding agents accumulate dozens of overlapping tools, hidden compaction pipelines, and heavyweight JavaScript runtimes. Neo takes the opposite bet:

- **Fast and compact:** Single Rust binary (`#![forbid(unsafe_code)]`), under 10 MB stripped, under 10 ms startup, zero daemon or Node runtime.
- **Customizable system prompt:** Ships with a ~180-word purely descriptive prompt (`src/prompt.md`) you can override or extend globally (`~/.neo/prompt.md`), per run (`--system-prompt`, `--system-prompt-file`, `--append-system-prompt`), or live in the TUI (`/prompt`).
- **Minimalist tools:** `bash` is the sole default tool. Optional built-in tools like `subagent` stay off until you enable them (`neo tools enable subagent` or `/tools enable subagent`).
- **Modular plugins:** Drop plain-directory plugins in `~/.neo/plugins/<name>/` or trusted `.neo/plugins/<name>/` to bundle skills, lazy MCP servers, prompt snippets, hooks, or opt-in tools. Toggle any plugin on or off with `neo plugins` or `/plugins` with zero VM overhead.
- **Model-owned context:** `transcript.json` is written in provider-native JSON after every turn. Edits are adopted automatically; API rejections roll back to `transcript.last_good.json` with the error shown.
- **Boundary-first safety:** Secret env vars (`*KEY*`, `*SECRET*`, `*TOKEN*`, `*PASSWORD*`, `*CREDENTIAL*`, `*PRIVATE*`, `*AUTH*`) scrubbed from `bash` by default, folder trust before loading repo `AGENTS.md`, skills, or plugins, plus `--sandbox` (`sandbox-exec` / `bwrap`), `--worktree`, and `pre_bash` hooks.
- **Multi-provider auth:** Official Sign in with ChatGPT (`neo login`) for Plus/Pro subscriptions on `/v1/responses`, plus API keys for OpenAI, Anthropic, Gemini, OpenRouter, and OpenAI-compatible gateways.

## Install

### Release installer (macOS and Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/owainlewis/neo/main/install.sh | bash
```

Options: `--version <tag>` and `--bin-dir <dir>` (default `~/.local/bin`).

### Homebrew (macOS and Linux)

```sh
brew install --cask owainlewis/tap/neo
```

### From source

```sh
just install              # builds release binary and installs to ~/.local/bin/neo
# or
cargo install --path .
```

## Quick Start

```sh
neo login                           # Sign in with ChatGPT (Plus/Pro)
neo login anthropic                 # Or save an API key (openai | anthropic | gemini | openrouter)
neo doctor                          # Verify config, auth, prompt, tools, plugins, and sandbox

neo                                 # Launch transparent-background TUI in current directory
neo -c                              # Resume the latest session in this directory
neo sessions                        # List recent sessions in this directory
neo -p "fix the failing test"       # Headless run
neo -p "run tests" --json --trust   # Headless NDJSON stream + trust ephemeral workspace

neo model                           # Show active model, provider, auth, and known models
neo model --list                    # Query available models from the active provider
neo model claude-sonnet-5-5         # Set default model and provider in ~/.neo/config.json

neo --sandbox --worktree            # Isolated git worktree + OS write sandbox
neo stats                           # Token, cache hit rate, and cost summary
neo acp                             # Expose Neo as an ACP v1 stdio agent
```

## Customizing the System Prompt

Neo resolves the system prompt in order: session override (`--system-prompt` / `/prompt set`) > file (`--system-prompt-file` / `system_prompt_file` / `~/.neo/prompt.md`) > built-in `src/prompt.md`, then appends `system_prompt_append` and any enabled plugin prompt snippets.

```sh
neo prompt                          # Inspect resolved prompt, source, and word count
neo prompt init                     # Copy default prompt to ~/.neo/prompt.md for editing
neo prompt reset                    # Clear config prompt overrides

neo --system-prompt-file ./prompt.md
neo --append-system-prompt "Always run cargo clippy after editing Rust files."
```

Available template placeholders: `{tools_line}`, `{transcript_path}`, `{neo_bin}`.

## Tools and Plugins

Keep the model's tool surface lean and opt into capabilities only when you want them:

```sh
neo tools                           # List core and optional tools with on/off status
neo tools enable subagent           # Enable parallel in-process subagents
neo tools disable subagent          # Return to bash only

neo plugins init my-kit             # Scaffold ~/.neo/plugins/my-kit/ (plugin.json, prompt.md, skills/)
neo plugins                         # List discovered plugins, scope, status, and capabilities
neo plugins disable my-kit          # Disable a plugin without deleting it
neo plugins enable my-kit           # Re-enable it
neo plugins info my-kit             # Show manifest details and paths

neo --disable-plugin my-kit         # Disable a plugin for one run
neo --enable-plugin my-kit          # Enable a plugin for one run
```

A plugin is a directory containing `plugin.json`:

```json
{
  "name": "my-kit",
  "version": "0.1.0",
  "description": "Team review skills and lazy MCP server",
  "prompt": "prompt.md",
  "skills_dir": "skills",
  "mcp_servers": {
    "docs": { "command": "npx", "args": ["-y", "my-docs-mcp"] }
  },
  "tools": ["subagent"]
}
```

Project plugins in `.neo/plugins/` are ignored until you trust the workspace directory.

## Interactive TUI

Neo renders a transparent-background `ratatui` TUI with a `λ` prompt, streaming Markdown, collapsible single-line tool receipts, bracketed paste, multi-line input (`Shift+Enter` or `Alt+Enter`), Tab completion for slash commands and skills, and mid-turn scrolling (`PgUp`/`PgDn`, `Shift+Up/Down`, `Esc` to interrupt or jump to bottom).

Slash commands:

| Command | Action |
| --- | --- |
| `/model [num\|name] [--save]` | Switch model or provider live (converts `transcript.json` automatically) |
| `/prompt [show\|set\|append\|file\|reset] [--save]` | Inspect or customize the system prompt live |
| `/tools [enable\|disable <tool>\|save]` | Toggle optional tools |
| `/plugins [enable\|disable\|info <name>] [--save]` | Toggle modular plugins live |
| `/skills` | List skills from user, trusted project, and enabled plugins (`/<skill> [args]` runs one) |
| `/effort [low\|medium\|high] [--save]` | Set reasoning effort |
| `/sandbox [--save]` | Toggle OS write sandbox |
| `/verbose` | Toggle bash command and output previews |
| `/sessions` | List recent sessions for this directory |
| `/context` | Show `transcript.json` path, item count, tokens, and edits |
| `/stats` | Show full session meter |
| `/login` | Sign in with ChatGPT |
| `/new` / `/clear` / `/help` / `/exit` | Session and viewport controls |

## Composable CLI Primitives

- `neo view <image>`: Queue PNG, JPEG, GIF, or WebP images from `bash` for the next turn without adding an image tool schema.
- `neo mcp servers | tools <server> | call <server> <tool> '<json>'`: Query MCP servers configured in `~/.neo/config.json` or enabled plugins lazily from `bash`.
- `neo acp`: Run Neo as an ACP v1 JSON-RPC stdio server for editors.

## Documentation

- [MISSION.md](MISSION.md) — product vision, priorities, and non-goals
- [docs/customization.md](docs/customization.md) — system prompts, plugins, skills, lazy MCP, hooks, and config reference
- [docs/architecture.md](docs/architecture.md) — module map, runtime loop, session layout, and safety boundaries
- [AGENTS.md](AGENTS.md) — contributor and coding-agent instructions
