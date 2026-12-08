# Neo

An ultra-minimalist coding agent harness written in Rust.

Neo gives frontier models a ~180-word runtime description, one `bash` tool, editable context (`transcript.json`), and a per-turn resource meter. Everything else stays out of the model's way.

## Highlights

- **One tool (`bash`):** Model-chosen timeouts, process-group kill on timeout or Ctrl-C, full output spooled to disk, middle-truncated in context.
- **Model-owned context:** `transcript.json` is written in provider-native JSON after every turn. Edits are adopted automatically; API rejections roll back to `transcript.last_good.json` with the error shown.
- **Per-turn meter:** Turn count, context size, cumulative input/cached/output tokens, USD cost, and elapsed time appended after every turn.
- **OpenAI subscription + API keys:** Official Sign in with ChatGPT (`neo login`) for Plus/Pro subscriptions on `/v1/responses`, plus API keys for OpenAI, Anthropic, Gemini, OpenRouter, and OpenAI-compatible gateways.
- **Composable CLI:** `neo view <image>` attaches images without a second tool schema, `neo mcp` calls MCP servers lazily without schema bloat, `neo -p` runs headless or as a subagent, `neo acp` speaks ACP v1 over stdio, and `neo stats` reports token efficiency.
- **Boundary-first host safety:** Secret env vars (`*KEY*`, `*SECRET*`, `*TOKEN*`) scrubbed from bash by default, folder trust before loading repo `AGENTS.md` or skills, plus optional `--worktree`, `--sandbox`, and `pre_bash` hooks.

## Quick Start

```sh
neo login                           # Sign in with ChatGPT (Plus/Pro)
neo login anthropic                 # Or save an API key (openai | anthropic | gemini | openrouter)
neo model                           # Show current model, provider, auth, and known models
neo model --list                    # Query available models from the active provider
neo model gpt-6.2-astra             # Set default model in ~/.neo/config.json
neo tools enable subagent           # Opt in to the in-process subagent tool (bash is sole default)
neo                                 # Interactive inline REPL in current directory
neo -c                              # Continue last session here
neo -p "fix the failing test"       # Headless run
neo --subagents --sandbox           # Enable subagents + OS write sandbox for this run
neo --worktree --sandbox            # Isolated git worktree + OS write sandbox
neo stats                           # Token, cache hit rate, and cost summary across runs
neo acp                             # Expose Neo as an ACP v1 agent over stdio
```
