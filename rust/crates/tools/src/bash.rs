//! The `bash` tool. Port of `bash.go` and `process_unix.go`.

use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use neo_base::atomicfile::strerror;
use neo_base::{BoxFuture, CtxError};
use neo_llm::{Input, ToolSpec};
use nix::fcntl::OFlag;
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use serde_json::{json, Value};

use crate::gofmt::{go_duration, go_lossy, go_parse_float, go_quote, go_value, round_to_millis};
use crate::{must_string, schema, Tool, ToolCtx, ToolError, MAX_OUTPUT_BYTES};

/// Bounds command output in memory while leaving enough of both ends to
/// diagnose failures. Keeping it at [`MAX_OUTPUT_BYTES`] means bash does its
/// own head+tail truncation rather than being cut to a prefix later, which
/// would drop the error a failing command prints last.
pub const MAX_BASH_OUTPUT_BYTES: usize = MAX_OUTPUT_BYTES;

/// Bounds a command when neither the host nor the model asks for something
/// else.
pub const DEFAULT_BASH_TIMEOUT: Duration = Duration::from_secs(2 * 60);

/// The ceiling on a model-requested timeout. Requests above it are clamped
/// rather than rejected, so an over-eager number still runs the command
/// instead of wasting a turn.
pub const MAX_BASH_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Runs a shell command via `/bin/bash -c`.
#[derive(Clone, Debug, Default)]
pub struct Bash {
    /// The limit for a call that does not request one; zero means
    /// [`DEFAULT_BASH_TIMEOUT`].
    pub timeout: Duration,
    /// Working directory; empty means the process's own.
    pub cwd: PathBuf,
}

impl Bash {
    fn default_timeout(&self) -> Duration {
        if self.timeout.is_zero() {
            DEFAULT_BASH_TIMEOUT
        } else {
            self.timeout
        }
    }

    /// The largest limit a call may ask for. A host that configures a longer
    /// default than the ceiling keeps it: clamping to [`MAX_BASH_TIMEOUT`]
    /// there would mean asking for more time yields less than saying nothing.
    fn max_timeout(&self) -> Duration {
        MAX_BASH_TIMEOUT.max(self.default_timeout())
    }

    /// Resolve the model-supplied timeout. An unusable value is an error
    /// rather than a silent fallback to the default: a command that needs ten
    /// minutes would otherwise be killed at two and the model would never
    /// learn why.
    fn timeout_for(&self, input: &Input) -> Result<Duration, ToolError> {
        let value = match input.get("timeout") {
            None | Some(Value::Null) => return Ok(self.default_timeout()),
            Some(value) => value,
        };
        let seconds = match value {
            Value::Number(n) => n.as_f64(),
            // A number too large for a float is still a number: it saturates
            // and is clamped below.
            Value::String(s) => Some(go_parse_float(s.trim()).ok_or_else(|| {
                ToolError::new(format!(
                    "input timeout must be a number of seconds, got {}",
                    go_quote(s)
                ))
            })?),
            _ => None,
        };
        let Some(seconds) = seconds else {
            return Err(ToolError::new(format!(
                "input timeout must be a number of seconds, got {}",
                go_value(value)
            )));
        };
        if seconds.is_nan() || seconds <= 0.0 {
            return Err(ToolError::new(format!(
                "input timeout must be a positive number of seconds, got {}",
                go_value(value)
            )));
        }
        // Clamp in the float domain: a huge value (or infinity) does not fit
        // a duration.
        let ceiling = self.max_timeout();
        if seconds >= ceiling.as_secs_f64() {
            return Ok(ceiling);
        }
        // A positive number can still round to nothing: Go's Duration counts
        // whole nanoseconds, so 1e-10 seconds truncates to zero and the
        // deadline would expire before the command starts.
        let nanos = (seconds * 1e9) as u64;
        if nanos == 0 {
            return Err(ToolError::new(format!(
                "input timeout is too small to run a command, got {} seconds",
                go_value(value)
            )));
        }
        Ok(Duration::from_nanos(nanos))
    }

