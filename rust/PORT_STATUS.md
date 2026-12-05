# Rust port status (ALTERNATE branch: read this first)

> **This is not the canonical branch.** Two runs of the scheduled Rust-port task
> started at the same time on 2026-12-05. The other run pushed to `rust-port`
> first, opened draft PR #381 and went on to Phase 2. This run found the branch
> taken when it tried to push its own Phase 1, did not force-push or merge, and
> parked its work here as `rust-port-alt-conformance` so nothing was lost.
>
> **Resume from `rust-port` and its `rust/PORT_STATUS.md`, not from this file.**
> Nothing on this branch needs to be continued. It is safe to delete.
>
> What is here that `rust-port` did not have when this was written (13:30 UTC):
> a second, independently written conformance suite, 436 tests against 297
> (413 headless + 23 interactive, all passing against the Go nightly built from
> `f2bc8d1`, three runs in a row, about 42s). Both suites use the same
> technique (an HTTPS-intercepting fake provider), so tests can be carried
> across. Coverage worth folding into the canonical suite if it is missing
> there:
>
> - `conformance/golden/`: exact tool specs and one full request body per provider
> - `tests/test_subscription.py`: token refresh against a fake `auth.openai.com`, account id taken from the JWT, credentials rewritten at 0600, `neo logout` keeping other entries
> - `tests/test_logging.py`: `NEO_LOG` JSON lines, redaction, hashed versus verbose payloads
> - `tests/test_providers.py`: replay of OpenAI reasoning items and Gemini thought-signature parts, Gemini calls without ids, zero-argument tool calls replayed as `{}`
> - `tests/test_retry.py`: backoff lower and upper bounds, Retry-After versus Anthropic body hint precedence, excerpting of non-JSON error bodies
> - `neoconf/runner.py`: four tests at a time with timing tests run alone
>
> The rest of this file is this run's own status as it stood, kept for the
> judgement calls and the "Go bugs found" list.

An owner-approved experiment on the `rust-port` branch: port Neo to Rust and
judge both implementations with one language-neutral conformance suite.
`MISSION.md` ("Preserve one native Go binary") is unchanged and still governs
the default branch. Nothing here touches the Go code's behaviour.

A later run must be able to resume from this file alone. Keep it current.

## Where things stand

| Phase | State |
| --- | --- |
| 1. Conformance suite | **Done.** 436/436 against the Go binary, 3 runs in a row |
| 2. Rust port, everything but the TUI | Not started |
| 3. Interactive TUI (ratatui + crossterm) | Not started |
| 4. Comparison report and CI | CI job for the Go binary added early; report not started |

**Next step:** start Phase 2 at "Phase 2 plan" below, component 1.

## How to run things

```sh
# Reference Go binary (see "Environment limits" for why it is a download here)
conformance/run.sh /path/to/go/neo --tier all
# Rust binary, once it exists
cd rust && cargo build --release && cd .. && conformance/run.sh rust/target/release/neo
```

## Phase 1: conformance suite (done)

Lives in `conformance/`; read `conformance/README.md` first.

- [x] Harness: sandbox (temp HOME + workspace), runner with pass-rate line and `--json` summary, `run.sh`, `just conformance`
- [x] Fake provider speaking Anthropic (SSE), OpenAI Responses, ChatGPT/Codex (SSE), OpenRouter (Chat Completions), Gemini
- [x] Script steps: text, tool calls, parallel tool calls, malformed bodies, mid-stream disconnects, dropped connections, 429/5xx, delays
- [x] Request recording with a provider-neutral view and raw-body access
- [x] Golden files: tool specs, one full request body per provider
- [x] Headless tier: 413 tests
- [x] Interactive tier (pty): 23 tests
- [x] Non-blocking CI job running both tiers against the Go binary built from the branch
- [x] 100% against Go, three consecutive runs (436/436 each, about 42s)

### Coverage map

| Area | Test file | Notes |
| --- | --- | --- |
| Commands, flags, exit codes, JSON and plain output, stdin, `--timeout` | `tests/test_cli.py` | |
| Provider selection, credentials, wire formats, stop reasons, replay of opaque items | `tests/test_providers.py` | Most run once per provider |
| read_file, write_file, edit_file, bash, grep, glob, unknown tools | `tests/test_tools.py` | Includes every failure case in the brief |
| Retry, backoff timing, Retry-After, error messages and hints | `tests/test_retry.py` | Once per provider |
| Config discovery and validation | `tests/test_config.py` | |
| AGENTS.md, agent profiles, skills in headless | `tests/test_context.py` | |
| Compaction trigger and transcript shape | `tests/test_compaction.py` | Once per provider |
| `neo sessions`, `neo sessions search`, `neo doctor` | `tests/test_sessions.py` | Reads fixture session files |
| ChatGPT/Codex subscription auth, token refresh, logout | `tests/test_subscription.py` | |
| `NEO_LOG` debug logging and redaction | `tests/test_logging.py` | |
| Session persistence, resume, skills, subagents, approvals, workflow tool | `tests_interactive/test_chat.py` | Through a pty |

