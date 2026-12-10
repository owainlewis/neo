# Customizing Neo

Neo keeps its default surface minimal and lets you shape the prompt, tools, plugins, skills, MCP servers, and hooks explicitly.

## 1. System Prompt & Project Instructions (`AGENTS.md`)

Neo ships with a ~180-word runtime prompt ([src/prompt.md](../src/prompt.md)) that describes the loop, tools, editable `transcript.json`, `neo view`, and per-turn meter without dictating workflow.

For project-level instructions, `AGENTS.md` in the current folder root is the canonical file (loaded when the directory is trusted or `--trust` is passed). You can point Neo at a different file via `agents_file` in `~/.neo/config.json` or `--agents-file <path>` (set `""` to disable project instructions). Global user instructions live in `~/.neo/AGENTS.md`.

### Precedence

1. Inline override: `--system-prompt "..."` or `config.system_prompt` or `/prompt set ...`
2. File override: `--system-prompt-file <path>` or `config.system_prompt_file` or `/prompt file <path>`
3. Global prompt file: `~/.neo/prompt.md` (loaded automatically when present)
4. Built-in default: `src/prompt.md`

After resolving the base prompt, Neo appends `system_prompt_append` (or `--append-system-prompt`) and any enabled plugin prompt snippets, then substitutes placeholders:

- `{tools_line}`: `Tool: bash.` or `Tools: bash, subagent.`
- `{transcript_path}`: absolute path to the session's `transcript.json`
- `{neo_bin}`: absolute path to the running `neo` executable

### Commands

```sh
neo prompt                  # Print active prompt, source, and word count
neo prompt init             # Write built-in default to ~/.neo/prompt.md
neo prompt path             # Print ~/.neo/prompt.md
neo prompt reset            # Clear config prompt overrides
```

Inside the TUI:

```text
/prompt
/prompt set You are a terse Rust reviewer. {tools_line}
/prompt append Prefer small diffs and always run cargo test. --save
/prompt file ~/.neo/prompts/security.md --save
/prompt reset --save
```

## 2. Enabling and Disabling Tools

`bash` is Neo's core execution tool and stays enabled. Optional tools start disabled so the model's tool schema stays minimal.

```sh
neo tools                   # Show tool status
neo tools enable subagent   # Enable parallel in-process subagents globally
neo tools disable subagent  # Disable subagents globally

neo --subagents             # Enable subagent for one run
neo --tools bash,subagent   # Explicit tool list for one run
```

Inside the TUI:

```text
/tools
/tools enable subagent --save
/tools disable subagent --save
```

## 3. Plugins

A Neo plugin is a directory containing `plugin.json`:

- User plugins: `~/.neo/plugins/<name>/plugin.json`
- Project plugins: `<repo>/.neo/plugins/<name>/plugin.json` (loaded only when `<repo>` is trusted)

Project plugins override user plugins of the same name. All relative paths in `plugin.json` are strictly constrained inside the plugin directory; `..` traversal and escaping symlinks are rejected.

### Quick Start

```sh
neo plugins init review-kit
neo plugins
neo plugins info review-kit
neo plugins disable review-kit
neo plugins enable review-kit
```

Inside the TUI, `/plugins enable <name> [--save]` and `/plugins disable <name> [--save]` take effect immediately without restarting Neo.

### `plugin.json` Schema

Every field is optional (`name` defaults to the directory name):

```json
{
  "name": "review-kit",
  "version": "0.1.0",
  "description": "Code review skills, prompt guidance, and GitHub MCP",
  "prompt": "prompt.md",
  "prompt_append": "Cite file paths and line numbers for every finding.",
  "skills_dir": "skills",
  "mcp_servers": {
    "github": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "env": { "GITHUB_TOKEN": "${GITHUB_TOKEN}" }
    }
  },
  "tools": ["subagent"],
  "pre_bash_hook": "hooks/check.sh"
}
```

Capabilities when enabled:

- `prompt` / `prompt_append`: appended to the system prompt in a `<plugin name="...">` block (capped at 10,000 chars per plugin).
- `skills_dir`: defaults to `skills`; every `<skills_dir>/<skill>/SKILL.md` is listed by `/skills` and runnable via `/<skill> [args]` in the TUI.
- `mcp_servers`: merged into `neo mcp servers | tools | call` (entries in `~/.neo/config.json` take precedence on name collisions).
- `tools`: optional built-in tools to activate while the plugin is enabled (e.g. `subagent`).
- `pre_bash_hook`: executable script run before `bash` commands if `config.pre_bash_hook` is unset.

## 4. Skills

Skills are plain Markdown files stored at:

1. `~/.neo/skills/<name>/SKILL.md` (user scope)
2. `<repo>/.neo/skills/<name>/SKILL.md` (project scope, requires trust; overrides user)
3. `<plugin>/skills/<name>/SKILL.md` (plugin scope, active while plugin is enabled)

Skills are explicit-only by design: they run solely when you invoke `/<name> [args]`, and are never auto-injected into the model's `<context>`, so an unrelated skill cannot hijack an ordinary prompt. Use `/skills` to list them and `/context` to see which instruction files (`~/.neo/AGENTS.md`, trusted project `agents_file`) are active.

Optional YAML frontmatter `description` populates `/skills`:

```markdown
---
description: Run a focused security review on staged changes
---

Inspect `git diff --cached` and report concrete security bugs with reproduction steps.
```

Run any skill directly in the TUI as `/<name> [extra instructions]`.

## 5. Lazy MCP Servers

Neo never injects MCP tool schemas into the model's system prompt or tool list. Instead, configured server names (from `~/.neo/config.json` and enabled plugins) are listed in `<mcp>` on turn 1, and the model queries them on demand via `bash`:

```sh
neo mcp servers
neo mcp tools <server>
neo mcp call <server> <tool> '{"query":"..."}'
```

Both stdio (`command`, `args`, `env`) and streamable HTTP (`url`, `headers`) transports are supported, with `${ENV_VAR}` expansion in `env` and `headers`.

## 6. `pre_bash_hook`

Set `pre_bash_hook` in `~/.neo/config.json` (or a plugin) to an executable path or shell command. Before each `bash` command runs, Neo executes `sh -c <hook>` in `workdir` with secret environment variables scrubbed, stdin closed (`/dev/null`), `NEO_BASH_COMMAND` set to the command string, and a 15-second timeout. Exit `0` allows execution; any non-zero exit blocks the command and returns stderr (or stdout if stderr is empty) to the model.

## 7. Global Config Reference (`~/.neo/config.json`)

```json
{
  "provider": "openai-responses",
  "model": "gpt-6-astra",
  "api_base": "https://api.openai.com/v1",
  "api_key_env": "OPENAI_API_KEY",
  "auth": "auto",
  "reasoning_effort": "medium",
  "max_output_tokens": null,
  "bash_timeout_s": 120,
  "tool_output_max_chars": 40000,
  "image_max_bytes": 4000000,
  "status_line": true,
  "max_turns": 200,
  "max_cost_usd": null,
  "context_window": null,
  "sandbox": false,
  "tools": ["bash"],
  "disabled_plugins": [],
  "system_prompt": null,
  "system_prompt_file": null,
  "system_prompt_append": null,
  "agents_file": "AGENTS.md",
  "max_subagent_depth": 2,
  "allow_env": [],
  "pre_bash_hook": null,
  "mcp_servers": {}
}
```
