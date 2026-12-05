# neo-tools: port notes

Port of `internal/tools` (tool.go, execution.go, bash.go, process_unix.go,
fs.go, search.go) to the crate `neo-tools`. `#![forbid(unsafe_code)]`, workspace
lints, no `unwrap`/`expect`/`panic!` outside tests.

## Public API as built

```rust
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub const MAX_BASH_OUTPUT_BYTES: usize = MAX_OUTPUT_BYTES;      // extra, mirrors Go
pub const MAX_READ_BYTES: usize = MAX_OUTPUT_BYTES;             // extra, mirrors Go
pub const DEFAULT_BASH_TIMEOUT: Duration;                       // 2 min
pub const MAX_BASH_TIMEOUT: Duration;                           // 10 min
pub const SEARCH_BINARY: &str = "rg";

#[derive(Debug, Clone, Default, PartialEq, Eq, thiserror::Error)]   // Display = message
pub struct ToolError { pub message: String, pub output: String }
impl ToolError {
    pub fn new(message: impl Into<String>) -> Self;                               // output ""
    pub fn with_output(message: impl Into<String>, output: impl Into<String>) -> Self;
}
impl From<neo_base::CtxError> for ToolError;   // "context canceled" / "context deadline exceeded"

#[derive(Clone, Debug, Default)]
pub struct CallMetadata { pub tool_use_id: String, pub group_id: String, pub group_size: usize, pub group_pos: usize }

#[derive(Clone)]
pub struct ToolCtx { pub ctx: neo_base::Ctx, pub call: CallMetadata, pub conversation_generation: u64 }
impl ToolCtx { pub fn new(ctx: neo_base::Ctx) -> Self; }   // empty metadata, generation 0

pub trait Tool: Send + Sync {
    fn name(&self) -> String;
    fn spec(&self) -> neo_llm::ToolSpec;
    fn parallel_safe(&self, _input: &neo_llm::Input) -> bool { false }
    fn run<'a>(&'a self, tcx: &'a ToolCtx, input: neo_llm::Input)
        -> neo_base::BoxFuture<'a, Result<String, ToolError>>;
}

#[derive(Clone, Default)]
pub struct Registry { .. }
impl Registry {
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self;          // later duplicate names win
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>>;
    pub fn parallel_safe(&self, name: &str, input: &neo_llm::Input) -> bool;   // unknown => false
    pub fn specs(&self) -> Vec<neo_llm::ToolSpec>;          // sorted by name
    pub fn names(&self) -> Vec<String>;                     // sorted
    pub fn filter(&self, names: &[String]) -> Registry;     // empty filter = same set
}

#[derive(Clone, Debug, Default)] pub struct Bash { pub timeout: Duration, pub cwd: PathBuf }
#[derive(Clone, Debug, Default)] pub struct Grep { pub root: PathBuf }
#[derive(Clone, Debug, Default)] pub struct Glob { pub root: PathBuf }
#[derive(Clone, Debug, Default)] pub struct ReadFile { .. }    // Default = no staleness tracking
#[derive(Clone, Debug, Default)] pub struct WriteFile { .. }
#[derive(Clone, Debug, Default)] pub struct EditFile { .. }
pub fn new_file_tools() -> Vec<Arc<dyn Tool>>;   // [read_file, write_file, edit_file], one shared tracker

pub fn go_duration(d: Duration) -> String;
pub fn must_string(input: &neo_llm::Input, key: &str) -> Result<String, ToolError>;
pub fn opt_string(input: &neo_llm::Input, key: &str) -> String;
pub fn opt_int(input: &neo_llm::Input, key: &str) -> i64;
```