### How the brief's scenario list maps to what Neo actually does

The brief listed scenarios to cover "in headless operation". Reading
`cmd/neo/main.go` showed that several of them do not exist in `neo run`. Each
is covered at the place it does exist, and the absence is itself asserted.

| Brief asked for | What the Go binary does | Where it is tested |
| --- | --- | --- |
| Permission modes (trusted, approval, read-only) in headless | Removed from the product. `--permission` and the `permissions:` config key are hard errors. `tool_approvals` is interactive only; `neo run` runs listed tools without asking | `test_cli` (flag error), `test_config` (key error, approvals do not gate headless), `tests_interactive` (approve, deny, esc, prefix matching) |
| Skills loading into the system prompt | Headless deliberately advertises no skills; the chat does | `test_context` (absent in headless), `tests_interactive` (catalog, `/name`, `$name`, feature flag) |
| Subagent delegation | `neo run` has no `agent` tool; the chat does | `test_tools` (unknown tool in headless), `tests_interactive` (inspect, work, failure, pinned backend) |
| Session persistence and resume | `neo run` writes no session; the chat does | `test_sessions` (reading), `tests_interactive` (writing, resume, cwd restore, usage accumulation) |

## Judgement calls

1. **Interception instead of a base-URL override.** The brief allowed adding a
   base-URL override to the Go code if none existed. None exists, but none is
   needed: the Go client uses `http.DefaultTransport`, which honours
   `HTTPS_PROXY` and `SSL_CERT_FILE`. The fake provider is an intercepting
   proxy with a throwaway CA. Result: **zero changes to Go code**, and the suite
   also runs against already-released binaries. Cost: the Rust port must honour
   `HTTPS_PROXY` and `SSL_CERT_FILE` too (reqwest does by default; rustls must
   be configured to load native roots so `SSL_CERT_FILE` applies).
2. **Python for the suite.** Standard library only, so the suite depends on
   neither implementation language. `openssl` generates the certificates.
3. **Two tiers.** Phase 2 is gated on the headless tier. The interactive tier
   needs the TUI, so it gates Phase 3. Both pass against Go today.
4. **Library-authored messages are matched by prefix** (YAML, JSON, flag
   parser, ripgrep). Neo-authored messages are matched exactly.
5. **Not asserted:** screen rendering; JSON byte escaping in `--json` output
   (Go writes `<` as `<`); the `neo help` tagline after `neo — a ` (it
   says "a Go coding agent").
6. **Timing tests have lower and upper bounds** on retry gaps, with slack for a
   loaded machine, and always run alone.
7. **Golden files compare parsed JSON**, not bytes: key order inside request
   bodies is not part of the contract.
8. **CI job added in Phase 1** rather than Phase 4, because it is the only
   place the suite runs against a Go binary built from this branch (see below).
9. **`docs/developer/index.md` gained one link** to the suite's README, per
   AGENTS.md ("keep those docs current"). No other docs changed.

## Environment limits in the scheduled-run sandbox

These affect what a run can verify locally. Check them again at the start of
each run; they may have been lifted.

- **Go cannot build here.** `go.mod` needs Go 1.25.12; the sandbox has 1.24.7
  and 1.25.1, and `proxy.golang.org` (toolchain and modules) is blocked by the
  network policy. `charm.land` is blocked too, so `GOPROXY=direct` does not help.
- **Reference binary used instead:** the official nightly release asset
  `neo_linux_amd64_nightly-20261007-f2bc8d1.tar.gz`, downloaded with `gh api`
  and verified against the release's `checksums.txt`
  (sha256 `9b2cec6b…e78182`). It was built from `f2bc8d1`, which is the commit
  this branch forks from, so it is the same code as a local build would be.
  To fetch it again:
  `gh api -H 'Accept: application/octet-stream' repos/owainlewis/neo/releases/assets/617338469 > neo.tar.gz`
