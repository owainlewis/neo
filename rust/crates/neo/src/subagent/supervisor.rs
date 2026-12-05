//! Budgets, attribution and the `agent` tool. Port of
//! `internal/subagent/supervisor.go`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use neo_base::{BoxFuture, Ctx, CtxError};
use neo_llm::{Input, ToolSpec};
use neo_support::gofmt;
use neo_tools::{CallMetadata, Tool, ToolCtx, ToolError};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{clip, AgentEvent, AgentEventKind, Budget, Event, Node, RunOptions};

/// What a full-access child may use.
pub const DYNAMIC_AGENT_TOOLS: [&str; 6] = [
    "bash",
    "read_file",
    "write_file",
    "edit_file",
    "grep",
    "glob",
];
/// What a read-only child may use.
pub const INSPECT_AGENT_TOOLS: [&str; 3] = ["read_file", "grep", "glob"];

const DENIED_AGENT_CAP: &str = "denied: session agent cap reached";

/// A failed child run: the error and whatever output existed before it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RunError {
    pub output: String,
    pub message: String,
}

/// Runs a fresh subagent with immutable per-run capabilities. Requiring the
/// options at the interface keeps an inspect call from falling back to an
/// unrestricted execution path.
pub trait Runner: Send + Sync {
    fn run_agent_with_options<'a>(
        &'a self,
        ctx: &'a Ctx,
        generation: u64,
        dir: &'a Path,
        input: &'a str,
        events: mpsc::UnboundedSender<AgentEvent>,
        opts: RunOptions,
    ) -> BoxFuture<'a, Result<String, RunError>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentMode {
    /// Writable and serial.
    #[default]
    Work,
    /// Read-only and parallel-safe.
    Inspect,
}

impl AgentMode {
    fn tools(self) -> &'static [&'static str] {
        match self {
            AgentMode::Work => &DYNAMIC_AGENT_TOOLS,
            AgentMode::Inspect => &INSPECT_AGENT_TOOLS,
        }
    }
}

/// Why a subagent did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultCode {
    /// The subagent completed.
    None,
    InvalidInput,
    AdmissionDenied,
    Timeout,
    Canceled,
    ExecutionError,
    EmptyResult,
}

impl ResultCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ResultCode::None => "",
            ResultCode::InvalidInput => "invalid_input",
            ResultCode::AdmissionDenied => "admission_denied",
            ResultCode::Timeout => "timeout",
            ResultCode::Canceled => "canceled",
            ResultCode::ExecutionError => "execution_error",
            ResultCode::EmptyResult => "empty_result",
        }
    }
}

/// The uniform envelope returned to the calling agent. `ok` means "the
/// subagent completed", not that its answer is correct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResult {
    pub ok: bool,
    pub output: String,
    /// How long the run took, rounded to seconds, Go-style (`1m5s`).
    pub took: String,
    pub code: ResultCode,
}

impl AgentResult {
    /// Always "agent".
    pub const KIND: &'static str = "agent";

    fn failed(message: impl Into<String>, code: ResultCode) -> Self {
        AgentResult {
            ok: false,
            output: message.into(),
            took: "0s".to_string(),
            code,
        }
    }
}

#[derive(Default)]
struct Registry {
    nodes: BTreeMap<u64, Node>,
    next_id: u64,
    /// Subagents admitted in this session.
    agents: usize,
}

/// Enforces budgets, owns agent state and tags every agent event with its
/// node into one stream. It never interprets agent decisions.
pub struct Supervisor {
    runner: Arc<dyn Runner>,
    budget: Budget,
    events: mpsc::Sender<Event>,
    registry: Mutex<Registry>,
}

impl Supervisor {
    /// The receiver carries every node's events. It may be dropped: events are
    /// never allowed to block agents.
    pub fn new(runner: Arc<dyn Runner>, budget: Budget) -> (Supervisor, mpsc::Receiver<Event>) {
        let (events, receiver) = mpsc::channel(256);
        (
            Supervisor {
                runner,
                budget,
                events,
                registry: Mutex::new(Registry::default()),
            },
            receiver,
        )
    }

