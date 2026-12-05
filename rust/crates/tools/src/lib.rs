//! Tool interface, registry and the built-in tools.
//!
//! Port of the Go `internal/tools` package. Everything a tool returns is read
//! by the model, so result and error texts match the Go implementation byte
//! for byte; the conformance suite (`conformance/test_tools.py`) pins them.
#![forbid(unsafe_code)]

mod bash;
mod fs;
mod gofmt;
mod search;

use std::collections::BTreeMap;
use std::sync::Arc;

use neo_base::{BoxFuture, Ctx, CtxError};
use neo_llm::{Input, ToolSpec};
use serde_json::Value;

pub use bash::{Bash, DEFAULT_BASH_TIMEOUT, MAX_BASH_OUTPUT_BYTES, MAX_BASH_TIMEOUT};
pub use fs::{new_file_tools, EditFile, ReadFile, WriteFile, MAX_READ_BYTES};
pub use gofmt::go_duration;
pub use search::{Glob, Grep, SEARCH_BINARY};

/// Bounds what a single tool call contributes to the transcript, roughly 16k
/// tokens. Tools truncate or refuse at this size so the agent's final cap
/// never has to fire.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// A failed tool call. The agent renders it to the model as
/// `format!("error: {message}\n{output}")`.
#[derive(Debug, Clone, Default, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ToolError {
    /// What went wrong (Go's `err.Error()`).
    pub message: String,
    /// Whatever the tool produced before failing (Go's returned string).
    pub output: String,
}

impl ToolError {
    /// An error with no captured output.
    pub fn new(message: impl Into<String>) -> Self {
        ToolError {
            message: message.into(),
            output: String::new(),
        }
    }

    /// An error that keeps the output captured before the failure.
    pub fn with_output(message: impl Into<String>, output: impl Into<String>) -> Self {
        ToolError {
            message: message.into(),
            output: output.into(),
        }
    }
}

impl From<CtxError> for ToolError {
    fn from(err: CtxError) -> Self {
        ToolError::new(err.to_string())
    }
}

/// Identifies one model-requested tool execution, so tools that supervise
/// nested work can attribute their events without exposing scheduler fields
/// in model-facing schemas.
#[derive(Clone, Debug, Default)]
pub struct CallMetadata {
    pub tool_use_id: String,
    pub group_id: String,
    pub group_size: usize,
    pub group_pos: usize,
}

/// Per-call context: cancellation/deadline plus what Go passes through
/// `context.Context` values.
#[derive(Clone)]
pub struct ToolCtx {
    pub ctx: Ctx,
    pub call: CallMetadata,
    /// The TUI conversation generation; zero outside the TUI.
    pub conversation_generation: u64,
}

impl ToolCtx {
    /// A context for `ctx` with empty call metadata and generation zero.
    pub fn new(ctx: Ctx) -> Self {
        ToolCtx {
            ctx,
            call: CallMetadata::default(),
            conversation_generation: 0,
        }
    }
}

pub trait Tool: Send + Sync {
    fn name(&self) -> String;
    fn spec(&self) -> ToolSpec;
    /// Whether this call may run concurrently with other parallel-safe calls
    /// from the same model response. The model never controls this decision.
    fn parallel_safe(&self, _input: &Input) -> bool {
        false
    }
    fn run<'a>(
        &'a self,
        tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>>;
}

/// A set of tools addressed by name.
#[derive(Clone, Default)]
pub struct Registry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl Registry {
    /// Later tools replace earlier ones with the same name.
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        let mut map = BTreeMap::new();
        for tool in tools {
            map.insert(tool.name(), tool);
        }
        Registry { tools: map }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// The tool's runtime-owned concurrency classification. Unknown and
    /// unclassified tools fail closed to serial execution.
    pub fn parallel_safe(&self, name: &str, input: &Input) -> bool {
        self.tools
            .get(name)
            .is_some_and(|tool| tool.parallel_safe(input))
    }

