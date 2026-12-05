# Rust port: status

Owner-approved experiment on the `rust-port` branch only. `MISSION.md` says
"Preserve one native Go binary"; the owner knows, and nothing here changes the
default branch, the Go code's behaviour, or `MISSION.md`.

A later run must be able to resume from this file alone. Read it top to bottom,
then start at **Next step**.

## Phase checklist

- [x] **Phase 1** — language-neutral conformance suite (`conformance/`)
- [ ] **Phase 2** — Rust port of everything except the interactive TUI (`rust/`)
- [ ] **Phase 3** — interactive TUI (ratatui + crossterm)
- [ ] **Phase 4** — comparison report (`rust/COMPARISON.md`) and non-blocking CI job

## Next step

Start Phase 2. Nothing exists in `rust/` yet except this file.

1. `cargo init --name neo rust` (binary crate named `neo`; add `#![forbid(unsafe_code)]`).
2. Port in the order below, running `conformance/run.sh rust/target/debug/neo <module>`
   after each step. Each row names the conformance module that judges it.
3. Phase 2 is done when `conformance/run.sh rust/target/release/neo` (headless
   tier, no `--interactive`) passes 3 times in a row and `cargo fmt --check`,
   `cargo clippy --all-targets -- -D warnings` and `cargo test` are clean.

Suggested order (Go package → conformance module that covers it):

| # | Port | Go source | Judged by |
| --- | --- | --- | --- |
| 1 | CLI dispatch, usage/version text, `--agent` extraction, Go-`flag`-style `run` parsing, JSON result encoder | `cmd/neo/main.go` | `test_cli` |
| 2 | config (embedded defaults via `include_str!`, first-file-wins, validation messages) | `internal/config` | `test_config` |
| 3 | llm types, `HTTPError`, API-key lookup, retry/backoff | `internal/llm`, `internal/llm/retry` | `test_retry` |
| 4 | Anthropic adapter (SSE reassembly, cache breakpoints) | `internal/llm/anthropic` | `test_providers.Anthropic`, `EveryProvider.*__anthropic` |
| 5 | OpenAI Responses, Codex subscription stream, chat completions/OpenRouter, Google | `internal/llm/{openai,chatcompletions,openrouter,google}` | `test_providers` |
| 6 | agent loop (policy-free), tool registry, parallel scheduling | `internal/agent`, `internal/tools/tool.go` | `test_providers`, `test_tools` |
| 7 | tools: bash, read/write/edit, grep/glob (shell out to `rg`), atomicfile | `internal/tools`, `internal/atomicfile` | `test_tools` |
| 8 | workspace, projectctx, profile, system prompt assembly | `internal/{workspace,projectctx,profile}` | `test_context` |
| 9 | compaction | `internal/compact` | `test_compaction` |
| 10 | session store, `sessions`/`sessions search`, tabwriter-equivalent output | `internal/session`, `cmd/neo/sessions.go` | `test_sessions` |
| 11 | doctor, logout, auth store/token source, logging | `cmd/neo/doctor.go`, `internal/auth`, `internal/logx` | `test_doctor` |
| 12 | not reachable headless, port with unit tests only: skills, subagent, workflow, approval, `neo login` device flow | `internal/{skills,subagent,workflow,approval,auth}` | Go unit tests ported; interactive tier in Phase 3 |

Port the Go unit tests next to each module as you go.

## Phase 1: what exists

`conformance/` — see `conformance/README.md` for how it works.

- `conformance/run.sh <binary>` runs the headless tier (282 tests).
- `conformance/run.sh <binary> --interactive` adds the interactive tier (15
  tests that drive the TUI through a pty). Phase 2 is judged by the headless
  tier; Phase 3 by both.
- `just conformance [binary]` (no argument: builds and tests the Go binary).

Results against the Go binary (`nightly-20261007-f2bc8d1`, identical commit to
`main` at branch time):

| Tier | Tests | Result | Runs |
| --- | --- | --- | --- |
| headless | 282 | 282 pass | 4 consecutive runs, ~55 s each |
| interactive | 15 | 15 pass | 3 consecutive runs, ~24 s each |