- **`go test ./...` was not run locally.** No Go file is changed on this
  branch, and the pull request's CI runs `go test -race ./...`. Check the PR's
  checks rather than assuming.
- `just` is not installed in the sandbox; the `conformance` recipe was written
  but only `conformance/run.sh` was exercised.
- crates.io is reachable, and `cargo`/`rustc` 1.97.0 are installed.

## Go bugs found

Behaviour that looks wrong in the Go binary. The port must stay compatible;
none of these is pinned by a conformance test.

1. **`glob` can list ignored files and `.git` contents.** The tool passes
   `--glob '!.git/'` and then `--glob <pattern>`. In ripgrep a later glob wins,
   and a whitelist glob that matches a directory name overrides `.gitignore`.
   So `glob` with pattern `**` returns `.git/objects/...` and files under
   ignored directories, although the tool description says it honours
   `.gitignore`. Patterns that match only file names (`**/*.go`) behave.
2. **Retry of a non-idempotent tool loop is safe, but stream errors retry
   silently.** An Anthropic `error` SSE event or a stream that ends early is
   retried up to four times with backoff and no visible sign in headless
   output; a persistent failure takes 7.5 to 11 seconds to surface. Possibly
   intended; noted because `MISSION.md` asks for visible failures.
3. **`neo run` reports the adapter name, not the configured provider, on
   success.** With `openai_auth: subscription` the JSON result says
   `"provider": "openai-codex"` on success and `"provider": "openai"` on a
   credentials failure.
4. **The agent-level 64KiB tool-result cap is unreachable** from the built-in
   tools (each bounds itself first), so `capToolResultContent` cannot be
   exercised black-box.

## Phase 2 plan (not started)

Cargo project in `rust/`, binary named `neo`. Mirror the Go packages as
modules of one crate (a workspace adds build time for no isolation benefit at
this size; revisit if compile times hurt). Port unit tests alongside each
module. After each component run `conformance/run.sh rust/target/debug/neo`.

Order, chosen so the conformance pass rate climbs as early as possible:

1. [ ] `cli` skeleton: `version`, `help`, unknown command, `run` argument parsing (Go `flag` semantics: flags stop at the first positional; `-json` and `--json` both work) -> `test_cli.Dispatch`
2. [ ] `config` (serde_yaml, embedded default via `include_str!`), `workspace`, `atomicfile`, `logging`
3. [ ] `llm` core types, `retry`, then adapters: `anthropic` (SSE), `openai` (Responses + Codex), `chatcompletions` + `openrouter`, `google`
4. [ ] `tools`: read_file, write_file, edit_file, bash (process groups, head+tail bounding), grep, glob
5. [ ] `agent` loop (stop reasons, parallel-safe groups, tool-result cap), `compact`
6. [ ] `projectctx`, `profile`, `skills`, headless `run` wiring -> most of the headless tier
7. [ ] `session`, `sessions` commands, `doctor`, `auth` (store, token source, refresh, login, logout)
8. [ ] `approval`, `subagent`, `workflow` (libraries and unit tests; reachable only from the TUI)
9. [ ] Headless tier 100%, three runs; `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` clean

Things the suite showed the port must get exactly right:

- Go error strings that reach the model or the user: `open x: no such file or directory`, `read x: is a directory`, `stat a/b: not a directory`, `exit 3`, `context deadline exceeded`, duration formatting (`500ms`, `1s`, `1.5s`).
- `text/tabwriter` output for `sessions`, `doctor`, `agents` (pad to widest cell + 2; last column unpadded).
- JSON result: struct field order, 2-space indent, `final` and `error` omitted when empty.
- Tool specs sent sorted by name; schemas must equal `conformance/golden/tool_specs.json`.
- Anthropic: system as blocks, `cache_control` on the first system block and on the last message block.
- OpenAI/OpenRouter/Gemini join system blocks with `\n\n`; Anthropic sends them separately.
- Retry: 4 retries, 500ms base doubling, +0 to 50% jitter, 30s cap, Retry-After header (seconds or HTTP date), Anthropic `retry_after` body field, Gemini also retries 408, timeouts are not retried, malformed bodies are permanent.
- `HTTPS_PROXY` and `SSL_CERT_FILE` must be honoured (the suite depends on it).

### Dependencies (to justify as they are added)

None yet. Expected: tokio, reqwest (rustls), serde, serde_json, serde_yaml (or
a maintained fork), clap or a hand-rolled parser for Go `flag` compatibility,
thiserror, and for Phase 3 ratatui + crossterm.