    /// Specs sorted by tool name.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec()).collect()
    }

    /// Tool names, sorted.
    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// The subset named by `names`; unknown names are ignored. An empty
    /// filter keeps every tool.
    pub fn filter(&self, names: &[String]) -> Registry {
        if names.is_empty() {
            return self.clone();
        }
        let mut out = BTreeMap::new();
        for name in names {
            if let Some(tool) = self.tools.get(name) {
                out.insert(name.clone(), Arc::clone(tool));
            }
        }
        Registry { tools: out }
    }
}

/// Build a JSON-schema object from a `json!` literal.
pub(crate) fn schema(value: Value) -> Input {
    match value {
        Value::Object(map) => map,
        _ => Input::new(),
    }
}

/// A required string argument (Go's `mustString`).
pub fn must_string(input: &Input, key: &str) -> Result<String, ToolError> {
    match input.get(key) {
        None => Err(ToolError::new(format!("missing required input: {key}"))),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(ToolError::new(format!("input {key} must be a string"))),
    }
}

/// An optional string argument; empty when absent or not a string (Go's
/// `optString`).
pub fn opt_string(input: &Input, key: &str) -> String {
    match input.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// An optional integer argument (Go's `optInt`): a JSON number truncated
/// toward zero; 0 when absent or not a number. Like Go, numeric strings are
/// not accepted.
pub fn opt_int(input: &Input, key: &str) -> i64 {
    match input.get(key) {
        // `as` saturates and maps NaN to 0, where Go's conversion is
        // implementation-defined.
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i,
            None => n.as_f64().map_or(0, |f| f as i64),
        },
        _ => 0,
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;

    pub fn input(value: Value) -> Input {
        match value {
            Value::Object(map) => map,
            other => panic!("tool input must be an object, got {other}"),
        }
    }

    pub fn tcx() -> ToolCtx {
        ToolCtx::new(Ctx::background())
    }

    pub fn cancelled() -> ToolCtx {
        let ctx = Ctx::background().with_cancel();
        ctx.cancel();
        ToolCtx::new(ctx)
    }

    /// Search tests need ripgrep and must not pass vacuously without it.
    pub fn require_ripgrep() {
        let found = std::process::Command::new(SEARCH_BINARY)
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success());
        assert!(
            found,
            "{SEARCH_BINARY} must be installed to run these tests"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    struct SerialTestTool;

    impl Tool for SerialTestTool {
        fn name(&self) -> String {
            "serial".into()
        }
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "serial".into(),
                description: String::new(),
                input_schema: input(json!({"type": "object"})),
            }
        }
        fn run<'a>(
            &'a self,
            _tcx: &'a ToolCtx,
            _input: Input,
        ) -> BoxFuture<'a, Result<String, ToolError>> {
            Box::pin(async { Ok(String::new()) })
        }
    }

    struct ConditionalParallelTestTool;

    impl Tool for ConditionalParallelTestTool {
        fn name(&self) -> String {
            "conditional".into()
        }
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "conditional".into(),
                description: String::new(),
                input_schema: input(json!({"type": "object"})),
            }
        }
        fn parallel_safe(&self, input: &Input) -> bool {
            input.get("safe").and_then(Value::as_bool).unwrap_or(false)
        }
        fn run<'a>(
            &'a self,
            _tcx: &'a ToolCtx,
            _input: Input,
        ) -> BoxFuture<'a, Result<String, ToolError>> {
            Box::pin(async { Ok(String::new()) })
        }
    }

    fn builtin() -> Registry {
        let mut tools = new_file_tools();
        tools.push(Arc::new(Bash::default()));
        tools.push(Arc::new(Grep::default()));
        tools.push(Arc::new(Glob::default()));
        Registry::new(tools)
    }

    // Go: TestRegistryParallelSafeFailsClosed
    #[test]
    fn registry_parallel_safe_fails_closed() {
        let r = Registry::new(vec![
            Arc::new(SerialTestTool),
            Arc::new(ConditionalParallelTestTool),
        ]);
        let empty = Input::new();
        assert!(
            !r.parallel_safe("missing", &empty),
            "unknown tool classified as parallel"
        );
        assert!(
            !r.parallel_safe("serial", &empty),
            "unclassified tool classified as parallel"
        );
        assert!(!r.parallel_safe("conditional", &input(json!({"safe": false}))));
        assert!(r.parallel_safe("conditional", &input(json!({"safe": true}))));
    }

    // Go: TestReadSearchToolsAreParallelSafe, TestSearchToolsAreParallelSafe
    #[test]
    fn read_and_search_tools_are_parallel_safe_and_the_rest_are_serial() {
        let r = builtin();
        let empty = Input::new();
        for name in ["read_file", "grep", "glob"] {
            assert!(r.parallel_safe(name, &empty), "{name} is not parallel-safe");
        }
        for name in ["bash", "write_file", "edit_file"] {
            assert!(!r.parallel_safe(name, &empty), "{name} must remain serial");
        }
    }

    // Go: TestParallelReadSearchToolsHonorCanceledContext
    #[tokio::test]
    async fn parallel_read_and_search_tools_honor_a_cancelled_context() {
        require_ripgrep();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file.txt");
        std::fs::write(&path, "hello\nworld\n").unwrap();
        let tcx = cancelled();
        let cases: Vec<(Arc<dyn Tool>, Input)> = vec![
            (
                Arc::new(ReadFile::default()),
                input(json!({"path": path.to_str().unwrap()})),
            ),
            (
                Arc::new(Grep {
                    root: root.path().to_path_buf(),
                }),
                input(json!({"pattern": "hello"})),
            ),
            (
                Arc::new(Glob {
                    root: root.path().to_path_buf(),
                }),
                input(json!({"pattern": "**/*.txt"})),
            ),
        ];
        for (tool, args) in cases {
            let err = tool.run(&tcx, args).await.unwrap_err();
            assert_eq!(err.message, "context canceled", "{}", tool.name());
        }
    }

    // Replaces Go's BenchmarkRegistrySpecs as a plain correctness check.
    #[test]
    fn registry_lists_names_and_specs_sorted() {
        let r = builtin();
        let want = [
            "bash",
            "edit_file",
            "glob",
            "grep",
            "read_file",
            "write_file",
        ];
        assert_eq!(r.names(), want);
        let specs: Vec<String> = r.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(specs, want);
        assert!(r.get("bash").is_some());
        assert!(r.get("teleport").is_none());
    }

    #[test]
    fn filter_keeps_named_tools_and_empty_filter_keeps_all() {
        let r = builtin();
        assert_eq!(r.filter(&[]).names().len(), 6);
        let some = r.filter(&[
            "grep".to_string(),
            "nope".to_string(),
            "read_file".to_string(),
        ]);
        assert_eq!(some.names(), ["grep", "read_file"]);
    }

    /// The exact definitions the conformance suite asserts
    /// (`test_tools.Registry.test_tool_definitions`).
    #[test]
    fn tool_definitions_match_go() {
        let r = Registry::new({
            let mut tools = new_file_tools();
            tools.push(Arc::new(Bash {
                timeout: std::time::Duration::ZERO,
                cwd: PathBuf::new(),
            }));
            tools.push(Arc::new(Grep::default()));
            tools.push(Arc::new(Glob::default()));
            tools
        });
        let got: Vec<Value> = r
            .specs()
            .into_iter()
            .map(|s| json!({"name": s.name, "description": s.description, "input_schema": s.input_schema}))
            .collect();
        let want = json!([
            {"name": "bash",
             "description": "Run a shell command via /bin/bash -c. Returns bounded combined stdout+stderr, retaining the start and end when truncated. Use for git, tests, builds, file inspection beyond Read.",
             "input_schema": {"type": "object", "required": ["command"], "properties": {
                "command": {"type": "string", "description": "Shell command to execute"},
                "timeout": {"type": "integer", "minimum": 1, "maximum": 600,
                            "description": "Optional wall-clock limit in seconds (default 120, maximum 600). Raise it for a slow build or a full test suite."}}}},
            {"name": "edit_file",
             "description": "Replace exactly one occurrence of old_string with new_string in a file. Fails if old_string is missing or appears more than once. Strip the line-number prefix read_file adds before matching; old_string must be the file's raw text.",
             "input_schema": {"type": "object", "required": ["path", "old_string", "new_string"],
                "properties": {"path": {"type": "string"}, "old_string": {"type": "string"}, "new_string": {"type": "string"}}}},
            {"name": "glob",
             "description": "List workspace files matching a glob pattern, honouring .gitignore. Supports ** for recursive matches. Returns one path per line.",
             "input_schema": {"type": "object", "required": ["pattern"], "properties": {
                "pattern": {"type": "string", "description": "Glob pattern such as **/*.go"},
                "path": {"type": "string", "description": "Directory to search from (optional, defaults to the workspace root)"},
                "max_matches": {"type": "integer", "description": "Maximum paths to return (optional, default 200)"}}}},
            {"name": "grep",
             "description": "Search the workspace with a regular expression, honouring .gitignore. Returns matching lines as path:line:text.",
             "input_schema": {"type": "object", "required": ["pattern"], "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for"},
                "path": {"type": "string", "description": "File or directory to search (optional, defaults to the workspace root)"},
                "context_lines": {"type": "integer", "description": "Lines of context before and after each match (optional)"},
                "max_matches": {"type": "integer", "description": "Maximum output lines to return; context lines count toward it (optional, default 200)"}}}},
            {"name": "read_file",
             "description": "Read a file from disk. Each line is prefixed with its 1-indexed line number and a tab, matching the line numbers grep reports. Use offset/limit to page through large files.",
             "input_schema": {"type": "object", "required": ["path"], "properties": {
                "path": {"type": "string", "description": "Absolute or relative path"},
                "offset": {"type": "integer", "description": "1-indexed starting line (optional)"},
                "limit": {"type": "integer", "description": "Maximum number of lines to return (optional)"}}}},
            {"name": "write_file",
             "description": "Write content to a file, creating parent directories. Overwrites if exists.",
             "input_schema": {"type": "object", "required": ["path", "content"],
                "properties": {"path": {"type": "string"}, "content": {"type": "string"}}}}
        ]);
        assert_eq!(Value::Array(got), want);
    }

    #[test]
    fn input_helpers_match_go() {
        let args = input(
            json!({"s": "text", "n": 42, "f": 2.9, "neg": -2.9, "str_num": "7", "list": ["ls"]}),
        );
        assert_eq!(must_string(&args, "s").unwrap(), "text");
        assert_eq!(
            must_string(&args, "absent").unwrap_err().message,
            "missing required input: absent"
        );
        assert_eq!(
            must_string(&args, "n").unwrap_err().message,
            "input n must be a string"
        );
        assert_eq!(
            must_string(&args, "list").unwrap_err().message,
            "input list must be a string"
        );
        assert_eq!(opt_string(&args, "s"), "text");
        assert_eq!(opt_string(&args, "n"), "");
        assert_eq!(opt_string(&args, "absent"), "");
        assert_eq!(opt_int(&args, "n"), 42);
        assert_eq!(opt_int(&args, "f"), 2);
        assert_eq!(opt_int(&args, "neg"), -2);
        assert_eq!(opt_int(&args, "str_num"), 0);
        assert_eq!(opt_int(&args, "absent"), 0);
    }

    #[test]
    fn tool_error_displays_its_message() {
        let err = ToolError::with_output("exit 3", "before\n");
        assert_eq!(err.to_string(), "exit 3");
        assert_eq!(
            format!("error: {}\n{}", err.message, err.output),
            "error: exit 3\nbefore\n"
        );
        assert_eq!(
            ToolError::from(CtxError::DeadlineExceeded).message,
            "context deadline exceeded"
        );
    }
}