Rust binary: not built yet (0/297).

### Coverage map

| Required scenario | Where |
| --- | --- |
| Plain answer, every provider | `test_providers.EveryProvider.test_plain_answer__*` |
| Tool calls, parallel tool calls, result ordering | `test_providers.EveryProvider`, `test_tools.Bash.test_serial_execution_in_call_order` |
| read/write/edit/bash/grep/glob incl. failures (edit target not found, non-unique, missing file, timeout, non-zero exit) | `test_tools` |
| Malformed chunks, mid-stream disconnects | `test_retry.AnthropicStream`, `test_providers` (malformed tool arguments, undecodable bodies) |
| 429 / 5xx retry, backoff, `Retry-After` | `test_retry.Retries`, `test_retry.Backoff` |
| Permission modes | Removed from neo before this work: `--permission` and the `permissions` config key are hard errors (`test_cli`, `test_config`). `tool_approvals` replaced them and is interactive-only: `test_tools.Registry.test_tool_approvals_do_not_gate_headless_runs`, `test_interactive` approval tests |
| AGENTS.md into the system prompt | `test_context.AgentsFile` |
| Skills | Not advertised headless (`test_context`); catalog + `/name` + `$name` expansion in `test_interactive` |
| Subagent delegation | `test_interactive` (4 tests); headless has no `agent` tool (`test_tools.Registry`) |
| Compaction | `test_compaction` |
| Session persistence and resume | File format via `neo sessions` (`test_sessions`); create/save/resume via `test_interactive` |
| Provider and model selection | `test_config.Discovery`, `test_providers.OpenAISubscription` |
| Error exit codes and messages: bad config, missing credentials | `test_config.Invalid`, `test_config.Credentials`, `test_cli.UsageErrors` |

## Judgement calls

1. **No Go code was changed.** The brief allowed adding a base-URL override to
   the Go binary if none existed. None exists (endpoints are constants), but an
   override was not needed: the fake provider is an HTTPS-intercepting proxy and
   the binary is pointed at it with `HTTPS_PROXY` + `SSL_CERT_FILE`, both of
   which Go's default transport honours on Linux. The suite therefore runs
   against unmodified release binaries. Consequence for the port: the Rust
   HTTP client must honour `HTTPS_PROXY` and load roots from `SSL_CERT_FILE`
   (reqwest with `rustls-tls-native-roots` does both).