    async fn execute(&self, tcx: &ToolCtx, input: Input) -> Result<String, ToolError> {
        let command = must_string(&input, "command")?;
        let timeout = self.timeout_for(&input)?;
        let parent = &tcx.ctx;
        let ctx = parent.with_timeout(timeout);

        let start = Instant::now();
        // One pipe for both streams, so stdout and stderr interleave in the
        // order the command wrote them.
        let start_error =
            |err: &std::io::Error| ToolError::new(format!("start bash command: {}", strerror(err)));
        let (reader, writer) =
            nix::unistd::pipe2(OFlag::O_CLOEXEC).map_err(|errno| start_error(&errno.into()))?;
        let writer_for_stderr = writer.try_clone().map_err(|err| start_error(&err))?;

        let mut cmd = tokio::process::Command::new("/bin/bash");
        cmd.arg("-c")
            .arg(&command)
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer))
            .stderr(Stdio::from(writer_for_stderr))
            // Its own process group, so the whole tree can be stopped.
            .process_group(0);
        if !self.cwd.as_os_str().is_empty() {
            cmd.current_dir(&self.cwd);
        }
        let spawned = cmd.spawn();
        // The command owns the parent's copies of the write end; they must
        // close or the reader below never sees end-of-file.
        drop(cmd);
        let mut child = spawned.map_err(|err| {
            ToolError::new(format!(
                "start bash command: fork/exec /bin/bash: {}",
                strerror(&err)
            ))
        })?;
        let mut group = ProcessGroup::of(&child);

        let capture = tokio::task::spawn_blocking(move || read_bounded(reader));
        // Like Go's `cmd.Wait`: the command is finished when it has exited
        // and every holder of its output pipe has closed it.
        let finished = async {
            let status = child.wait().await;
            let output = capture.await;
            (status, output)
        };
        tokio::pin!(finished);

        let ((status, output), stopped) = tokio::select! {
            biased;
            done = &mut finished => (done, None),
            ctx_err = ctx.done() => {
                // Record which deadline fired and how long the command had
                // run now, not after the wait below: a process that is slow
                // to reap can outlive the agent's budget, and then a command
                // that outran its own timeout would be blamed on a deadline
                // that had not yet expired when it was killed.
                let parent_err = parent.err();
                let elapsed = start.elapsed();
                group.kill();
                (finished.await, Some((ctx_err, parent_err, elapsed)))
            }
        };
        group.disarm();

        let out = match output {
            Ok(buffer) => go_lossy(&buffer.render()),
            Err(err) => return Err(ToolError::new(format!("read bash output: {err}"))),
        };
        if let Some((ctx_err, parent_err, elapsed)) = stopped {
            let message = match (ctx_err, parent_err) {
                // The command's own deadline is not the only one: the agent's
                // run budget can expire first. Blaming the requested timeout
                // then tells the model a fast command was slow.
                (CtxError::DeadlineExceeded, Some(CtxError::DeadlineExceeded)) => format!(
                    "bash command stopped after {} by the agent's deadline, before its {} timeout: {ctx_err}",
                    go_duration(round_to_millis(elapsed)),
                    go_duration(timeout),
                ),
                (CtxError::DeadlineExceeded, _) => format!(
                    "bash command exceeded timeout {}: {ctx_err}",
                    go_duration(timeout)
                ),
                (CtxError::Canceled, _) => format!("bash command cancelled: {ctx_err}"),
            };
            return Err(ToolError::with_output(message, out));
        }
        match status {
            Ok(status) if status.success() => Ok(out),
            // A command killed by a signal has no exit code; Go reports -1.
            Ok(status) => Err(ToolError::with_output(
                format!("exit {}", status.code().unwrap_or(-1)),
                out,
            )),
            Err(err) => Err(ToolError::with_output(
                format!("wait: {}", strerror(&err)),
                out,
            )),
        }
    }
}

impl Tool for Bash {
    fn name(&self) -> String {
        "bash".to_string()
    }

