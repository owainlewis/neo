---
title: Quick start
description: Go from a fresh Neo install to your first interactive or headless turn in under 60 seconds.
---

## 1. Authenticate

Neo supports official OpenAI **Sign in with ChatGPT** (PKCE loopback OAuth on `/v1/responses`) as well as standard API keys stored in `~/.neo/auth.json` (mode `0600`) or environment variables.

### Sign in with ChatGPT (Plus / Pro)

```bash
neo login
```

Opens your browser for official PKCE loopback OAuth (`127.0.0.1:1455/auth/callback`). Pass `--no-browser` on headless machines to print the URL instead.

### Save a provider API key

```bash
neo login openai        # or export OPENAI_API_KEY
neo login anthropic     # or export ANTHROPIC_API_KEY
neo login gemini        # or export GEMINI_API_KEY
neo login openrouter    # or export OPENROUTER_API_KEY
```

### Verify setup

```bash
neo doctor
```

## 2. Launch the TUI

Run `neo` inside any project directory:

```bash
neo
```

Neo opens a transparent-background `ratatui` interface with a `λ` prompt, streaming Markdown, collapsible single-line `bash` receipts, and a per-turn context, token, cache, and cost meter.

- **First run in a repo:** Neo prompts before trusting a workspace directory. Until you trust a folder, repo `AGENTS.md`, `.neo/skills`, and `.neo/plugins` are never loaded.
- **Multi-line input:** Press `Shift+Enter` or `Alt+Enter` for newlines, `Enter` to send, `Tab` to complete slash commands and skills.
- **Mid-turn control:** Scroll with `PgUp`/`PgDn` or `Shift+Up/Down`; press `Esc` to interrupt or jump back to the bottom.

## 3. Switch models and providers live

```bash
neo model                           # show active model, provider, auth, and known models
neo model --list                    # query /models on the active provider
neo model claude-sonnet-5-5         # save default model and provider in ~/.neo/config.json
```

Inside a live TUI session, run `/model` to switch models or providers mid-conversation. Neo automatically converts `transcript.json` into the new provider's native format.

## 4. Resume, script, or isolate runs

```bash
neo -c                                       # resume the latest session in this directory
neo sessions                                 # list recent sessions in this directory
neo -p "fix the failing test"                # headless single-prompt run
neo -p "run tests" --json --trust            # headless NDJSON event stream + ephemeral trust
neo --sandbox --worktree                     # isolated git worktree + OS write sandbox
neo stats                                    # token, cache hit rate, and cost summary
neo acp                                      # expose Neo as an ACP v1 stdio agent for editors
```

## 5. Customize on your terms

- **System prompt:** Run `neo prompt init` to copy the ~180-word default prompt to `~/.neo/prompt.md`, or tweak it live with `/prompt`.
- **Optional tools:** `bash` is the sole default tool. Enable parallel in-process subagents anytime with `neo tools enable subagent` or `/tools enable subagent`.
- **Plugins & skills:** Run `neo plugins init my-kit` to scaffold a plain-directory plugin with skills, lazy MCP servers, prompt snippets, or hooks.

Continue to [Customization & plugins](/docs/customization/) or the [CLI & TUI reference](/docs/cli/).
