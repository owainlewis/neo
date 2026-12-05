//! The search tools: `grep` and `glob`. Port of `search.go`.
//!
//! Both shell out to ripgrep rather than walking the tree themselves: rg
//! respects `.gitignore`, skips binaries, and is far faster than anything
//! worth hand-rolling here. They stay distinct from `bash` because they are
//! parallel-safe and give inspect-mode subagents read-only search without a
//! shell.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use neo_base::atomicfile::{strerror, GoIoError};
use neo_base::BoxFuture;
use neo_llm::{Input, ToolSpec};
use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::gofmt::go_lossy;
use crate::{must_string, opt_int, opt_string, schema, Tool, ToolCtx, ToolError, MAX_OUTPUT_BYTES};

/// The ripgrep binary. Public so `neo doctor` can report whether search works.
pub const SEARCH_BINARY: &str = "rg";

const DEFAULT_SEARCH_MAX: usize = 200;

/// Names the missing dependency without prescribing a workaround: an inspect
/// subagent has no shell, and telling it to use one would only waste a turn.
fn no_ripgrep() -> ToolError {
    ToolError::new(format!(
        "grep and glob require ripgrep ({SEARCH_BINARY}), which is not installed on this machine"
    ))
}

/// Arguments shared by both tools.
fn base_args() -> Vec<String> {
    [
        "--color",
        "never",
        // Apply .gitignore even outside a git checkout, so discovery does not
        // change behaviour based on whether the directory happens to be a repo.
        "--no-require-git",
        // Dotfiles are ordinary project files. --no-require-git disables
        // ripgrep's own .git handling, so exclude it explicitly.
        "--hidden",
        "--glob",
        "!.git/",
    ]
    .map(String::from)
    .to_vec()
}

/// Searches file contents with a regular expression.
#[derive(Clone, Debug, Default)]
pub struct Grep {
    /// Directory ripgrep runs in; empty means the process's own.
    pub root: PathBuf,
}

impl Tool for Grep {
    fn name(&self) -> String {
        "grep".to_string()
    }

    fn parallel_safe(&self, _input: &Input) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".to_string(),
            description: "Search the workspace with a regular expression, honouring .gitignore. Returns matching lines as path:line:text.".to_string(),
            input_schema: schema(json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression to search for"},
                    "path": {"type": "string", "description": "File or directory to search (optional, defaults to the workspace root)"},
                    "context_lines": {"type": "integer", "description": "Lines of context before and after each match (optional)"},
                    "max_matches": {"type": "integer", "description": "Maximum output lines to return; context lines count toward it (optional, default 200)"},
                },
                "required": ["pattern"],
            })),
        }
    }

    fn run<'a>(
        &'a self,
        tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let pattern = must_string(&input, "pattern")?;
            let mut args = base_args();
            args.extend(["--line-number", "--no-heading"].map(String::from));
            let context = opt_int(&input, "context_lines");
            if context > 0 {
                args.extend(["--context".to_string(), context.to_string()]);
            }
            args.extend(["--regexp".to_string(), pattern]);
            let path = opt_string(&input, "path");
            if !path.is_empty() {
                args.push(path);
            }
            let max = opt_int(&input, "max_matches");
            run_search(tcx, &self.root, args, max, "matching lines").await
        })
    }
}

/// Lists files matching a glob pattern.
#[derive(Clone, Debug, Default)]
pub struct Glob {
    /// Directory ripgrep runs in; empty means the process's own.
    pub root: PathBuf,
}

impl Tool for Glob {
    fn name(&self) -> String {
        "glob".to_string()
    }