    fn spec(&self) -> ToolSpec {
        let default_seconds = self.default_timeout().as_secs();
        let max_seconds = self.max_timeout().as_secs();
        ToolSpec {
            name: "bash".to_string(),
            description: "Run a shell command via /bin/bash -c. Returns bounded combined stdout+stderr, retaining the start and end when truncated. Use for git, tests, builds, file inspection beyond Read.".to_string(),
            input_schema: schema(json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command to execute"},
                    "timeout": {
                        "type": "integer",
                        "description": format!("Optional wall-clock limit in seconds (default {default_seconds}, maximum {max_seconds}). Raise it for a slow build or a full test suite."),
                        "minimum": 1,
                        "maximum": max_seconds,
                    },
                },
                "required": ["command"],
            })),
        }
    }

    fn run<'a>(
        &'a self,
        tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(self.execute(tcx, input))
    }
}

/// The command's process group. Dropping it while armed kills the group, so
/// a caller that abandons the future does not leave the command running.
struct ProcessGroup {
    pgid: Option<Pid>,
}

impl ProcessGroup {
    fn of(child: &tokio::process::Child) -> Self {
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(Pid::from_raw);
        ProcessGroup { pgid }
    }

    /// SIGKILL every process in the group. The group outlives the shell while
    /// any member is alive, so this also reaches background jobs after bash
    /// itself has exited.
    fn kill(&self) {
        if let Some(pgid) = self.pgid {
            let _ = killpg(pgid, Signal::SIGKILL);
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

fn read_bounded(reader: OwnedFd) -> BoundedOutput {
    let mut pipe = std::fs::File::from(reader);
    let mut buffer = BoundedOutput::new(MAX_BASH_OUTPUT_BYTES);
    let mut chunk = vec![0u8; 32 * 1024];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buffer.write(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    buffer
}

/// Keeps the first `head_cap` bytes and the most recent bytes of a stream,
/// counting what was dropped in between.
struct BoundedOutput {
    limit: usize,
    head_cap: usize,
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
}

impl BoundedOutput {
    fn new(limit: usize) -> Self {
        BoundedOutput {
            limit,
            head_cap: limit / 2,
            head: Vec::new(),
            tail: Vec::new(),
            total: 0,
        }
    }

    fn write(&mut self, mut p: &[u8]) {
        self.total += p.len();
        let remaining = self.head_cap.saturating_sub(self.head.len());
        if remaining > 0 {
            let keep = remaining.min(p.len());
            self.head.extend_from_slice(&p[..keep]);
            p = &p[keep..];
        }
        if p.is_empty() {
            return;
        }
        // Reserve space for the truncation marker so the rendered output
        // always stays below the advertised limit.
        let tail_cap = self.limit.saturating_sub(self.head_cap + 256);
        if p.len() >= tail_cap {
            self.tail.clear();
            self.tail.extend_from_slice(&p[p.len() - tail_cap..]);
        } else {
            self.tail.extend_from_slice(p);
            if self.tail.len() > tail_cap {
                let excess = self.tail.len() - tail_cap;
                self.tail.drain(..excess);
            }
        }
    }

    fn render(&self) -> Vec<u8> {
        let kept = self.head.len() + self.tail.len();
        let mut out = Vec::with_capacity(kept + 128);
        out.extend_from_slice(&self.head);
        if self.total > kept {
            let marker = format!(
                "\n\n[bash output truncated: omitted {} bytes; showing first {} and last {} bytes]\n\n",
                self.total - kept,
                self.head.len(),
                self.tail.len()
            );
            out.extend_from_slice(marker.as_bytes());
        }
        out.extend_from_slice(&self.tail);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{input, tcx};
    use neo_base::Ctx;
    use std::path::Path;

    async fn run(bash: &Bash, tcx: &ToolCtx, args: Value) -> Result<String, ToolError> {
        bash.run(tcx, input(args)).await
    }

    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
    }

    fn read_pid(path: &Path) -> i32 {
        std::fs::read_to_string(path)
            .expect("read pid file")
            .trim()
            .parse()
            .expect("parse pid")
    }

    /// Gone, or a zombie nobody has reaped yet (no init in some containers).
    fn process_is_dead(pid: i32) -> bool {
        if nix::sys::signal::kill(Pid::from_raw(pid), None) == Err(nix::errno::Errno::ESRCH) {
            return true;
        }
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(") ")
                    .map(|(_, rest)| rest.starts_with('Z'))
            })
            .unwrap_or(false)
    }

    async fn wait_for_process_exit(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if process_is_dead(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("process {pid} is still running");
    }

    fn have_setsid() -> bool {
        std::process::Command::new("setsid")
            .arg("true")
            .status()
            .is_ok_and(|s| s.success())
    }

    // Go: TestBash_SuccessReturnsOutput
    #[tokio::test]
    async fn success_returns_output() {
        let out = run(&Bash::default(), &tcx(), json!({"command": "echo hello"}))
            .await
            .unwrap();
        assert_eq!(out, "hello\n");
    }

    // Go: TestBash_NonZeroExitReturnsError (+ conformance test_non_zero_exit)
    #[tokio::test]
    async fn non_zero_exit_returns_error_with_output() {
        let err = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "echo nope; exit 7"}),
        )
        .await
        .unwrap_err();
        assert_eq!(err, ToolError::with_output("exit 7", "nope\n"));
        let err = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "definitely-not-a-command-xyz"}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "exit 127");
    }

    // Conformance: test_killed_by_signal
    #[tokio::test]
    async fn killed_by_signal_reports_exit_minus_one() {
        let err = run(&Bash::default(), &tcx(), json!({"command": "kill -9 $$"}))
            .await
            .unwrap_err();
        assert_eq!(err, ToolError::with_output("exit -1", ""));
    }

    // Go: TestBash_StderrIsCaptured (+ conformance test_combined_output)
    #[tokio::test]
    async fn stderr_is_captured_in_write_order() {
        let out = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "echo err 1>&2"}),
        )
        .await
        .unwrap();
        assert_eq!(out, "err\n");
        let out = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "echo out; echo err >&2; echo again"}),
        )
        .await
        .unwrap();
        assert_eq!(out, "out\nerr\nagain\n");
    }

    // Conformance: test_stdin_is_empty, test_environment_is_inherited,
    // test_runs_in_the_working_directory_with_bash
    #[tokio::test]
    async fn stdin_is_empty_environment_is_inherited_and_cwd_is_used() {
        let out = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "cat; echo eof"}),
        )
        .await
        .unwrap();
        assert_eq!(out, "eof\n");
        let out = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "echo \"$PATH\""}),
        )
        .await
        .unwrap();
        assert_eq!(out.trim_end(), std::env::var("PATH").unwrap());

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let bash = Bash {
            timeout: Duration::ZERO,
            cwd: cwd.clone(),
        };
        let out = run(
            &bash,
            &tcx(),
            json!({"command": "pwd; echo ${BASH_VERSION:+is-bash}"}),
        )
        .await
        .unwrap();
        assert_eq!(out, format!("{}\nis-bash\n", cwd.display()));
    }

    #[tokio::test]
    async fn start_failure_is_reported() {
        let bash = Bash {
            timeout: Duration::ZERO,
            cwd: PathBuf::from("/definitely/not/a/dir"),
        };
        let err = run(&bash, &tcx(), json!({"command": "echo hi"}))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "start bash command: fork/exec /bin/bash: no such file or directory"
        );
    }

    // Go: TestBash_LargeOutputRetainsHeadAndTail
    #[tokio::test]
    async fn large_output_retains_head_and_tail() {
        let out = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "printf HEAD; yes x | head -c 400000; printf TAIL"}),
        )
        .await
        .unwrap();
        assert!(
            out.len() <= MAX_BASH_OUTPUT_BYTES,
            "output length = {}",
            out.len()
        );
        assert!(out.starts_with("HEAD"));
        assert!(out.contains("[bash output truncated:"));
        assert!(out.ends_with("TAIL"));
    }

    // Conformance: test_large_output_keeps_head_and_tail
    #[tokio::test]
    async fn large_output_marker_matches_go_exactly() {
        let out = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "for i in $(seq 1 20000); do echo line-$i; done"}),
        )
        .await
        .unwrap();
        let total: usize = (1..=20000).map(|i| format!("line-{i}\n").len()).sum();
        let (head, tail) = (32768, 65536 - 32768 - 256);
        let marker = format!(
            "\n\n[bash output truncated: omitted {} bytes; showing first {head} and last {tail} bytes]\n\n",
            total - head - tail
        );
        assert!(out.contains(&marker), "marker missing");
        assert_eq!(out.len(), head + marker.len() + tail);
        assert!(out.starts_with("line-1\nline-2\n"));
        assert!(out.ends_with("line-19999\nline-20000\n"));
    }

    // Go: TestBash_FailedLargeOutputRetainsErrorTail
    #[tokio::test]
    async fn failed_large_output_retains_error_tail() {
        let err = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "yes x | head -c 400000; printf 'fatal: useful error' >&2; exit 9"}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "exit 9");
        assert!(err.output.ends_with("fatal: useful error"));
    }

    #[test]
    fn bounded_output_is_exact_below_the_limit_and_chunk_independent() {
        let mut small = BoundedOutput::new(1024);
        small.write(b"hello ");
        small.write(b"world");
        assert_eq!(small.render(), b"hello world");

        let data: Vec<u8> = (0..5000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let mut whole = BoundedOutput::new(1024);
        whole.write(&data);
        let mut pieces = BoundedOutput::new(1024);
        for chunk in data.chunks(7) {
            pieces.write(chunk);
        }
        assert_eq!(whole.render(), pieces.render());
        let rendered = String::from_utf8(whole.render()).unwrap();
        assert!(rendered.len() <= 1024);
        let marker = "\n\n[bash output truncated: omitted 4232 bytes; showing first 512 and last 256 bytes]\n\n";
        assert_eq!(rendered.len(), 512 + marker.len() + 256);
        assert!(rendered.contains(marker));
        assert!(rendered.as_bytes().starts_with(&data[..512]));
        assert!(rendered.as_bytes().ends_with(&data[5000 - 256..]));

        // Exactly at the kept capacity nothing is omitted.
        let mut full = BoundedOutput::new(1024);
        full.write(&data[..768]);
        assert_eq!(full.render(), &data[..768]);
    }

    #[tokio::test]
    async fn invalid_utf8_output_is_replaced_per_byte() {
        let out = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "printf 'a\\xffb\\xc3'"}),
        )
        .await
        .unwrap();
        assert_eq!(out, "a\u{fffd}b\u{fffd}");
    }

    // Go: TestBash_TimeoutFires
    #[tokio::test]
    async fn timeout_fires() {
        let bash = Bash {
            timeout: Duration::from_millis(100),
            cwd: PathBuf::new(),
        };
        let started = Instant::now();
        let err = run(&bash, &tcx(), json!({"command": "sleep 2"}))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "bash command exceeded timeout 100ms: context deadline exceeded"
        );
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    // Go: TestBash_TimeoutStopsChildProcesses
    #[tokio::test]
    async fn timeout_stops_child_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let bash = Bash {
            timeout: Duration::from_millis(100),
            cwd: PathBuf::new(),
        };
        let command = format!("sleep 10 & echo $! > {}; wait", shell_quote(&pid_file));
        let err = run(&bash, &tcx(), json!({"command": command}))
            .await
            .unwrap_err();
        assert!(err.message.contains("exceeded timeout"), "{}", err.message);
        wait_for_process_exit(read_pid(&pid_file)).await;
    }

    // Go: TestBash_CancelStopsChildProcesses
    #[tokio::test]
    async fn cancel_stops_child_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let ctx = Ctx::background().with_cancel();
        let canceller = tokio::spawn({
            let (ctx, pid_file) = (ctx.clone(), pid_file.clone());
            async move {
                // The shell's redirect creates the file before echo writes to
                // it, so wait for content, not existence.
                for _ in 0..200 {
                    if std::fs::metadata(&pid_file).is_ok_and(|m| m.len() > 0) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                ctx.cancel();
            }
        });
        let bash = Bash {
            timeout: Duration::from_secs(5),
            cwd: PathBuf::new(),
        };
        let command = format!("sleep 10 & echo $! > {}; wait", shell_quote(&pid_file));
        let err = run(&bash, &ToolCtx::new(ctx), json!({"command": command}))
            .await
            .unwrap_err();
        canceller.await.unwrap();
        assert_eq!(err.message, "bash command cancelled: context canceled");
        wait_for_process_exit(read_pid(&pid_file)).await;
    }

    // Not in Go: a caller that drops the future must not leak the command.
    #[tokio::test]
    async fn dropping_the_call_kills_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let command = format!("sleep 10 & echo $! > {}; wait", shell_quote(&pid_file));
        let bash = Bash::default();
        let tcx = tcx();
        let call = run(&bash, &tcx, json!({"command": command}));
        let wait_for_pid = async {
            while !std::fs::metadata(&pid_file).is_ok_and(|m| m.len() > 0) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            _ = call => panic!("command finished unexpectedly"),
            _ = wait_for_pid => {}
        }
        wait_for_process_exit(read_pid(&pid_file)).await;
    }

    // Go: TestBash_MissingCommand (+ conformance test_input_validation)
    #[tokio::test]
    async fn missing_or_non_string_command() {
        let err = run(&Bash::default(), &tcx(), json!({})).await.unwrap_err();
        assert_eq!(err.message, "missing required input: command");
        let err = run(&Bash::default(), &tcx(), json!({"command": ["ls"]}))
            .await
            .unwrap_err();
        assert_eq!(err.message, "input command must be a string");
    }

    // Go: TestBash_RequestedTimeoutOverridesDefault
    #[tokio::test]
    async fn requested_timeout_overrides_default() {
        let bash = Bash {
            timeout: Duration::from_millis(50),
            cwd: PathBuf::new(),
        };
        let out = run(
            &bash,
            &tcx(),
            json!({"command": "sleep 0.4; echo done", "timeout": 30}),
        )
        .await
        .unwrap();
        assert_eq!(out, "done\n");
    }

    // Go: TestBash_RequestedTimeoutFires (+ conformance test_timeout_argument,
    // test_timeout_argument_forms)
    #[tokio::test]
    async fn requested_timeout_fires() {
        let err = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "echo started; sleep 5; echo finished", "timeout": 1}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            ToolError::with_output(
                "bash command exceeded timeout 1s: context deadline exceeded",
                "started\n"
            )
        );
        let err = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "sleep 5", "timeout": 0.5}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.message,
            "bash command exceeded timeout 500ms: context deadline exceeded"
        );
    }

    // Observed from the Go binary: a background job that keeps the output
    // pipe open holds the call until the timeout, then is killed.
    #[tokio::test]
    async fn background_job_holding_the_pipe_runs_into_the_timeout() {
        let err = run(
            &Bash::default(),
            &tcx(),
            json!({"command": "sleep 5 & echo bg", "timeout": 0.3}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            ToolError::with_output(
                "bash command exceeded timeout 300ms: context deadline exceeded",
                "bg\n"
            )
        );
    }

    // Go: TestBash_TimeoutForResolution
    #[test]
    fn timeout_for_resolution() {
        let bash = Bash {
            timeout: Duration::from_secs(30),
            cwd: PathBuf::new(),
        };
        let cases: Vec<(&str, Value, Duration)> = vec![
            (
                "absent uses configured default",
                json!({}),
                Duration::from_secs(30),
            ),
            (
                "null uses configured default",
                json!({"timeout": null}),
                Duration::from_secs(30),
            ),
            (
                "json float",
                json!({"timeout": 90.0}),
                Duration::from_secs(90),
            ),
            (
                "json integer",
                json!({"timeout": 90}),
                Duration::from_secs(90),
            ),
            (
                "fractional",
                json!({"timeout": 1.5}),
                Duration::from_millis(1500),
            ),
            (
                "numeric string",
                json!({"timeout": "90"}),
                Duration::from_secs(90),
            ),
            (
                "padded numeric string",
                json!({"timeout": " 7 "}),
                Duration::from_secs(7),
            ),
            (
                "underscored string",
                json!({"timeout": "1_0"}),
                Duration::from_secs(10),
            ),
            (
                "tiny but representable",
                json!({"timeout": 1e-7}),
                Duration::from_nanos(100),
            ),
            (
                "above ceiling clamps",
                json!({"timeout": 4000}),
                MAX_BASH_TIMEOUT,
            ),
            (
                "overflowing value clamps",
                json!({"timeout": 1e12}),
                MAX_BASH_TIMEOUT,
            ),
            (
                "huge integer clamps",
                json!({"timeout": u64::MAX}),
                MAX_BASH_TIMEOUT,
            ),
            (
                "infinity clamps",
                json!({"timeout": "Inf"}),
                MAX_BASH_TIMEOUT,
            ),
            (
                "out of range string clamps",
                json!({"timeout": "1e400"}),
                MAX_BASH_TIMEOUT,
            ),
        ];
        for (name, args, want) in cases {
            assert_eq!(bash.timeout_for(&input(args)), Ok(want), "{name}");
        }
    }

    // Go: TestBash_TimeoutForRejectsUnusableValues (+ conformance
    // test_invalid_timeout; messages observed from the Go binary). Go's NaN
    // float case cannot be expressed in JSON and is covered by the string.
    #[test]
    fn timeout_for_rejects_unusable_values() {
        let cases: Vec<(Value, &str)> = vec![
            (
                json!("soon"),
                "input timeout must be a number of seconds, got \"soon\"",
            ),
            (
                json!("5m"),
                "input timeout must be a number of seconds, got \"5m\"",
            ),
            (
                json!(""),
                "input timeout must be a number of seconds, got \"\"",
            ),
            (
                json!("0x10"),
                "input timeout must be a number of seconds, got \"0x10\"",
            ),
            (
                json!(true),
                "input timeout must be a number of seconds, got true",
            ),
            (
                json!([1, "a", null]),
                "input timeout must be a number of seconds, got [1 a <nil>]",
            ),
            (
                json!({"b": 1, "a": true}),
                "input timeout must be a number of seconds, got map[a:true b:1]",
            ),
            (
                json!(0),
                "input timeout must be a positive number of seconds, got 0",
            ),
            (
                json!(0.0),
                "input timeout must be a positive number of seconds, got 0",
            ),
            (
                json!(-2),
                "input timeout must be a positive number of seconds, got -2",
            ),
            (
                json!(-5.0),
                "input timeout must be a positive number of seconds, got -5",
            ),
            (
                json!(-1000000),
                "input timeout must be a positive number of seconds, got -1e+06",
            ),
            (
                json!("-5"),
                "input timeout must be a positive number of seconds, got -5",
            ),
            (
                json!("0"),
                "input timeout must be a positive number of seconds, got 0",
            ),
            (
                json!("1e-400"),
                "input timeout must be a positive number of seconds, got 1e-400",
            ),
            (
                json!("NaN"),
                "input timeout must be a positive number of seconds, got NaN",
            ),
            (
                json!("-Inf"),
                "input timeout must be a positive number of seconds, got -Inf",
            ),
            (
                json!(1e-10),
                "input timeout is too small to run a command, got 1e-10 seconds",
            ),
            (
                json!("1e-10"),
                "input timeout is too small to run a command, got 1e-10 seconds",
            ),
        ];
        for (value, want) in cases {
            let err = Bash::default()
                .timeout_for(&input(json!({"timeout": value})))
                .unwrap_err();
            assert_eq!(err.message, want);
        }
    }

    // Go: TestBash_ZeroTimeoutUsesPackageDefault
    #[test]
    fn zero_timeout_uses_package_default() {
        assert_eq!(
            Bash::default().timeout_for(&Input::new()),
            Ok(DEFAULT_BASH_TIMEOUT)
        );
        assert_eq!(DEFAULT_BASH_TIMEOUT, Duration::from_secs(120));
        assert_eq!(MAX_BASH_TIMEOUT, Duration::from_secs(600));
    }

    // Go: TestBash_TimeoutForKeepsAHostDefaultAboveTheCeiling
    #[test]
    fn timeout_for_keeps_a_host_default_above_the_ceiling() {
        let bash = Bash {
            timeout: Duration::from_secs(15 * 60),
            cwd: PathBuf::new(),
        };
        assert_eq!(
            bash.timeout_for(&input(json!({"timeout": 900}))),
            Ok(Duration::from_secs(15 * 60))
        );
    }

    // Go: TestBash_UnusableTimeoutFailsBeforeRunning
    #[tokio::test]
    async fn unusable_timeout_fails_before_running() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let command = format!("touch {}", shell_quote(&marker));
        let err = run(
            &Bash::default(),
            &tcx(),
            json!({"command": command, "timeout": "soon"}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.message,
            "input timeout must be a number of seconds, got \"soon\""
        );
        assert!(!marker.exists(), "command ran despite an unusable timeout");
    }

    // Go: TestBash_OuterDeadlineIsNotBlamedOnTheRequestedTimeout
    #[tokio::test]
    async fn outer_deadline_is_not_blamed_on_the_requested_timeout() {
        let tcx = ToolCtx::new(Ctx::background().with_timeout(Duration::from_millis(100)));
        let err = run(
            &Bash::default(),
            &tcx,
            json!({"command": "sleep 5", "timeout": 600}),
        )
        .await
        .unwrap_err();
        let m = &err.message;
        assert!(m.starts_with("bash command stopped after 1"), "{m}");
        assert!(
            m.ends_with(
                "ms by the agent's deadline, before its 10m0s timeout: context deadline exceeded"
            ),
            "{m}"
        );
    }

    fn reported_millis(message: &str) -> u64 {
        let rest = message
            .split_once("stopped after ")
            .expect("no elapsed time")
            .1;
        let text = rest.split_once(" by").expect("no elapsed time").0;
        let digits = text
            .strip_suffix("ms")
            .unwrap_or_else(|| panic!("unexpected duration {text:?}"));
        digits
            .parse()
            .unwrap_or_else(|_| panic!("unexpected duration {text:?}"))
    }

    // Go: TestBash_AgentDeadlineReportsTimeBeforeTheKill
    #[tokio::test]
    async fn agent_deadline_reports_time_before_the_kill() {
        assert!(
            have_setsid(),
            "setsid is needed to detach a child from the process group"
        );
        let tcx = ToolCtx::new(Ctx::background().with_timeout(Duration::from_millis(100)));
        let started = Instant::now();
        let err = run(
            &Bash::default(),
            &tcx,
            json!({"command": "setsid sleep 1 & sleep 5"}),
        )
        .await
        .unwrap_err();
        // The escaped child holds the pipe, so the call itself outlasts the
        // deadline; the reported time must not.
        assert!(started.elapsed() >= Duration::from_millis(900));
        let ran = reported_millis(&err.message);
        assert!(
            ran < 500,
            "reported {ran}ms, but the command was killed at 100ms: {}",
            err.message
        );
    }

    // Go: TestBash_CommandTimeoutIsNotBlamedOnTheAgentDeadline
    #[tokio::test]
    async fn command_timeout_is_not_blamed_on_the_agent_deadline() {
        assert!(
            have_setsid(),
            "setsid is needed to detach a child from the process group"
        );
        let tcx = ToolCtx::new(Ctx::background().with_timeout(Duration::from_millis(250)));
        let bash = Bash {
            timeout: Duration::from_millis(100),
            cwd: PathBuf::new(),
        };
        let err = run(&bash, &tcx, json!({"command": "setsid sleep 1 & sleep 5"}))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "bash command exceeded timeout 100ms: context deadline exceeded"
        );
    }

    // Go: TestBash_SpecAdvertisesTimeout
    #[test]
    fn spec_advertises_timeout() {
        let spec = Bash {
            timeout: Duration::from_secs(120),
            cwd: PathBuf::new(),
        }
        .spec();
        let prop = &spec.input_schema["properties"]["timeout"];
        assert_eq!(prop["maximum"], json!(600));
        assert_eq!(prop["minimum"], json!(1));
        assert_eq!(
            prop["description"],
            json!("Optional wall-clock limit in seconds (default 120, maximum 600). Raise it for a slow build or a full test suite.")
        );
    }

    // Go: TestBash_SpecAdvertisesAHostDefaultAboveTheCeiling
    #[test]
    fn spec_advertises_a_host_default_above_the_ceiling() {
        let spec = Bash {
            timeout: Duration::from_secs(15 * 60),
            cwd: PathBuf::new(),
        }
        .spec();
        let prop = &spec.input_schema["properties"]["timeout"];
        assert_eq!(prop["maximum"], json!(900));
        assert_eq!(
            prop["description"],
            json!("Optional wall-clock limit in seconds (default 900, maximum 900). Raise it for a slow build or a full test suite.")
        );
    }
}
