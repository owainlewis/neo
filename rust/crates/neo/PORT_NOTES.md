# neo (binary crate): port notes

Port of `cmd/neo`, `internal/agent`, `internal/compact`, `internal/subagent` and
`internal/workflow`. Package `neo`: a library (`src/lib.rs`) plus the binary
`neo` (`src/main.rs`), which only starts tokio and calls `cli::execute`.
`#![forbid(unsafe_code)]`, workspace lints, no `unwrap`/`expect`/`panic!` outside
tests.

The interactive UI (`internal/tui`) is Phase 3 and is not here. `src/tui.rs`
holds the seam: see "What Phase 3 hooks into".

## Module map

| Rust | Go | What it is |
| --- | --- | --- |
| `agent/mod.rs` | `internal/agent/agent.go` | `Agent`: transcript, provider calls, tool scheduling, approvals, steering, stop reasons, usage |
| `agent/event.rs` | same | `Event`, `ToolCall`, `ToolCallRef`, `Error`, `TurnError` |
| `agent/tool_result.rs` | `tool_result.go` | 64 KiB backstop cap on tool output |
| `agent/image.rs` | `image.go` | image attachments (content sniffing, base64) |
| `agent/tests.rs` | `agent_test.go`, `parallel_test.go` | |
| `compact/mod.rs` | `compact.go` | `Compactor`, `NoCompaction`, `Compaction`, `safe_split_point` |
| `compact/summarize.rs` | `summarize.go` | `Summarizer`, `estimate_tokens`, trigger maths |
| `subagent/mod.rs` | `subagent.go` | `Budget`, `AgentEvent`, `Event`, `Node`, `RunOptions` |
| `subagent/runner.rs` | `runner.go` | `AgentRunner`, event translation |
| `subagent/supervisor.rs` | `supervisor.go` | `Supervisor`, `Runner`, `AgentResult`, the `agent` tool |
| `workflow.rs` | `internal/workflow` | checklist model and the `workflow` tool |
| `cli/mod.rs` | `cmd/neo/main.go` | `execute`, `run`, dispatch, signals, `agents`, version, usage |
| `cli/args.rs` | `main.go` | `--agent` extraction, Go-`flag` parsing for `run`, `time.ParseDuration` |
| `cli/headless.rs` | `main.go` | `neo run`, the JSON result |
| `cli/prompt.rs` | `main.go` | system prompt blocks, environment section, tool registry, `getwd` |
| `cli/provider.rs` | `provider.go` | provider construction, login/logout, resume backend rules, model choices |
| `cli/chat.rs` | `main.go`, `subagent.go` | chat/resume composition up to the UI, session save, worker backend |
| `cli/sessions.rs` | `sessions.go` | `sessions`, `sessions search` |
| `cli/doctor.rs` | `doctor.go` | `doctor` |
| `cli/tabwriter.rs` | `text/tabwriter` | the one layout neo uses |
| `cli/io.rs` | `stdio` struct | `Streams`, `Output`, `Stdin` |
| `tui.rs` | `internal/tui` (entry only) | `Options`, `ModelChoice`, `run` (stub) |
| `testutil.rs` | `internal/llm/llmtest` | scripted `FakeProvider` |

Embedded texts are `include_str!` files cut out of the Go sources by script, so
they are byte-identical: `cli/prompts/{chat_system,workflow_capability,subagent_capability}.txt`,
`compact/summary_system.txt`, `subagent/system_prompt.txt`,
`subagent/agent_tool_description.txt`. `cli/prompts/usage.txt` is Go's usage text
with one change: the first line is `neo — a coding agent` (Go: `neo — a Go coding
agent`), which the conformance suite deliberately does not pin.

## Public API as built

```rust
// neo::agent
pub struct Config { model, system, system_blocks, provider: Arc<dyn Provider>, tools: Registry,
                    compactor: Option<Arc<dyn Compactor>>, requires_approval: Option<RequiresApproval>,
                    approve: Option<Approver>, max_turns, max_parallel_tools, on_event: Option<EventHandler>,
                    messages, usage }                       // Config::new(provider, model)
pub struct Prompt { text, display_text, image_paths, conversation_generation }
impl Agent {
    pub fn new(cfg: Config) -> Agent;
    pub async fn send(&self, ctx: &Ctx, text: &str) -> Result<String, TurnError>;
    pub async fn send_prompt(&self, ctx: &Ctx, prompt: Prompt) -> Result<String, TurnError>;
    pub async fn run_tool(&self, ctx: &Ctx, generation: u64, name: &str, input: Input) -> (String, bool);
    pub fn steer(&self, text: &str) -> bool;
    pub fn transcript(&self) -> Vec<Message>;  pub fn usage(&self) -> Usage;  pub fn clear(&self);
    pub fn model(&self) -> String;  pub fn backend_names(&self) -> (String, String);
    pub fn set_model(&self, model: &str);
    pub fn set_backend(&self, provider, model: &str, compactor: Option<Arc<dyn Compactor>>) -> Result<(), BackendError>;
    pub fn set_event_handler(&self, Option<EventHandler>);  pub fn set_approver(&self, Option<Approver>);
    pub fn max_turns(&self) -> usize;
}
pub enum Event { AssistantText(String), AssistantCommentary(String), ParallelStart{group_id, calls},
                 ToolCall(ToolCall), ToolResult{call, text, is_error}, SteeringApplied(String),
                 Done, Error(Error), MaxTurnsReached{max_turns} }
pub enum Error { MaxTurns, UnexpectedStopReason{reason, provider}, ContextWindowExceeded, MaxOutputTokens,
                 MissingToolCall{provider}, Provider(Arc<neo_llm::Error>), Compaction(compact::Error),
                 Context(CtxError) }                        // .context(), .is_canceled()
pub struct TurnError { pub text: String, pub error: Error } // Display = error; text = partial final text
```