2. **Go could not be built in this environment.** `go.mod` requires Go 1.25.12;
   the machine has 1.24.7 and 1.25.1, and the sandbox's network policy blocks
   `proxy.golang.org` (toolchain and module downloads). The Go binary under
   test is the published nightly `nightly-20261007-f2bc8d1` (checksum verified
   against the release's `checksums.txt`), which is exactly `main`'s HEAD
   commit `f2bc8d1`. **`go test ./...` was not run**; since no Go file changed
   on this branch, the Go tests are unaffected, but this was not re-verified
   here. `just conformance` with no argument (which runs `go build`) is
   likewise untested here; `just conformance <binary>` was run.
3. **Two tiers.** The brief asked for the suite to drive `neo run --json`, and
   also listed scenarios (subagents, skills, session persistence/resume,
   approvals) that `neo run` cannot reach at this commit: it registers only six
   tools, creates no session and does not load skills. Those are covered by an
   opt-in interactive tier that types into the TUI through a pty and asserts
   only on provider requests and files on disk, never on screen contents.
   Phase 2's exit criterion uses the headless tier; the interactive tier
   becomes the oracle for Phase 3.
4. **Assertions avoid Go-stdlib wording.** Where neo wraps a decoder or flag
   error, tests assert neo's prefix/suffix, not Go's inner message (JSON/YAML
   syntax errors, `flag provided but not defined`). OS `strerror` text
   (`no such file or directory`, `not a directory`) is asserted exactly; Go
   formats these as `<op> <path>: <strerror>` and the port must do the same
   because the model reads them.
5. **Help text.** `neo help` is asserted line by line for the command, config
   and option lines but not for the first line (`neo — a Go coding agent`), so
   the port may describe itself truthfully.
6. **Version string.** Only the `neo version <token>` shape is asserted.
7. **Timing bounds.** Backoff tests use the documented 500 ms base with a
   lower bound (0.45 s) and a loose upper bound; the suite runs serially so
   they hold under load. Most retry tests use `Retry-After: 0` to stay fast.
8. **Suite language.** Python 3 standard library plus the `openssl` CLI, so it
   belongs to neither implementation.

## Behaviour the port must reproduce that is easy to miss

Found while writing the suite; each is pinned by a test.

- `neo run` flags follow Go's `flag` package: parsing stops at the first
  positional (`neo run hello --json` sends the prompt `hello --json` and prints
  plain text), `-json`/`--json`, `--timeout=30s`/`-timeout 30s`, `--` ends
  flags. clap's defaults differ; hand-roll this or configure clap to match.
- `--agent` is extracted from anywhere in argv before dispatch; last one wins;
  name is trimmed and lower-cased.
- JSON result: key order `ok, elapsed_ms, provider, model, tool_calls,
  tool_errors, final?, error?`; two-space indent; `<`, `>`, `&` escaped as
  `<`, `>`, `&` (Go's encoder default).
- `final` is the trimmed, newline-joined text of every assistant turn, not
  just the last one.
- Config: first file wins with no merging; an unknown provider is not a config
  error (it surfaces in the JSON result, exit 1) and defaults the model to
  `claude-opus-5`; unknown keys are ignored.
- Tool input JSON is re-serialised with sorted keys (Go maps); tool schemas
  serialise with sorted keys too. Use a sorted map (`serde_json` default
  `BTreeMap`-backed `Map`) and do not enable `preserve_order`.
- Tool results: errors are `error: <msg>\n<output>`; a signal-killed command
  reports `exit -1`; durations print Go-style (`1s`, `500ms`).
- `edit_file` refuses when the file's size/mtime changed since the last
  `read_file`/`write_file`/`edit_file` in the same run.
- Retry: 5 attempts; 429 and ≥500 (Google also 408); transport errors retried
  except timeouts and "permanent" decode errors; Anthropic also reads
  `retry_after` from the error body; `--timeout` expiry reports exactly
  `context deadline exceeded`.
- Anthropic: a stream without `message_stop` is an error (retried); one
  rolling `cache_control` on the last content block; compaction requests use a
  plain string `system` and no cache marks.
- Google: tool calls without ids are answered without ids; parts carrying
  `thought`/`thoughtSignature` (and function-call parts) are replayed verbatim
  including unknown fields.
- OpenAI: `reasoning` items with `encrypted_content` are replayed verbatim;
  `function_call_output.output` is sent even when empty.
- Tables (`sessions`, `doctor`, `agents`) use Go `tabwriter` layout: columns
  padded to the widest cell + 2 spaces, no trailing padding on the last column.
- Session/auth files are written atomically with mode 0600.

## Go bugs found

None confirmed. Observations that are not clearly bugs and were kept as-is:

- A command killed by a signal is reported to the model as `exit -1`.
- `write_file` to a path whose parent is a regular file reports
  `stat <path>: not a directory` rather than a create-directory error.
- A mid-stream Anthropic `error` event is retried like a transport error, with
  backoff but without honouring any retry hint.

## Rust dependencies

None yet. Planned, to be justified here as each is added: `tokio`, `reqwest`
(rustls, native roots), `serde`, `serde_json`, `serde_yaml` (or maintained
fork), `clap` (or a hand-rolled parser if Go-`flag` parity is simpler without
it), `thiserror`; Phase 3: `ratatui`, `crossterm`.

## Known gaps

- Rust port not started.
- `go test ./...` not run in this environment (see judgement call 2).
- `neo login` (device-code flow) has no conformance coverage: it needs a
  scripted `auth.openai.com`; the fake already terminates that host but no
  scenario exists. Token refresh on expiry is likewise untested.
- Images, steering, `/model` switching and queueing are TUI features with no
  interactive-tier scenario yet.
- macOS: the suite relies on `SSL_CERT_FILE`, which Go ignores on macOS.
