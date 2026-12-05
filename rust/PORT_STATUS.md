# Rust port: status

Owner-approved experiment on the `rust-port` branch only. `MISSION.md` says
"Preserve one native Go binary"; the owner knows, and nothing here changes the
default branch, the Go code's behaviour, or `MISSION.md`.

A later run must be able to resume from this file alone. Read it top to bottom,
then start at **Next step**.

## Phase checklist

- [x] **Phase 1** — language-neutral conformance suite (`conformance/`)
- [x] **Phase 2** — Rust port of everything except the interactive TUI (`rust/`)
- [ ] **Phase 3** — interactive TUI (ratatui + crossterm)
- [ ] **Phase 4** — comparison report (`rust/COMPARISON.md`) and non-blocking CI job

## Next step

Start Phase 3: the interactive TUI in ratatui + crossterm.

1. Read `rust/crates/neo/PORT_NOTES.md` ("Phase 3 hooks") and `internal/tui/*.go` with its tests.
2. Replace the stub `tui::run(ctx, options)` in `rust/crates/neo/src/tui.rs` and set
   `tui::AVAILABLE = true`. `cli::chat::run_chat_session` already builds `tui::Options`
   (shared `Arc<Agent>`, skills, session-save closure, model switcher, workflow and
   subagent event receivers). Session creation must happen before the UI starts, as in Go
   (it is currently skipped while the UI is a stub; see judgement call 10).
3. Oracle: `conformance/run.sh rust/target/release/neo --interactive` (15 pty tests: session
   save/resume, skills, subagents, workflow tool, approvals: y/n + enter, esc denies). The
   UI must answer nothing special, but must accept typed text + Enter as a prompt and print
   the literal text `approve?` while an approval is pending.
4. Port the TUI unit tests that translate; add state-machine tests for the update logic.
5. Then Phase 4: `rust/COMPARISON.md` (numbers listed in the brief; reuse
   `scripts/performance.sh` where it applies). The Go binary cannot be built in the cloud
   sandbox (judgement call 2); use the nightly at the branch base commit or CI artefacts.
   The CI jobs for both binaries already exist in `.github/workflows/ci.yml`; add
   `--interactive` to the Rust job once Phase 3 is green.

## Phase 2: what exists

Cargo workspace in `rust/` (stable toolchain, `unsafe_code = forbid`, clippy denies
`unwrap`/`expect`/`panic` outside tests). 31k lines including tests. Each crate has a
`PORT_NOTES.md` with its public API, ported-test table, differences and suspected Go bugs.

| Crate | Go packages | Unit tests |
| --- | --- | --- |
| `neo-base` | atomicfile, logx, plus `Ctx` (Go `context` equivalent) | 16 |
| `neo-llm` | llm root types, `Provider` trait, `HttpError` | 7 |
| `neo-providers` | llm/retry, anthropic, openai (+codex), chatcompletions, openrouter, google | 159 (92 Go tests ported) |
| `neo-tools` | tools | 92 (56 Go tests ported) |
| `neo-support` | workspace, config, session, profile, projectctx, skills, approval, auth | 145 (92 Go tests ported) |
| `neo` (bin) | agent, compact, subagent, workflow, cmd/neo | 179 (149 Go tests ported) |

Verified on the final commit: `cargo fmt --all --check`, `cargo clippy --workspace
--all-targets -- -D warnings`, `cargo test --workspace` (598 tests) all clean;
`conformance/run.sh rust/target/release/neo` 282/282, three consecutive runs.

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

Rust binary (release build): headless 282/282, 3 consecutive runs (~45 s each). Interactive
tier: not applicable until Phase 3 (the UI is a stub that exits 1).

CI on the PR (GitHub Actions, built from source): `Go checks` (`go test -race ./...`),
`golangci-lint` and `Conformance (Go binary)` (both tiers) all pass.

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
   commit `f2bc8d1`. `go test ./...` could not be run locally; it runs and passes in the PR's CI
   (`Go checks`), as does the suite against a from-source Go build. `just conformance` with no argument (which runs `go build`) is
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
9. **Parallel port.** Phase 2 was written as a workspace so independent crates could be
   ported and tested separately; `ContentBlock` is a flat struct mirroring Go (with a
   `kind()` enum for exhaustive matches) because it is the on-disk session format.
10. **Stubbed UI does not create sessions.** Go creates the session before the UI starts;
   the stub would leave an empty row per invocation, so creation waits for Phase 3.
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

None that the conformance suite pins as wrong. Suspected oddities, Go-compatible behaviour
kept unless stated (details in each crate's `PORT_NOTES.md`):

- A command killed by a signal is reported to the model as `exit -1`.
- An Anthropic stream cut mid-line is a permanent decode error (not retried); cut between
  events it is retried.
- `grep`/`glob` hang until the run deadline when `rg` emits a line of 64 KiB or more.
  **Rust deviates**: it stops `rg` and returns `rg: an output line exceeds 65536 bytes;
  narrow the pattern or path`. Not covered by the suite; revert in `neo-tools/src/search.rs`
  (`line_too_long`) for strict parity.
- `session.matchingExcerpt` indexes the original text with an offset from the lower-cased
  text and can panic; Rust clamps.
- `skills.DisplayName` upper-cases the first byte (corrupts non-ASCII names); Rust leaves
  such a character alone.
- bash waits unboundedly for pipe EOF after killing the process group.
- The subagent supervisor's event channel is never drained in chat mode.

## Rust dependencies

| Crate | Why |
| --- | --- |
| tokio | async runtime, process, signals, timers |
| reqwest (rustls, native roots) | HTTPS with streaming; honours `HTTPS_PROXY` and `SSL_CERT_FILE` |
| serde, serde_json (`raw_value`) | JSON; raw values replay provider data verbatim |
| serde_yaml_ng | config YAML (maintained fork of the archived serde_yaml) |
| thiserror | typed errors |
| chrono (`std`, `clock`) | RFC 3339 with offsets and local-zone display for `neo sessions` |
| nix (`signal`, `fs`) | `killpg` and `pipe2` without `unsafe` |
| regex, sha2 | log redaction and payload digests |
| libc | one constant (`O_NOFOLLOW`) |
| tempfile (dev) | tests |

`clap` was not used: `neo run` follows Go `flag` semantics and error texts, which is less
code hand-rolled than configured. 166 crates in the resolved tree for the binary.

## Known gaps

- No Rust TUI yet: `neo`, `neo chat` and `neo resume <id>` do all pre-UI work, then print
  `the interactive UI is not available in this build yet; use \`neo run\` for a headless prompt`
  and exit 1. Subagents, workflow tool, skills expansion and approvals are ported and
  unit-tested but only reachable from the UI.
- Request bodies are semantically equal to Go's, not byte-equal (Go escapes `<>&`);
  `User-Agent` is `neo/<version>`; decoder messages after neo's own prefixes are serde's.
- A session file with a role other than user/assistant/tool, or JSON `null` in a string
  field of a content block, loads in Go but not in Rust.
- `neo login` (device-code flow) and token refresh have unit tests against a local server
  but no conformance scenario.
- Images, steering, `/model` switching and queueing have no interactive-tier scenario.
- macOS: the suite relies on `SSL_CERT_FILE`, which Go ignores on macOS.