Every `Agent` method takes `&self`; an `Arc<Agent>` can be shared between the
task driving a turn and the UI (steering, backend switches, transcript reads).

## Dependencies

None added to the workspace; `rust/Cargo.toml` is unchanged. The crate uses
`neo-base`, `neo-llm`, `neo-providers`, `neo-tools`, `neo-support`, `tokio`,
`serde`, `serde_json`, `thiserror` (all `workspace = true`) and `tempfile` as a
dev-dependency.

Written by hand instead of adding a crate: argument parsing (see below),
Go-tabwriter layout (60 lines), base64 encoding (15 lines), image type sniffing,
`time.ParseDuration`, `exec.LookPath`. The local date for the system prompt
comes from `neo_support::Timestamp`, so `chrono` is not a direct dependency.

**`neo run` flag parsing is hand-rolled, not clap.** Go's `flag` rules (stop at
the first positional, `-x`/`--x` equivalent, `--` ends flags, value after `=` or
as the next argument, bool flags never consume the next argument) and its exact
error texts, which the usage-error tests see, are not clap's defaults. The
messages were checked against the Go binary: `flag provided but not defined:
-bogus`, `invalid value "soon" for flag -timeout: parse error`, `invalid boolean
value "maybe" for -json: parse error`, `flag needs an argument: -timeout`,
`bad flag syntax: ---x`, `flag: help requested`.

## Go tests ported

Every Go test has a Rust counterpart marked `// Go: TestName`.

| Go package | Go tests | Ported | Notes |
| --- | --- | --- | --- |
| `internal/agent` | 60 (52 + 3 image + 5 parallel) | 60 | |
| `internal/compact` | 12 | 12 | |
| `internal/subagent` | 18 | 18 | |
| `internal/workflow` | 3 | 3 | |
| `cmd/neo` | 56 | 56 | `BenchmarkChatSystem` skipped (benchmark) |

The crate has 179 tests; the extra ones pin exact strings (error texts, table
layout, flag errors, duration parsing) and behaviour added by the port (the
no-UI path).

Adapted, because the Rust types make the Go scenario unrepresentable or trivial:

- `TestToolCannotMutateTheTranscript`, `TestTranscriptCopyIsIsolated`,
  `TestEventArgsAreIsolated`: tools, `transcript()` callers and event handlers
  receive owned values, so sharing is impossible by construction. The tests
  still mutate what they are handed and assert the transcript is unchanged.
- `TestRunAgentPromptFailures` etc.: an invalid `mode` cannot reach the
  supervisor (`AgentMode` is an enum); the `agent` tool's parser is tested for
  the invalid-mode messages instead.
- `cmd/neo` tests that build a `config.Config{...}` literal use
  `Config::parse(yaml)`; tests that build provider adapters without credentials
  (`openai.NewCodex(nil)`, `&openai.Client{}`) use a named fake provider, since
  only the adapter name reaches the code under test.
- `TestChatCompactorUsesContextWindowOverride` and the runner's compactor test
  drop the type assertion: the functions return `Summarizer` directly.
- Go's `t.Chdir`/`t.Setenv` become a process-wide test lock (`testutil::ENV_LOCK`).

## Judgement calls

1. **A failed turn returns `Err(TurnError { text, error })`.** Go returns
   `(partial text, err)`; the partial text is still reported (`neo run` puts it
   in `final`).
2. **Compaction result is an enum** (`Compaction::Unchanged | Replaced`) taking
   `&[Message]`, instead of Go's `Result{Messages, Usage}`. Usage spent on a
   failed summary travels in `compact::Error::usage`, as Go returns it next to
   the error.
3. **Call metadata and the conversation generation are explicit.** Go threads
   them through `context.WithValue`; here they are fields of `neo_tools::ToolCtx`
   (set by the loop) and `Prompt::conversation_generation` (set by the caller).
   `Supervisor::run_agent_prompt` takes the `ToolCtx` it was called with.
4. **Parallel tool calls are tokio tasks** in a `JoinSet` (aborted if the turn's
   future is dropped), bounded by a semaphore of `max_parallel_tools`. Events are
   emitted only from the task driving the turn, so the handler is never called
   concurrently, as in Go. A panicking tool yields an error result for that call
   instead of taking the process down.