    /// Start a fresh subagent with a self-contained prompt. `tcx` supplies the
    /// context, the parent call's attribution and the conversation generation.
    pub async fn run_agent_prompt(
        &self,
        tcx: &ToolCtx,
        dir: &Path,
        prompt: &str,
        mode: AgentMode,
    ) -> AgentResult {
        let start = Instant::now();
        if prompt.trim().is_empty() {
            return AgentResult::failed(
                "agent: missing required input: prompt",
                ResultCode::InvalidInput,
            );
        }
        let opts = RunOptions {
            tools: mode.tools().iter().map(|t| (*t).to_string()).collect(),
        };
        let Some(id) = self.admit_and_register(prompt, &tcx.call, tcx.conversation_generation)
        else {
            return AgentResult::failed(DENIED_AGENT_CAP, ResultCode::AdmissionDenied);
        };
        self.attribute(id, AgentEvent::new(AgentEventKind::Start, ""));
        let (output, code) = self
            .run_agent(&tcx.ctx, tcx.conversation_generation, id, dir, prompt, opts)
            .await;
        let ok = code == ResultCode::None;
        self.attribute(
            id,
            AgentEvent::new(
                if ok {
                    AgentEventKind::Done
                } else {
                    AgentEventKind::Fail
                },
                clip(&output, 100),
            ),
        );
        AgentResult {
            ok,
            output,
            took: gofmt::duration(round_to_seconds(start.elapsed())),
            code,
        }
    }

    fn admit_and_register(&self, input: &str, call: &CallMetadata, generation: u64) -> Option<u64> {
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        if registry.agents >= self.budget.max_agents {
            return None;
        }
        registry.next_id += 1;
        let id = registry.next_id;
        registry.nodes.insert(
            id,
            Node {
                id,
                task: clip(input, 60),
                call: call.clone(),
                generation,
            },
        );
        registry.agents += 1;
        Some(id)
    }

    async fn run_agent(
        &self,
        ctx: &Ctx,
        generation: u64,
        id: u64,
        dir: &Path,
        input: &str,
        opts: RunOptions,
    ) -> (String, ResultCode) {
        let child = ctx.with_timeout(self.budget.max_wall);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let run = self
            .runner
            .run_agent_with_options(&child, generation, dir, input, sender, opts);
        // Forward the child's events while it runs; the stream ends when the
        // run drops its sender.
        let forward = async {
            while let Some(event) = receiver.recv().await {
                self.attribute(id, event);
            }
        };
        let (result, ()) = tokio::join!(run, forward);
        match result {
            Err(err) => match child.err() {
                Some(CtxError::DeadlineExceeded) => (
                    format!("{}\n[subagent hit its wall-clock limit]", err.output),
                    ResultCode::Timeout,
                ),
                Some(ctx_err @ CtxError::Canceled) => (
                    format!("subagent error: {ctx_err}\n{}", err.output),
                    ResultCode::Canceled,
                ),
                None => (
                    format!("subagent error: {}\n{}", err.message, err.output),
                    ResultCode::ExecutionError,
                ),
            },
            Ok(output) if output.trim().is_empty() => (
                "subagent error: subagent returned an empty result".to_string(),
                ResultCode::EmptyResult,
            ),
            Ok(output) => (output, ResultCode::None),
        }
    }

    fn attribute(&self, id: u64, ev: AgentEvent) {
        let node = self
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .nodes
            .get(&id)
            .cloned();
        let Some(node) = node else { return };
        // Never block agents on a slow or absent UI.
        let _ = self.events.try_send(Event {
            generation: node.generation,
            at: SystemTime::now(),
            node: id,
            task: node.task,
            call: node.call,
            ev,
        });
    }
}

/// Go's `Duration.Round(time.Second)`: halves round away from zero.
fn round_to_seconds(d: Duration) -> Duration {
    Duration::from_secs(d.as_secs() + u64::from(d.subsec_millis() >= 500))
}

/// Exposes subagent delegation to the model through the tool registry.
#[derive(Clone)]
pub struct AgentTool {
    pub sup: Arc<Supervisor>,
    /// The working directory children run in.
    pub dir: PathBuf,
}

impl Tool for AgentTool {
    fn name(&self) -> String {
        "agent".to_string()
    }