    fn parallel_safe(&self, _input: &Input) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".to_string(),
            description: "List workspace files matching a glob pattern, honouring .gitignore. Supports ** for recursive matches. Returns one path per line.".to_string(),
            input_schema: schema(json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob pattern such as **/*.go"},
                    "path": {"type": "string", "description": "Directory to search from (optional, defaults to the workspace root)"},
                    "max_matches": {"type": "integer", "description": "Maximum paths to return (optional, default 200)"},
                },
                "required": ["pattern"],
            })),
        }
    }

    fn run<'a>(
        &'a self,
        tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let pattern = must_string(&input, "pattern")?;
            let mut args = base_args();
            args.extend(["--files".to_string(), "--glob".to_string(), pattern]);
            let path = opt_string(&input, "path");
            if !path.is_empty() {
                args.push(path);
            }
            let max = opt_int(&input, "max_matches");
            run_search(tcx, &self.root, args, max, "paths").await
        })
    }
}

/// Run ripgrep and return at most `max_matches` lines. Output is read
/// incrementally and the process is stopped once the limit is reached: a
/// broad pattern over a large workspace can produce far more than will ever
/// be returned, and buffering all of it first would let a model-chosen
/// pattern decide how much memory neo uses.
async fn run_search(
    tcx: &ToolCtx,
    root: &Path,
    args: Vec<String>,
    max_matches: i64,
    unit: &str,
) -> Result<String, ToolError> {
    let max = usize::try_from(max_matches)
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_SEARCH_MAX);
    if let Some(err) = tcx.ctx.err() {
        return Err(err.into());
    }
    // Dropping the future (which happens when the context ends first) drops
    // the child, and `kill_on_drop` stops ripgrep.
    match tcx
        .ctx
        .run(search(SEARCH_BINARY, root, args, max, unit))
        .await
    {
        Ok(result) => result,
        Err(ctx_err) => Err(ctx_err.into()),
    }
}

async fn search(
    binary: &str,
    root: &Path,
    args: Vec<String>,
    max: usize,
    unit: &str,
) -> Result<String, ToolError> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(&args)
        // With a pipe on stdin and no path argument ripgrep would search
        // stdin instead of the directory.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let has_root = !root.as_os_str().is_empty();
    if has_root {
        cmd.current_dir(root);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // A missing working directory fails the same way as a missing
            // binary; tell them apart so the message names the real problem.
            if has_root {
                if let Err(dir_err) = std::fs::metadata(root) {
                    return Err(ToolError::new(
                        GoIoError::new("chdir", root, dir_err).to_string(),
                    ));
                }
            }
            return Err(no_ripgrep());
        }
        Err(err) => {
            return Err(ToolError::new(format!(
                "fork/exec {SEARCH_BINARY}: {}",
                strerror(&err)
            )))
        }
    };
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(ToolError::new(format!(
            "{SEARCH_BINARY}: output pipes are unavailable"
        )));
    };
    // Drain stderr concurrently so a chatty failure cannot block ripgrep.
    let stderr_task = tokio::spawn(async move {
        let mut kept = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            let room = MAX_OUTPUT_BYTES.saturating_sub(kept.len());
            kept.extend_from_slice(&chunk[..n.min(room)]);
        }
        kept
    });

    let read = read_lines(BufReader::new(stdout), max).await;
    let stopped_early = read.total > max || read.line_too_long;
    if stopped_early {
        // Stop ripgrep rather than draining output that will be discarded.
        // The wait below then reports a signal, which is expected.
        let _ = child.start_kill();
    }
    let status = child.wait().await;
    let stderr = stderr_task.await.unwrap_or_default();

    if read.line_too_long {
        return Err(ToolError::with_output(
            format!(
                "{SEARCH_BINARY}: an output line exceeds {MAX_OUTPUT_BYTES} bytes; narrow the pattern or path"
            ),
            read.lines.join("\n"),
        ));
    }
    if read.total <= max {
        match status {
            // Status 1 means no matches, which is a legitimate answer.
            Ok(status) if status.success() || status.code() == Some(1) => {}
            Ok(_) => {
                return Err(ToolError::new(format!(
                    "{SEARCH_BINARY}: {}",
                    go_lossy(&stderr).trim()
                )))
            }
            Err(err) => return Err(ToolError::new(format!("wait: {}", strerror(&err)))),
        }
    }
    if read.lines.is_empty() {
        return Ok("no matches".to_string());
    }
    let mut out = read.lines.join("\n");
    if read.total > max {
        out.push_str(&format!(
            "\n\n[showing the first {max} {unit}; narrow the pattern or raise max_matches]"
        ));
    }
    Ok(out)
}

struct Lines {
    /// At most `limit` lines.
    lines: Vec<String>,
    /// How many lines were seen: up to `limit + 1`.
    total: usize,
    /// Reading stopped at a line longer than [`MAX_OUTPUT_BYTES`].
    line_too_long: bool,
}

/// Read up to `limit` lines, plus one more to detect that there were others.
/// Lines are split like Go's `bufio.ScanLines`: on `\n`, dropping one trailing
/// `\r`, and a final unterminated line counts.
async fn read_lines(mut reader: impl AsyncBufRead + Unpin, limit: usize) -> Lines {
    let mut out = Lines {
        lines: Vec::new(),
        total: 0,
        line_too_long: false,
    };
    let mut line: Vec<u8> = Vec::new();
    loop {
        let buffered = match reader.fill_buf().await {
            Ok(buffered) => buffered,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => &[],
        };
        let at_eof = buffered.is_empty();
        let (ends_line, consumed) = match buffered.iter().position(|&b| b == b'\n') {
            Some(i) => {
                line.extend_from_slice(&buffered[..i]);
                (true, i + 1)
            }
            None => {
                line.extend_from_slice(buffered);
                (false, buffered.len())
            }
        };
        reader.consume(consumed);
        if !ends_line && !at_eof {
            if line.len() >= MAX_OUTPUT_BYTES {
                out.line_too_long = true;
                return out;
            }
            continue;
        }
        if ends_line || !line.is_empty() {
            if line.len() >= MAX_OUTPUT_BYTES {
                out.line_too_long = true;
                return out;
            }
            out.total += 1;
            if out.total > limit {
                return out;
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            out.lines.push(go_lossy(&line));
            line.clear();
        }
        if at_eof {
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cancelled, input, require_ripgrep, tcx};
    use neo_base::Ctx;
    use serde_json::Value;
    use std::time::{Duration, Instant};

    /// A small workspace with an ignored directory, so tests can assert that
    /// discovery honours .gitignore.
    fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let path = root.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        root
    }

    fn search_workspace() -> tempfile::TempDir {
        workspace(&[
            (".gitignore", "build/\n"),
            ("main.go", "package main\n\nfunc needle() {}\n"),
            ("pkg/helper.go", "package pkg\n\n// needle lives here too\n"),
            ("build/generated.go", "package build\n\nfunc needle() {}\n"),
        ])
    }

    const GREP_FILES: &[(&str, &str)] = &[
        ("src/a.py", "import os\nprint('needle')\n# trailing\n"),
        ("src/b.py", "nothing here\n"),
        (
            "docs/readme.md",
            "A needle in the docs\nsecond line\nthird line\n",
        ),
        (".hidden/h.txt", "hidden needle\n"),
        (".git/config", "needle in git internals\n"),
        ("ignored/x.txt", "ignored needle\n"),
        (".gitignore", "ignored/\n"),
    ];

    const GLOB_FILES: &[(&str, &str)] = &[
        ("main.go", ""),
        ("pkg/a.go", ""),
        ("pkg/deep/b.go", ""),
        ("pkg/deep/notes.md", ""),
        (".hidden/c.go", ""),
        (".git/d.go", ""),
        ("vendor/e.go", ""),
        (".gitignore", "vendor/\n"),
    ];

    async fn grep(root: &tempfile::TempDir, args: Value) -> Result<String, ToolError> {
        require_ripgrep();
        Grep {
            root: root.path().to_path_buf(),
        }
        .run(&tcx(), input(args))
        .await
    }

    async fn glob(root: &tempfile::TempDir, args: Value) -> Result<String, ToolError> {
        require_ripgrep();
        Glob {
            root: root.path().to_path_buf(),
        }
        .run(&tcx(), input(args))
        .await
    }

    fn sorted_lines(out: &str) -> Vec<&str> {
        let mut lines: Vec<&str> = out.split('\n').collect();
        lines.sort_unstable();
        lines
    }

    // Go: TestGrep_FindsMatchesWithLineNumbers, TestGrep_HonoursGitignore
    #[tokio::test]
    async fn grep_finds_matches_with_line_numbers_and_honours_gitignore() {
        let out = grep(&search_workspace(), json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert_eq!(
            sorted_lines(&out),
            [
                "main.go:3:func needle() {}",
                "pkg/helper.go:3:// needle lives here too"
            ]
        );
    }

    // Go: TestSearch_IncludesHiddenFilesButNotGitInternals (+ conformance
    // test_matches_with_path_and_line)
    #[tokio::test]
    async fn search_includes_hidden_files_but_not_git_internals() {
        let out = grep(&workspace(GREP_FILES), json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert_eq!(
            sorted_lines(&out),
            [
                ".hidden/h.txt:1:hidden needle",
                "docs/readme.md:1:A needle in the docs",
                "src/a.py:2:print('needle')",
            ]
        );
    }

    // Conformance: test_regex_and_path, test_pattern_starting_with_dash
    #[tokio::test]
    async fn grep_regex_path_and_dash_patterns() {
        let root = workspace(GREP_FILES);
        let out = grep(&root, json!({"pattern": r"^import \w+$", "path": "src"}))
            .await
            .unwrap();
        assert_eq!(out, "src/a.py:1:import os");
        let out = grep(&root, json!({"pattern": "needle", "path": "src/a.py"}))
            .await
            .unwrap();
        assert_eq!(out, "2:print('needle')");
        let root = workspace(&[("f.txt", "a --flag here\n")]);
        let out = grep(&root, json!({"pattern": "--flag"})).await.unwrap();
        assert_eq!(out, "f.txt:1:a --flag here");
    }

    // Go: TestGrep_NoMatchesIsNotAnError
    #[tokio::test]
    async fn grep_no_matches_is_not_an_error() {
        let out = grep(&search_workspace(), json!({"pattern": "haystack"}))
            .await
            .unwrap();
        assert_eq!(out, "no matches");
    }

    // Go: TestGrep_InvalidPatternIsAnError (+ conformance test_invalid_regex,
    // test_missing_path)
    #[tokio::test]
    async fn grep_failures_carry_ripgrep_stderr() {
        let root = workspace(GREP_FILES);
        let err = grep(&root, json!({"pattern": "(unclosed"}))
            .await
            .unwrap_err();
        assert!(err.message.starts_with("rg: "), "{}", err.message);
        assert!(err.message.contains("unclosed group"), "{}", err.message);
        assert_eq!(err.message, err.message.trim());
        assert_eq!(err.output, "");

        let err = grep(&root, json!({"pattern": "x", "path": "no-such-dir"}))
            .await
            .unwrap_err();
        // ripgrep's wording between the path and the OS error varies by version.
        assert!(
            err.message.starts_with("rg: rg: no-such-dir: "),
            "{}",
            err.message
        );
        assert!(
            err.message
                .ends_with("No such file or directory (os error 2)"),
            "{}",
            err.message
        );
    }

    // Go: TestGrep_ContextLines (+ conformance test_context_lines)
    #[tokio::test]
    async fn grep_context_lines() {
        let out = grep(
            &search_workspace(),
            json!({"pattern": "needle", "path": "main.go", "context_lines": 2}),
        )
        .await
        .unwrap();
        assert_eq!(out, "1-package main\n2-\n3:func needle() {}");
        let out = grep(
            &workspace(GREP_FILES),
            json!({"pattern": "second", "context_lines": 1}),
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            "docs/readme.md-1-A needle in the docs\ndocs/readme.md:2:second line\ndocs/readme.md-3-third line"
        );
    }

    // Go: TestGrep_TruncatesAtMaxMatches (+ conformance test_max_matches,
    // test_default_limit_is_200)
    #[tokio::test]
    async fn grep_truncates_at_max_matches() {
        let body: String = (1..=250).map(|i| format!("hit {i}\n")).collect();
        let root = workspace(&[("many.txt", &body)]);
        let out = grep(&root, json!({"pattern": "hit", "max_matches": 3}))
            .await
            .unwrap();
        assert_eq!(
            out,
            "many.txt:1:hit 1\nmany.txt:2:hit 2\nmany.txt:3:hit 3\n\n[showing the first 3 matching lines; narrow the pattern or raise max_matches]"
        );
        // Exactly at the limit nothing is truncated.
        let out = grep(&root, json!({"pattern": "hit", "max_matches": 250}))
            .await
            .unwrap();
        assert_eq!(out.matches('\n').count(), 249);
        assert!(out.ends_with("many.txt:250:hit 250"));

        let out = grep(&root, json!({"pattern": "hit"})).await.unwrap();
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines.len(), 202);
        assert_eq!(lines[199], "many.txt:200:hit 200");
        assert_eq!(lines[200], "");
        assert_eq!(
            lines[201],
            "[showing the first 200 matching lines; narrow the pattern or raise max_matches]"
        );
        // Observed from the Go binary: a non-numeric limit means the default.
        let out = grep(&root, json!({"pattern": "hit", "max_matches": "1"}))
            .await
            .unwrap();
        assert_eq!(out.split('\n').count(), 202);
    }

    // Go: TestGrep_DoesNotBufferBeyondTheLimit
    #[tokio::test]
    async fn grep_does_not_buffer_beyond_the_limit() {
        let body: String = (0..20000).map(|i| format!("needle {i}\n")).collect();
        let root = workspace(&[("huge.txt", &body)]);
        let out = grep(&root, json!({"pattern": "needle", "max_matches": 3}))
            .await
            .unwrap();
        assert_eq!(out.matches("huge.txt:").count(), 3);
        assert!(out.len() <= 1000, "output is {} bytes", out.len());
    }

    // Deliberate difference from Go, which hangs here until the caller's
    // deadline (see PORT_NOTES.md).
    #[tokio::test]
    async fn grep_stops_at_an_over_long_line_instead_of_hanging() {
        let big = format!("{} needle\nneedle 2\n", "x".repeat(200_000));
        let root = workspace(&[("big.js", &big)]);
        let started = Instant::now();
        let err = grep(&root, json!({"pattern": "needle"})).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            err.message,
            "rg: an output line exceeds 65536 bytes; narrow the pattern or path"
        );
    }

    #[tokio::test]
    async fn lines_split_like_go_scan_lines() {
        let read = read_lines(&b"one\r\ntwo\n\nlast"[..], 10).await;
        assert_eq!(read.lines, ["one", "two", "", "last"]);
        assert_eq!(read.total, 4);
        let read = read_lines(&b"a\nb\nc\nd\n"[..], 2).await;
        assert_eq!((read.lines.len(), read.total), (2, 3));
        let read = read_lines(&b""[..], 2).await;
        assert_eq!(
            (read.lines.len(), read.total, read.line_too_long),
            (0, 0, false)
        );
        let long = vec![b'x'; MAX_OUTPUT_BYTES];
        assert!(read_lines(&long[..], 2).await.line_too_long);
        let mut fits = vec![b'x'; MAX_OUTPUT_BYTES - 1];
        fits.push(b'\n');
        let read = read_lines(&fits[..], 2).await;
        assert_eq!((read.total, read.line_too_long), (1, false));
    }

    // Go: TestGlob_MatchesRecursivelyAndHonoursGitignore (+ conformance
    // test_recursive_pattern, test_path_argument)
    #[tokio::test]
    async fn glob_matches_recursively_and_honours_gitignore() {
        let out = glob(&search_workspace(), json!({"pattern": "**/*.go"}))
            .await
            .unwrap();
        assert_eq!(sorted_lines(&out), ["main.go", "pkg/helper.go"]);
        let root = workspace(GLOB_FILES);
        let out = glob(&root, json!({"pattern": "**/*.go"})).await.unwrap();
        assert_eq!(
            sorted_lines(&out),
            [".hidden/c.go", "main.go", "pkg/a.go", "pkg/deep/b.go"]
        );
        let out = glob(&root, json!({"pattern": "*.md", "path": "pkg"}))
            .await
            .unwrap();
        assert_eq!(out, "pkg/deep/notes.md");
    }