5. **Steering ends when the turn's future ends**, including when the caller
   drops it (a guard replaces Go's `defer endSteering`).
6. **Subagent event plumbing.** A child's events go through an unbounded channel
   to the supervisor (Go: a 64-slot channel and a blocking send inside the event
   callback; a Rust callback cannot block). The supervisor's merged stream is a
   bounded channel of 256 with `try_send`, as in Go: a slow or absent consumer
   loses events, never stalls agents.
7. **No UI yet.** `tui::AVAILABLE` is `false`. `chat`, no-args and `resume` do
   everything Go does up to and including the `--agent` profile check (session
   store, session lookup, cwd restore, config, saved-backend rules and their
   warnings, provider construction and credential checks), then print
   `the interactive UI is not available in this build yet; use `neo run` for a
   headless prompt` to stderr and exit 1. They stop *before* the steps that only
   make sense with a UI attached and have side effects: creating a session file
   (it would show up in `neo sessions` as an empty untitled row on every
   invocation) and fetching the OpenRouter model catalogue. The rest of
   `run_chat_session` is written and compiled; Phase 3 flips the constant.
8. **`Streams`** are cloneable handles (`Output`) rather than `io.Writer`s, so
   the login callback and, later, the UI can own them.
9. **`getwd`** reproduces Go's `os.Getwd` (`$PWD` when it names the current
   directory), so paths in the system prompt match Go when the cwd is reached
   through a symlink. After `resume` changes directory, `PWD` is updated too.
10. **Exit**: the runtime is shut down in the background after the command has
    reported its result, so a lingering blocking task cannot delay the exit
    (Go's `os.Exit` behaves the same way).

## Known differences from Go

- Interactive commands stop with the message above (item 7).
- `neo help`: first line (see Module map). `neo version`: `neo version dev`
  unless `NEO_VERSION` is set at build time.
- `warning: NEO_LOG: <reason>`: the reason is the OS error text only
  (`not a directory`); Go also names the failing call and path.
- Image attachments (TUI only): the four accepted types are sniffed exactly as
  Go does; for rejected files the reported type covers BMP, PDF, text and
  `application/octet-stream`, not the whole `http.DetectContentType` table.
  A read failure is reported as `open <path>: ...` in all cases.
- `UnexpectedStopReason` quotes the provider's stop reason with a small `%q`
  (quotes, backslash, common control characters).
- `exec.LookPath` equivalence in `doctor`: relative `PATH` entries are ignored
  (Go finds the file and then refuses it with an error; same check result).
- Closed stdin (`neo run <&-`): identical result (`missing prompt`); reached
  because Rust reopens fd 0 on `/dev/null`, where Go fails the `Stat`.
- A write to a closed stdout is ignored; Go's runtime dies of SIGPIPE.
- Library-originated text after neo's own prefixes (YAML/JSON decoder messages)
  differs, as already noted for the other crates.

## Suspected Go bugs and oddities (behaviour kept)

- `takeAgentFlag` also removes `--agent` after `--`, so
  `neo run -- --agent x` treats it as the flag, not prompt text.
- `runChatSession` discards the supervisor's event channel
  (`at, _, agentRunner = chatAgentTool(...)`), so the 256-slot buffer fills and
  later events are dropped unread. Here the receiver is handed to the UI in
  `tui::Options::subagent_events`; Phase 3 can use or drop it.
- `Supervisor` never removes finished nodes from its map (bounded by
  `MaxAgents`, 20 per session).

No conformance test was found to be wrong.

## Edits to other crates

None. `crates/{base,llm,providers,tools,support}` and `rust/Cargo.toml` are
untouched.

## What Phase 3 (ratatui UI) hooks into

- Replace `tui::run(ctx, options)` and set `tui::AVAILABLE = true`. Nothing else
  in `cli/` has to change: `cli::chat::run_chat_session` already builds
  `tui::Options` exactly where Go calls `tui.Run`.
- `tui::Options` carries what Go passes through `tui.With*`: the shared
  `Arc<Agent>`, model, version, cwd, skills, `after_send` (session save),
  provider id + `model_choices` + `switch_model`, `workflow_events`
  (`mpsc::Receiver<workflow::Event>`), `subagent_events`, `verbose`, `streams`.
- From the agent: `set_event_handler`, `set_approver` (the approver receives the
  call's `ToolCtx` and an `ApprovalRequest`), `send_prompt` with
  `Prompt { display_text, image_paths, conversation_generation }`, `steer`,
  `run_tool` (for `!command`), `clear`, `set_model`, `transcript`, `usage`.
  `Error::is_canceled()` and `Error::MaxTurns` replace Go's `errors.Is` checks.
- Session persistence: `cli::chat::save_chat_session`; skills come from
  `neo_support::skills` (`expand`, `find`).
- The interactive conformance tier (`conformance/run.sh <bin> --interactive`)
  is the oracle; it creates sessions, so the session-creation step after the
  `AVAILABLE` gate becomes live then.