    fn spec(&self) -> ToolSpec {
        let schema = json!({
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "Self-contained prompt for the subagent"},
                "mode": {
                    "type": "string",
                    "enum": ["work", "inspect"],
                    "description": "work (default, writable and serial) or inspect (read-only and parallel-safe)",
                },
            },
            "required": ["prompt"],
        });
        ToolSpec {
            name: "agent".to_string(),
            description: include_str!("agent_tool_description.txt").to_string(),
            input_schema: match schema {
                Value::Object(map) => map,
                _ => Input::new(),
            },
        }
    }

    fn parallel_safe(&self, input: &Input) -> bool {
        parse_agent_mode(input) == Ok(AgentMode::Inspect)
            && !string_input(input, "prompt").trim().is_empty()
    }

    fn run<'a>(
        &'a self,
        tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let prompt = string_input(&input, "prompt");
            if prompt.trim().is_empty() {
                return Err(ToolError::new("agent: missing required input: prompt"));
            }
            let mode = parse_agent_mode(&input).map_err(ToolError::new)?;
            let result = self
                .sup
                .run_agent_prompt(tcx, &self.dir, prompt, mode)
                .await;
            Ok(format!(
                "{{\"ok\":{},\"kind\":{},\"took\":{},\"code\":{}}}\n{}",
                result.ok,
                gofmt::quote(AgentResult::KIND),
                gofmt::quote(&result.took),
                gofmt::quote(result.code.as_str()),
                result.output
            ))
        })
    }
}