Deviations from the requested interface: none in names or shapes. Additions:
`ToolError::{new, with_output}`, `From<CtxError>`, `ToolCtx::new`,
`Registry: Clone + Default`, the `ReadFile`/`WriteFile`/`EditFile` types
(Go exports them; their `Default` is Go's zero value with a nil state), and
the two `MAX_*` aliases. An empty `Bash::cwd` / `Grep::root` / `Glob::root`
means "the process's working directory", as an empty string does in Go.

Go passes `CallMetadata` and the conversation generation through
`context.WithValue`; here they are fields of `ToolCtx`, so
`WithCallMetadata`/`CallMetadataFrom`/`WithConversationGeneration`/
`ConversationGenerationFrom` have no counterpart.

## Dependencies

- `neo-base`, `neo-llm`, `tokio`, `serde_json`, `thiserror`: workspace deps.
- `nix = { version = "0.31", default-features = false, features = ["signal", "fs"] }`
  (new). `unsafe` is forbidden and std exposes neither syscall bash needs:
  `killpg(pgid, SIGKILL)` to stop the command's whole process group, and
  `pipe2(O_CLOEXEC)` to create the single pipe shared by the child's stdout and
  stderr. (`std::io::pipe` would do the second but needs Rust 1.87; the
  workspace declares 1.82.) `fs` is needed only for `OFlag`. Transitively:
  `libc`, `bitflags`, `cfg-if`, and `cfg_aliases` at build time.
- dev: `tempfile = "3"` (same as `neo-base`).

## Tests

Go has 56 unit tests in `internal/tools` (tool_test 3, bash_test 21, fs_test
19, search_test 13) and 1 benchmark. All 56 are ported; the Rust crate has 92
tests. Each ported test carries a `// Go: TestName` comment. Merged:
`TestGrep_FindsMatchesWithLineNumbers` + `TestGrep_HonoursGitignore`, and
`TestReadSearchToolsAreParallelSafe` + `TestSearchToolsAreParallelSafe`.

Skipped: `performance_test.go` (`BenchmarkRegistrySpecs`), as instructed; a
plain test checks that the registry lists six sorted specs instead.

Differences in the ported tests:
- Where Go asserts `strings.Contains`, the Rust tests assert the exact strings
  that `conformance/test_tools.py` asserts.
- `errors.Is(err, context.Canceled)` becomes an assertion on
  `ToolError::message` (`"context canceled"`, or the wrapped bash text).
- `TestBash_TimeoutForRejectsUnusableValues`: the `math.NaN()` float case
  cannot be expressed as JSON; the `"NaN"` string case covers that branch. The
  Go `int`/`int64` cases collapse into "JSON integer".
- Tests needing `rg` or `setsid` fail if it is missing (Go skips).
- Process-death checks also accept a zombie (`/proc/<pid>/stat` state `Z`),
  because a container without a reaping init keeps killed orphans as zombies.

The other 36 tests cover conformance-asserted strings (tool definitions,
validation, truncation markers), Go formatting helpers, and behaviour observed
by probing the prebuilt Go binary through the conformance harness (below).

## Behaviour verified against the Go binary

Probed with a throwaway harness script; each has a unit test:
- `timeout` formatting: `-1000000` -> `got -1e+06`; `1e-10` and `"1e-10"` ->
  `too small ..., got 1e-10 seconds`; `[1,"a",null]` -> `got [1 a <nil>]`;
  `{"b":1,"a":true}` -> `got map[a:true b:1]`; `"0x10"` -> `got "0x10"`;
  `" 7 "`, `"1_0"`, `"+3"`, `".5"`, `"5."`, `"inf"`, `"infinity"` accepted;
  `"nan"`, `"-Inf"`, `"-5"`, `"0"` -> `positive number` error with the string
  printed bare; `1e-7` runs with a 100ns timeout.
- A background job that keeps the output pipe open (`sleep 3 & echo bg`) holds
  the call until the timeout and returns `exceeded timeout` with `bg\n`.
- Invalid UTF-8 output becomes one U+FFFD per invalid byte.
- `read_file`: negative or string `offset`/`limit` mean "unset"; `path: ""` ->
  `open : no such file or directory`.
- `grep`: string `max_matches` means the default; `context_lines: 2.9` is 2;
  CRLF lines lose the `\r`.
- `write_file` onto a directory: `replace d/: rename d/.tmp-N d/: file exists`.

## Judgement calls

- **Combined output.** One `pipe2(O_CLOEXEC)` pipe is given to the child as
  both stdout and stderr, and a blocking task reads it into the bounded
  buffer. Like Go's `cmd.Wait`, the call finishes when bash has exited *and*
  the pipe reaches EOF.
- **Abandoned calls.** If the `run` future is dropped while the command runs,
  a guard SIGKILLs the process group (Go has no equivalent situation). `rg` is
  spawned with `kill_on_drop`.
- **Strings are UTF-8.** Go tool results are byte strings that the JSON
  encoder later sanitises. Here the conversion happens in the tool, replacing
  each invalid byte with U+FFFD exactly as Go's encoder would. Limits
  (`read_file`'s 65536, bash head/tail) are applied to the raw bytes first, as
  in Go, so a result containing invalid bytes can be slightly longer in UTF-8
  than the limit.
- **`edit_file` works on bytes**, so a non-UTF-8 file can still be edited and
  its other bytes are preserved, as in Go.
- **File tools run on the blocking pool.** `read_file` checks the context
  before opening and between chunks (as Go does) and is also raced against the
  context, so an open that blocks (a FIFO) returns promptly. `write_file` and
  `edit_file` do not consult the context, exactly like Go: they are short and
  never leave a partial file.
- **`filepath.Abs`** for the staleness key is reimplemented lexically
  (`cwd` + Go's `Clean`), so `f.txt` and `./f.txt` share a record.
- **`%q`** is implemented without Unicode tables: control characters,
  non-ASCII spaces and common format characters are escaped like Go; other
  runes Go considers unprintable (unassigned code points etc.) are emitted
  literally.

## Known differences from Go

1. **grep/glob line longer than 65536 bytes (deliberate).** Go's scanner stops
   with `ErrTooLong`, stops reading, and then waits for an `rg` that is blocked
   writing to the full pipe: the call hangs until the caller's deadline
   (confirmed against the Go binary: `neo run --timeout 5s` ends with
   `context deadline exceeded`). Here ripgrep is killed and the call fails with
   `rg: an output line exceeds 65536 bytes; narrow the pattern or path`, with
   the lines collected so far as the error output. This text does not exist in
   Go. If strict parity is wanted, the change is confined to the
   `line_too_long` branch in `search.rs`.
2. Hexadecimal float strings for `timeout` (`"0x1p4"`), which Go's
   `ParseFloat` accepts, are rejected with the `must be a number of seconds`
   error.
3. Start failures: bash reports
   `start bash command: fork/exec /bin/bash: <strerror>` for both a missing
   shell and a missing `cwd`, like Go. grep/glob with a missing `root` report
   `chdir <root>: <strerror>`; Go reports `fork/exec <path-to-rg>: <strerror>`
   (not reachable through `neo run`, which resolves the root first).
4. `opt_int` saturates for out-of-range floats; Go's conversion is
   implementation-defined there.
5. grep/glob keep at most 64 KiB of ripgrep's stderr for the `rg: ...`
   message; Go keeps all of it (the agent caps results at 64 KiB anyway).
6. On cancellation grep/glob return as soon as the context ends and reap `rg`
   in the background; Go waits for the killed process first. Result text is
   the same (`context canceled` / `context deadline exceeded`).

## Suspected Go bugs (behaviour kept unless noted)

- The grep hang on an over-long line (difference 1 above; **not** kept).
- bash waits for pipe EOF with no bound after killing the process group: a
  descendant that left the group (`setsid`, a daemon) and holds the pipe keeps
  the call blocked past both the timeout and the agent's deadline until it
  exits. Kept (the Go tests `TestBash_AgentDeadlineReportsTimeBeforeTheKill`
  and `TestBash_CommandTimeoutIsNotBlamedOnTheAgentDeadline` depend on the
  slow reap).
- The same mechanism makes `cmd & ` with inherited stdout run into the timeout
  and report an error even though bash exited 0. Kept.
- `optInt`'s comment says numeric strings are accepted; the code returns 0 for
  them, so `"limit": "5"` is silently ignored. Kept.
- A signal-killed command reports `exit -1`. Kept (pinned by conformance).
- The process group is signalled by pid after the shell has been reaped; if
  every member has gone the pid could in principle have been reused by an
  unrelated group. Kept; same exposure as Go.

## Observations about frozen crates (not changed)

- `neo_base::atomicfile::Error::Replace` renders a failed rename as
  `replace <path>: rename <tmp>: <err>`; Go's `os.LinkError` prints both paths
  (`rename <tmp> <path>: <err>`). `neo-tools` re-renders this variant itself,
  so `write_file`/`edit_file` match Go; other users of `atomicfile` do not.
- `Ctx::err()` checks a context's own deadline before its parent's state, so
  when a parent is cancelled at the same instant the child's deadline passes
  the child reports `DeadlineExceeded`. No practical effect seen.