    // Go: TestGlob_NoMatches
    #[tokio::test]
    async fn glob_no_matches() {
        let out = glob(&search_workspace(), json!({"pattern": "**/*.rs"}))
            .await
            .unwrap();
        assert_eq!(out, "no matches");
    }

    // Conformance: Glob.test_max_matches
    #[tokio::test]
    async fn glob_truncates_at_max_matches() {
        let names: Vec<String> = (0..12).map(|i| format!("f{i:02}.txt")).collect();
        let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "")).collect();
        let out = glob(
            &workspace(&files),
            json!({"pattern": "*.txt", "max_matches": 5}),
        )
        .await
        .unwrap();
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines.len(), 7);
        assert_eq!(
            lines[5..],
            [
                "",
                "[showing the first 5 paths; narrow the pattern or raise max_matches]"
            ]
        );
    }

    #[tokio::test]
    async fn glob_reports_an_invalid_pattern() {
        let err = glob(&search_workspace(), json!({"pattern": "["}))
            .await
            .unwrap_err();
        assert!(
            err.message.starts_with("rg: rg: error parsing glob '['"),
            "{}",
            err.message
        );
    }

    // Go: TestSearch_CancelledContext
    #[tokio::test]
    async fn search_with_a_cancelled_context_fails() {
        require_ripgrep();
        let root = search_workspace();
        let err = Grep {
            root: root.path().to_path_buf(),
        }
        .run(&cancelled(), input(json!({"pattern": "needle"})))
        .await
        .unwrap_err();
        assert_eq!(err, ToolError::new("context canceled"));
    }

    #[tokio::test]
    async fn search_stops_when_the_deadline_passes() {
        require_ripgrep();
        // /dev/zero never ends and never matches, so ripgrep runs until killed.
        let tcx = ToolCtx::new(Ctx::background().with_timeout(Duration::from_millis(150)));
        let started = Instant::now();
        let err = Grep::default()
            .run(
                &tcx,
                input(json!({"pattern": "needle", "path": "/dev/zero"})),
            )
            .await
            .unwrap_err();
        assert_eq!(err.message, "context deadline exceeded");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    // Go: TestSearch_MissingPattern (+ conformance test_input_validation)
    #[tokio::test]
    async fn search_missing_pattern() {
        let tools: [&dyn Tool; 2] = [&Grep::default(), &Glob::default()];
        for tool in tools {
            let err = tool
                .run(&tcx(), input(json!({"path": "pkg"})))
                .await
                .unwrap_err();
            assert_eq!(
                err.message,
                "missing required input: pattern",
                "{}",
                tool.name()
            );
        }
    }

    #[tokio::test]
    async fn search_in_a_missing_root_names_the_directory() {
        require_ripgrep();
        let err = Grep {
            root: PathBuf::from("/definitely/not/a/dir"),
        }
        .run(&tcx(), input(json!({"pattern": "x"})))
        .await
        .unwrap_err();
        assert_eq!(
            err.message,
            "chdir /definitely/not/a/dir: no such file or directory"
        );
    }

    // Conformance: test_without_ripgrep_on_path
    #[tokio::test]
    async fn missing_ripgrep_names_the_dependency() {
        let root = search_workspace();
        let err = search(
            "neo-test-no-such-ripgrep",
            root.path(),
            base_args(),
            5,
            "paths",
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            ToolError::new(
                "grep and glob require ripgrep (rg), which is not installed on this machine"
            )
        );
        assert_eq!(SEARCH_BINARY, "rg");
    }

    #[test]
    fn argument_lists_match_go() {
        assert_eq!(
            base_args(),
            [
                "--color",
                "never",
                "--no-require-git",
                "--hidden",
                "--glob",
                "!.git/"
            ]
        );
    }
}