fn string_input<'a>(input: &'a Input, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn parse_agent_mode(input: &Input) -> Result<AgentMode, String> {
    match input.get("mode") {
        None | Some(Value::Null) => Ok(AgentMode::Work),
        Some(Value::String(value)) => match value.as_str() {
            "work" => Ok(AgentMode::Work),
            "inspect" => Ok(AgentMode::Inspect),
            other => Err(format!("agent: invalid mode {}", gofmt::quote(other))),
        },
        Some(_) => Err("agent: mode must be a string".to_string()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agent::{self, Agent};
    use crate::testutil::{input, text, FakeProvider};
    use neo_llm::ContentBlock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    type RunFn = dyn for<'a> Fn(
            &'a Ctx,
            &'a str,
            mpsc::UnboundedSender<AgentEvent>,
            RunOptions,
        ) -> BoxFuture<'a, Result<String, RunError>>
        + Send
        + Sync;

    /// A runner driven by a closure.
    pub(crate) struct ScriptedRunner(Box<RunFn>);

    impl ScriptedRunner {
        pub(crate) fn new<F>(run: F) -> Arc<Self>
        where
            F: for<'a> Fn(
                    &'a Ctx,
                    &'a str,
                    mpsc::UnboundedSender<AgentEvent>,
                    RunOptions,
                ) -> BoxFuture<'a, Result<String, RunError>>
                + Send
                + Sync
                + 'static,
        {
            Arc::new(ScriptedRunner(Box::new(run)))
        }

        /// A runner that returns the same result every time.
        pub(crate) fn fixed(
            result: Result<&'static str, (&'static str, &'static str)>,
        ) -> Arc<Self> {
            Self::new(move |_, _, _, _| {
                Box::pin(async move {
                    result
                        .map(str::to_string)
                        .map_err(|(output, message)| RunError {
                            output: output.to_string(),
                            message: message.to_string(),
                        })
                })
            })
        }
    }

    impl Runner for ScriptedRunner {
        fn run_agent_with_options<'a>(
            &'a self,
            ctx: &'a Ctx,
            _generation: u64,
            _dir: &'a Path,
            input: &'a str,
            events: mpsc::UnboundedSender<AgentEvent>,
            opts: RunOptions,
        ) -> BoxFuture<'a, Result<String, RunError>> {
            (self.0)(ctx, input, events, opts)
        }
    }

    fn test_budget() -> Budget {
        Budget {
            max_agents: 8,
            max_wall: Duration::from_secs(1),
        }
    }

    fn tcx() -> ToolCtx {
        ToolCtx::new(Ctx::background())
    }

    fn ctx_error(ctx: &Ctx, output: &str) -> RunError {
        RunError {
            output: output.to_string(),
            message: ctx.err().map(|e| e.to_string()).unwrap_or_default(),
        }
    }

    // Go: TestAgentCapBoundsParallelDelegation
    #[tokio::test]
    async fn agent_cap_bounds_parallel_delegation() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (s, r) = (started.clone(), release.clone());
        let runner = ScriptedRunner::new(move |_, _, _, _| {
            let (s, r) = (s.clone(), r.clone());
            Box::pin(async move {
                s.notify_one();
                r.notified().await;
                Ok("done".to_string())
            })
        });
        let budget = Budget {
            max_agents: 1,
            ..test_budget()
        };
        let (sup, _events) = Supervisor::new(runner, budget);
        let sup = Arc::new(sup);
        let first = {
            let sup = sup.clone();
            tokio::spawn(async move {
                sup.run_agent_prompt(&tcx(), Path::new("."), "review", AgentMode::Work)
                    .await
            })
        };
        started.notified().await;
        let second = sup
            .run_agent_prompt(&tcx(), Path::new("."), "research", AgentMode::Work)
            .await;
        release.notify_one();
        assert!(first.await.unwrap().ok);
        assert!(!second.ok);
        assert_eq!(second.output, "denied: session agent cap reached");
        assert_eq!(second.code, ResultCode::AdmissionDenied);
        assert_eq!(second.took, "0s");
    }

    // Go: TestEventLifecycleCarriesCallMetadata
    #[tokio::test]
    async fn event_lifecycle_carries_call_metadata() {
        let runner = ScriptedRunner::new(|_, _, events, _| {
            Box::pin(async move {
                let _ = events.send(AgentEvent::new(AgentEventKind::Tool, "read main.go"));
                Ok("done".to_string())
            })
        });
        let (sup, mut events) = Supervisor::new(runner, test_budget());
        let tcx = ToolCtx {
            ctx: Ctx::background(),
            call: CallMetadata {
                tool_use_id: "call-a".into(),
                group_id: "group".into(),
                group_size: 2,
                group_pos: 1,
            },
            conversation_generation: 9,
        };
        let result = sup
            .run_agent_prompt(&tcx, Path::new("."), "review", AgentMode::Inspect)
            .await;
        assert!(result.ok);
        let mut kinds = Vec::new();
        while let Ok(event) = events.try_recv() {
            kinds.push(event.ev.kind.as_str());
            assert_eq!(event.generation, 9);
            assert_eq!(event.task, "review");
            assert_eq!(event.node, 1);
            assert_eq!(event.call.tool_use_id, "call-a");
            assert_eq!(event.call.group_id, "group");
            assert_eq!((event.call.group_size, event.call.group_pos), (2, 1));
        }
        assert_eq!(kinds, ["start", "tool", "done"]);
    }

    // Go: TestInspectCallsOverlapWithRestrictedTools
    #[tokio::test]
    async fn inspect_calls_overlap_with_restricted_tools() {
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<RunOptions>();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = release.clone();
        let runner = ScriptedRunner::new(move |ctx, input, _, opts| {
            let (seen, gate) = (seen_tx.clone(), gate.clone());
            Box::pin(async move {
                let _ = seen.send(opts);
                tokio::select! {
                    _ = gate.acquire() => Ok(format!("report: {input}")),
                    _ = ctx.done() => Err(ctx_error(ctx, "")),
                }
            })
        });
        let (sup, _events) = Supervisor::new(runner, test_budget());
        let tool = AgentTool {
            sup: Arc::new(sup),
            dir: PathBuf::from("."),
        };
        let prov = FakeProvider::new(vec![
            neo_llm::Response {
                content: vec![
                    ContentBlock::tool_use(
                        "a",
                        "agent",
                        input(json!({"prompt": "inspect a", "mode": "inspect"})),
                    ),
                    ContentBlock::tool_use(
                        "b",
                        "agent",
                        input(json!({"prompt": "inspect b", "mode": "inspect"})),
                    ),
                ],
                stop_reason: "tool_use".into(),
                ..Default::default()
            },
            text("combined"),
        ]);
        let mut cfg = agent::Config::new(prov.clone(), "m");
        cfg.tools = neo_tools::Registry::new(vec![Arc::new(tool)]);
        cfg.max_parallel_tools = 2;
        let agent = Arc::new(Agent::new(cfg));
        let done = {
            let agent = agent.clone();
            tokio::spawn(async move { agent.send(&Ctx::background(), "inspect both").await })
        };
        // Both children are running before either is released.
        let seen = [seen_rx.recv().await.unwrap(), seen_rx.recv().await.unwrap()];
        release.add_permits(2);
        done.await.unwrap().unwrap();
        for opts in seen {
            assert_eq!(opts.tools, INSPECT_AGENT_TOOLS);
        }
        let results = prov.calls()[1].messages[2].content.clone();
        assert!(results[0].content.ends_with("\nreport: inspect a"));
        assert!(results[1].content.ends_with("\nreport: inspect b"));
    }

    fn idle_tool() -> AgentTool {
        let (sup, _events) = Supervisor::new(ScriptedRunner::fixed(Ok("unused")), test_budget());
        AgentTool {
            sup: Arc::new(sup),
            dir: PathBuf::from("."),
        }
    }

    // Go: TestAgentToolModesFailClosed
    #[test]
    fn agent_tool_modes_fail_closed() {
        let tool = idle_tool();
        assert!(tool.parallel_safe(&input(json!({"prompt": "review", "mode": "inspect"}))));
        for value in [
            json!({"prompt": "review"}),
            json!({"prompt": "review", "mode": "work"}),
            json!({"prompt": "review", "mode": "unknown"}),
            json!({"prompt": "review", "mode": 3}),
            json!({"mode": "inspect"}),
            json!({"prompt": "  ", "mode": "inspect"}),
        ] {
            assert!(!tool.parallel_safe(&input(value.clone())), "{value}");
        }
    }

    // Go: TestAgentToolEnvelope
    #[tokio::test]
    async fn agent_tool_envelope() {
        let runner = ScriptedRunner::new(|_, input, _, _| {
            Box::pin(async move { Ok(format!("report: {input}")) })
        });
        let (sup, _events) = Supervisor::new(runner, test_budget());
        let tool = AgentTool {
            sup: Arc::new(sup),
            dir: PathBuf::from("."),
        };
        let out = tool
            .run(&tcx(), input(json!({"prompt": "check this"})))
            .await
            .unwrap();
        assert_eq!(
            out,
            "{\"ok\":true,\"kind\":\"agent\",\"took\":\"0s\",\"code\":\"\"}\nreport: check this"
        );
        assert_eq!(
            tool.run(&tcx(), input(json!({})))
                .await
                .unwrap_err()
                .message,
            "agent: missing required input: prompt"
        );
        assert_eq!(
            tool.run(&tcx(), input(json!({"prompt": "x", "mode": "unknown"})))
                .await
                .unwrap_err()
                .message,
            "agent: invalid mode \"unknown\""
        );
        assert_eq!(
            tool.run(&tcx(), input(json!({"prompt": "x", "mode": 1})))
                .await
                .unwrap_err()
                .message,
            "agent: mode must be a string"
        );
    }

    // Go: TestRunAgentPromptFailures
    #[tokio::test]
    async fn run_agent_prompt_failures() {
        let (sup, _e) = Supervisor::new(ScriptedRunner::fixed(Ok("")), test_budget());
        let empty = sup
            .run_agent_prompt(&tcx(), Path::new("."), "review", AgentMode::Work)
            .await;
        assert!(!empty.ok);
        assert_eq!(
            empty.output,
            "subagent error: subagent returned an empty result"
        );
        assert_eq!(empty.code, ResultCode::EmptyResult);

        let (sup, _e) = Supervisor::new(
            ScriptedRunner::fixed(Err(("partial", "malformed"))),
            test_budget(),
        );
        let failed = sup
            .run_agent_prompt(&tcx(), Path::new("."), "review", AgentMode::Work)
            .await;
        assert!(!failed.ok);
        assert_eq!(failed.output, "subagent error: malformed\npartial");
        assert_eq!(failed.code, ResultCode::ExecutionError);

        let blank = sup
            .run_agent_prompt(&tcx(), Path::new("."), "  ", AgentMode::Work)
            .await;
        assert_eq!(blank.output, "agent: missing required input: prompt");
        assert_eq!(blank.code, ResultCode::InvalidInput);
    }

    // Go: TestRunAgentPromptTimeoutPreservesPartialOutput
    #[tokio::test]
    async fn timeout_preserves_partial_output() {
        let runner = ScriptedRunner::new(|ctx, _, _, _| {
            Box::pin(async move {
                ctx.done().await;
                Err(ctx_error(ctx, "partial findings"))
            })
        });
        let budget = Budget {
            max_wall: Duration::from_millis(20),
            ..test_budget()
        };
        let (sup, mut events) = Supervisor::new(runner, budget);
        let result = sup
            .run_agent_prompt(&tcx(), Path::new("."), "review", AgentMode::Work)
            .await;
        assert!(!result.ok);
        assert_eq!(result.code, ResultCode::Timeout);
        assert_eq!(
            result.output,
            "partial findings\n[subagent hit its wall-clock limit]"
        );
        let mut last = None;
        while let Ok(event) = events.try_recv() {
            last = Some(event.ev);
        }
        assert_eq!(
            last,
            Some(AgentEvent::new(AgentEventKind::Fail, "partial findings"))
        );
    }

    // Go: TestRunAgentPromptCancellation
    #[tokio::test]
    async fn cancellation() {
        let runner = ScriptedRunner::new(|ctx, _, _, _| {
            Box::pin(async move { Err(ctx_error(ctx, "partial")) })
        });
        let (sup, _e) = Supervisor::new(runner, test_budget());
        let ctx = Ctx::background().with_cancel();
        ctx.cancel();
        let result = sup
            .run_agent_prompt(
                &ToolCtx::new(ctx),
                Path::new("."),
                "review",
                AgentMode::Work,
            )
            .await;
        assert!(!result.ok);
        assert_eq!(result.code, ResultCode::Canceled);
        assert_eq!(result.output, "subagent error: context canceled\npartial");
    }

    // Go: TestAgentToolDoesNotRetry
    #[tokio::test]
    async fn agent_tool_does_not_retry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let runner = ScriptedRunner::new(move |_, _, _, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Err(RunError {
                    output: "partial".into(),
                    message: "stop".into(),
                })
            })
        });
        let (sup, _e) = Supervisor::new(runner, test_budget());
        let tool = AgentTool {
            sup: Arc::new(sup),
            dir: PathBuf::from("."),
        };
        let out = tool
            .run(&tcx(), input(json!({"prompt": "review"})))
            .await
            .unwrap();
        assert_eq!(
            out,
            "{\"ok\":false,\"kind\":\"agent\",\"took\":\"0s\",\"code\":\"execution_error\"}\nsubagent error: stop\npartial"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    // Go: TestConcurrentInspectOptionsAreIndependent
    #[tokio::test]
    async fn concurrent_inspect_options_are_independent() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let runner = ScriptedRunner::new(move |_, _, _, mut opts| {
            sink.lock().unwrap().push(opts.tools.clone());
            opts.tools[0] = "mutated".to_string();
            Box::pin(async { Ok("done".to_string()) })
        });
        let (sup, _e) = Supervisor::new(runner, test_budget());
        let tcx = tcx();
        let (a, b) = tokio::join!(
            sup.run_agent_prompt(&tcx, Path::new("."), "inspect", AgentMode::Inspect),
            sup.run_agent_prompt(&tcx, Path::new("."), "inspect", AgentMode::Inspect),
        );
        assert!(a.ok && b.ok);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        for tools in seen.iter() {
            assert_eq!(*tools, INSPECT_AGENT_TOOLS);
        }
    }

    // Go: TestRunnerErrorFormatting
    #[tokio::test]
    async fn runner_error_formatting() {
        let (sup, _e) = Supervisor::new(
            ScriptedRunner::fixed(Err(("partial", "provider failed"))),
            test_budget(),
        );
        let result = sup
            .run_agent_prompt(&tcx(), Path::new("."), "review", AgentMode::Work)
            .await;
        assert_eq!(result.output, "subagent error: provider failed\npartial");
    }

    #[test]
    fn rounding_and_defaults() {
        assert_eq!(round_to_seconds(Duration::from_millis(499)), Duration::ZERO);
        assert_eq!(
            round_to_seconds(Duration::from_millis(1500)),
            Duration::from_secs(2)
        );
        assert_eq!(Budget::default().max_agents, 20);
        assert_eq!(Budget::default().max_wall, Duration::from_secs(900));
        let spec = idle_tool().spec();
        assert!(spec.description.starts_with("Spawn a fresh subagent"));
        assert!(spec.description.contains("— include everything it needs"));
        assert_eq!(spec.input_schema["required"], json!(["prompt"]));
    }
}
