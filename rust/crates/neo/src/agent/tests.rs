//! Port of `internal/agent/agent_test.go` and `parallel_test.go`. The
//! image and truncation-marker tests live next to their modules.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use neo_base::{BoxFuture, Ctx, CtxError};
use neo_llm::{ContentBlock, Input, Message, Provider, Request, Response, Role, ToolSpec, Usage};
use neo_tools::{Registry, Tool, ToolCtx, ToolError};
use serde_json::json;
use tokio::sync::Notify;

use super::tool_result::{count_output_lines, MAX_TOOL_RESULT_CONTENT_BYTES};
use super::*;
use crate::compact::{self, Compaction, Compactor, Summarizer};
use crate::testutil::{input, text, tool_use, FakeProvider};

// ---- helpers ---------------------------------------------------------------

/// A one-way gate: the Rust stand-in for closing a Go channel.
#[derive(Default)]
struct Latch {
    open: AtomicBool,
    notify: Notify,
}

impl Latch {
    fn new() -> Arc<Self> {
        Arc::new(Latch::default())
    }

    fn open(&self) {
        self.open.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.open.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.to_string(),
        description: name.to_string(),
        input_schema: input(json!({"type": "object"})),
    }
}

fn registry(tools: Vec<Arc<dyn Tool>>) -> Registry {
    Registry::new(tools)
}

fn test_agent(provider: Arc<dyn Provider>, tools: Vec<Arc<dyn Tool>>) -> Arc<Agent> {
    let mut cfg = Config::new(provider, "test-model");
    cfg.tools = registry(tools);
    Arc::new(Agent::new(cfg))
}

type Events = Arc<Mutex<Vec<Event>>>;

fn recorder() -> (Events, EventHandler) {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    (
        events,
        Arc::new(move |event| sink.lock().unwrap().push(event)),
    )
}

fn kind(event: &Event) -> &'static str {
    match event {
        Event::AssistantText(_) => "assistant_text",
        Event::AssistantCommentary(_) => "assistant_commentary",
        Event::ParallelStart { .. } => "parallel_start",
        Event::ToolCall(_) => "tool_call",
        Event::ToolResult { .. } => "tool_result",
        Event::SteeringApplied(_) => "steering_applied",
        Event::Done => "done",
        Event::Error(_) => "error",
        Event::MaxTurnsReached { .. } => "max_turns_reached",
    }
}

fn tool_use_block(id: &str, name: &str) -> ContentBlock {
    ContentBlock {
        kind: "tool_use".into(),
        id: id.into(),
        name: name.into(),
        ..Default::default()
    }
}

fn tool_response(blocks: Vec<ContentBlock>) -> Response {
    Response {
        content: blocks,
        stop_reason: "tool_use".into(),
        ..Default::default()
    }
}

fn stopped(blocks: Vec<ContentBlock>, stop_reason: &str) -> Response {
    Response {
        content: blocks,
        stop_reason: stop_reason.into(),
        ..Default::default()
    }
}

fn text_and_tool_use(text: &str, id: &str) -> Response {
    tool_response(vec![
        ContentBlock::text(text),
        ContentBlock::tool_use(id, "echo", input(json!({"text": "again"}))),
    ])
}

fn usage(i: u64, o: u64, cc: u64, cr: u64) -> Usage {
    Usage {
        input_tokens: i,
        output_tokens: o,
        cache_creation_tokens: cc,
        cache_read_tokens: cr,
    }
}

/// Every assistant tool_use must be answered by a tool_result with its id.
fn assert_paired(messages: &[Message]) {
    let mut pending = std::collections::BTreeSet::new();
    for message in messages {
        for block in &message.content {
            match block.kind.as_str() {
                "tool_use" => {
                    pending.insert(block.id.clone());
                }
                "tool_result" => {
                    pending.remove(&block.tool_use_id);
                }
                _ => {}
            }
        }
    }
    assert!(pending.is_empty(), "unmatched tool_use ids: {pending:?}");
}

fn assert_truncation_marker(content: &str, bytes: usize, lines: usize) {
    for want in [
        "[tool output truncated:".to_string(),
        format!("original {bytes} bytes"),
        format!("across {lines} lines"),
        "showing first ".to_string(),
        "Re-run the tool with narrower output".to_string(),
    ] {
        assert!(content.contains(&want), "marker part {want:?} missing");
    }
}

fn spawn_send(
    agent: &Arc<Agent>,
    ctx: &Ctx,
    prompt: &'static str,
) -> tokio::task::JoinHandle<Result<String, TurnError>> {
    let agent = agent.clone();
    let ctx = ctx.clone();
    tokio::spawn(async move { agent.send(&ctx, prompt).await })
}

// ---- test tools ------------------------------------------------------------

/// Returns whatever was passed in the "text" field.
struct EchoTool;

impl Tool for EchoTool {
    fn name(&self) -> String {
        "echo".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("echo")
    }
    fn run<'a>(&'a self, _: &'a ToolCtx, input: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            Ok(input
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string())
        })
    }
}

struct NamedTool(&'static str);

impl Tool for NamedTool {
    fn name(&self) -> String {
        self.0.into()
    }
    fn spec(&self) -> ToolSpec {
        spec(self.0)
    }
    fn run<'a>(&'a self, _: &'a ToolCtx, _: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async { Ok("ok".to_string()) })
    }
}

struct SteeringBlockingTool {
    started: Arc<Latch>,
    release: Arc<Latch>,
}

impl Tool for SteeringBlockingTool {
    fn name(&self) -> String {
        "block".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("block")
    }
    fn run<'a>(&'a self, tcx: &'a ToolCtx, _: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            self.started.open();
            tokio::select! {
                () = self.release.wait() => Ok("done".to_string()),
                err = tcx.ctx.done() => Err(err.into()),
            }
        })
    }
}

struct RecordingTool {
    name: &'static str,
    called: Arc<AtomicBool>,
}

impl Tool for RecordingTool {
    fn name(&self) -> String {
        self.name.into()
    }
    fn spec(&self) -> ToolSpec {
        spec(self.name)
    }
    fn run<'a>(&'a self, _: &'a ToolCtx, _: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            self.called.store(true, Ordering::SeqCst);
            Ok("mutated".to_string())
        })
    }
}

#[derive(Default)]
struct Gauge {
    running: usize,
    max: usize,
}

struct ParallelProbeTool {
    started: Arc<Latch>,
    release: Arc<Latch>,
    gauge: Arc<Mutex<Gauge>>,
}

impl ParallelProbeTool {
    fn new() -> (Arc<Self>, Arc<Latch>, Arc<Latch>, Arc<Mutex<Gauge>>) {
        let started = Latch::new();
        let release = Latch::new();
        let gauge = Arc::new(Mutex::new(Gauge::default()));
        let tool = Arc::new(ParallelProbeTool {
            started: started.clone(),
            release: release.clone(),
            gauge: gauge.clone(),
        });
        (tool, started, release, gauge)
    }
}

impl Tool for ParallelProbeTool {
    fn name(&self) -> String {
        "parallel_probe".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("parallel_probe")
    }
    fn parallel_safe(&self, _: &Input) -> bool {
        true
    }
    fn run<'a>(
        &'a self,
        tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            {
                let mut gauge = self.gauge.lock().unwrap();
                gauge.running += 1;
                gauge.max = gauge.max.max(gauge.running);
                if gauge.running >= 2 {
                    self.started.open();
                }
            }
            let out = tokio::select! {
                () = self.release.wait() => Ok(input
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()),
                err = tcx.ctx.done() => Err(err.into()),
            };
            self.gauge.lock().unwrap().running -= 1;
            out
        })
    }
}

struct ApprovalProbeTool {
    gauge: Arc<Mutex<Gauge>>,
}

impl Tool for ApprovalProbeTool {
    fn name(&self) -> String {
        "approval_probe".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("approval_probe")
    }
    fn parallel_safe(&self, _: &Input) -> bool {
        true
    }
    fn run<'a>(&'a self, _: &'a ToolCtx, _: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            {
                let mut gauge = self.gauge.lock().unwrap();
                gauge.running += 1;
                gauge.max = gauge.max.max(gauge.running);
            }
            tokio::task::yield_now().await;
            self.gauge.lock().unwrap().running -= 1;
            Ok("ok".to_string())
        })
    }
}

struct CancelQueueTool {
    started: Arc<Latch>,
    calls: Arc<AtomicUsize>,
}

impl Tool for CancelQueueTool {
    fn name(&self) -> String {
        "cancel_queue".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("cancel_queue")
    }
    fn parallel_safe(&self, _: &Input) -> bool {
        true
    }
    fn run<'a>(&'a self, tcx: &'a ToolCtx, _: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.open();
            Err(tcx.ctx.done().await.into())
        })
    }
}

/// Blocks until canceled, then fails with partial output.
struct BlockingTool {
    started: Arc<Latch>,
}

impl Tool for BlockingTool {
    fn name(&self) -> String {
        "block".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("block")
    }
    fn run<'a>(&'a self, tcx: &'a ToolCtx, _: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            self.started.open();
            let err = tcx.ctx.done().await;
            Err(ToolError::with_output(err.to_string(), "partial output"))
        })
    }
}

struct FastParallelTool;

impl Tool for FastParallelTool {
    fn name(&self) -> String {
        "fast_parallel".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("fast_parallel")
    }
    fn parallel_safe(&self, _: &Input) -> bool {
        true
    }
    fn run<'a>(&'a self, _: &'a ToolCtx, _: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async { Ok("ok".to_string()) })
    }
}

/// Rewrites nested values inside the input it is handed.
struct MutatingTool;

impl Tool for MutatingTool {
    fn name(&self) -> String {
        "mutate".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("mutate")
    }
    fn run<'a>(
        &'a self,
        _: &'a ToolCtx,
        mut input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            if let Some(opts) = input.get_mut("opts").and_then(|v| v.as_object_mut()) {
                opts.insert("path".into(), json!("CLOBBERED"));
            }
            if let Some(first) = input
                .get_mut("paths")
                .and_then(|v| v.as_array_mut())
                .and_then(|list| list.first_mut())
            {
                *first = json!("CLOBBERED");
            }
            Ok("ok".to_string())
        })
    }
}

// ---- test providers --------------------------------------------------------

struct NamedProvider(&'static str);

impl Provider for NamedProvider {
    fn name(&self) -> String {
        self.0.into()
    }
    fn complete<'a>(
        &'a self,
        _: &'a Ctx,
        _: Request,
    ) -> BoxFuture<'a, Result<Response, neo_llm::Error>> {
        Box::pin(async { Err(neo_llm::Error::msg("not used")) })
    }
}

/// Holds the first call until released; later calls answer immediately.
struct BlockingFirstProvider {
    started: Arc<Latch>,
    release: Arc<Latch>,
    responses: Vec<Response>,
    calls: Mutex<Vec<Request>>,
}

impl Provider for BlockingFirstProvider {
    fn name(&self) -> String {
        "blocking-first".into()
    }
    fn complete<'a>(
        &'a self,
        ctx: &'a Ctx,
        req: Request,
    ) -> BoxFuture<'a, Result<Response, neo_llm::Error>> {
        Box::pin(async move {
            let n = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(req);
                calls.len()
            };
            if n == 1 {
                self.started.open();
                tokio::select! {
                    () = self.release.wait() => {}
                    err = ctx.done() => return Err(err.into()),
                }
            }
            self.responses
                .get(n - 1)
                .cloned()
                .ok_or_else(|| neo_llm::Error::msg(format!("no response for call {n}")))
        })
    }
}

/// Fails with the context's own error.
struct CancelProvider;

impl Provider for CancelProvider {
    fn name(&self) -> String {
        "cancel".into()
    }
    fn complete<'a>(
        &'a self,
        ctx: &'a Ctx,
        _: Request,
    ) -> BoxFuture<'a, Result<Response, neo_llm::Error>> {
        Box::pin(async move {
            match ctx.err() {
                Some(err) => Err(err.into()),
                None => Err(neo_llm::Error::msg("context still live")),
            }
        })
    }
}

#[derive(Default)]
struct CancelAfterToolProvider {
    calls: AtomicUsize,
}

impl Provider for CancelAfterToolProvider {
    fn name(&self) -> String {
        "cancel-after-tool".into()
    }
    fn complete<'a>(
        &'a self,
        ctx: &'a Ctx,
        _: Request,
    ) -> BoxFuture<'a, Result<Response, neo_llm::Error>> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(tool_response(vec![tool_use_block("call_1", "block")]));
            }
            Err(ctx
                .err()
                .map_or_else(|| neo_llm::Error::msg("unexpected second call"), Into::into))
        })
    }
}

#[derive(Default)]
struct CountingCompactor {
    prompt_tokens: Mutex<Vec<u64>>,
}

impl Compactor for CountingCompactor {
    fn compact<'a>(
        &'a self,
        _: &'a Ctx,
        messages: &'a [Message],
        prompt_tokens: u64,
    ) -> BoxFuture<'a, Result<Compaction, compact::Error>> {
        Box::pin(async move {
            self.prompt_tokens.lock().unwrap().push(prompt_tokens);
            if messages.is_empty() {
                return Err(compact::Error::new(
                    "expected user message before compaction",
                ));
            }
            Ok(Compaction::Unchanged)
        })
    }
}

fn allow_all() -> Approver {
    Arc::new(|_, _| Box::pin(async { Ok(true) }))
}

fn require_approval() -> RequiresApproval {
    Arc::new(|_, _| true)
}

fn long_transcript() -> Vec<Message> {
    (0..10)
        .map(|i| {
            let role = if i % 2 == 1 {
                Role::Assistant
            } else {
                Role::User
            };
            Message::new(role, vec![ContentBlock::text("x".repeat(400))])
        })
        .collect()
}

// ---- agent_test.go ---------------------------------------------------------

// Go: TestAgent_SetBackendPublishesAtomicProviderModelPair
#[test]
fn set_backend_publishes_atomic_provider_model_pair() {
    let agent = Arc::new(Agent::new(Config::new(
        Arc::new(NamedProvider("a")),
        "a-model",
    )));
    const ITERATIONS: usize = 2_000;
    let writer = {
        let agent = agent.clone();
        std::thread::spawn(move || {
            for _ in 0..ITERATIONS {
                agent
                    .set_backend(Arc::new(NamedProvider("a")), "a-model", None)
                    .unwrap();
                agent
                    .set_backend(Arc::new(NamedProvider("b")), "b-model", None)
                    .unwrap();
            }
        })
    };
    let reader = {
        let agent = agent.clone();
        std::thread::spawn(move || {
            for _ in 0..ITERATIONS * 2 {
                let (provider, model) = agent.backend_names();
                assert_eq!(model, format!("{provider}-model"), "mixed backend");
            }
        })
    };
    writer.join().unwrap();
    reader.join().unwrap();
}

// Go: TestAgent_SetBackendUsesNewProviderModelAndCompactor
#[tokio::test]
async fn set_backend_uses_new_provider_model_and_compactor() {
    let old = FakeProvider::new(vec![]);
    let new = FakeProvider::new(vec![text("switched")]);
    let compactor = Arc::new(CountingCompactor::default());
    let agent = Agent::new(Config::new(old.clone(), "old-model"));
    agent
        .set_backend(new.clone(), "new-model", Some(compactor.clone()))
        .unwrap();
    assert_eq!(
        agent.set_backend(new.clone(), "  ", None),
        Err(BackendError::ModelRequired)
    );

    let out = agent.send(&Ctx::background(), "hello").await.unwrap();
    assert_eq!(out, "switched");
    assert_eq!(old.calls().len(), 0);
    assert_eq!(new.calls().len(), 1);
    assert_eq!(new.calls()[0].model, "new-model");
    assert_eq!(compactor.prompt_tokens.lock().unwrap().len(), 1);
}

// Go: TestAgent_DefaultMaxTurnsIsHighSafetyFuse
#[test]
fn default_max_turns_is_high_safety_fuse() {
    let agent = Agent::new(Config::new(FakeProvider::new(vec![]), ""));
    assert_eq!(agent.max_turns(), DEFAULT_MAX_TURNS);
    assert_eq!(DEFAULT_MAX_TURNS, 500);
    assert_eq!(DEFAULT_MAX_PARALLEL_TOOLS, 8);
}

// Go: TestAgent_TextOnlyTurnReturnsText
#[tokio::test]
async fn text_only_turn_returns_text() {
    let prov = FakeProvider::new(vec![text("hello world")]);
    let agent = test_agent(prov, vec![]);
    let out = agent.send(&Ctx::background(), "hi").await.unwrap();
    assert_eq!(out, "hello world");
    assert_eq!(agent.transcript().len(), 2);
}

// Go: TestAgent_SendWithDisplayPreservesVisibleTextAndSendsExpandedPrompt
#[tokio::test]
async fn send_with_display_preserves_visible_text() {
    let prov = FakeProvider::new(vec![text("done"), text("again")]);
    let agent = test_agent(prov.clone(), vec![]);
    let prompt = Prompt {
        text: "[phase: review]\nInspect the diff.".into(),
        display_text: "/review".into(),
        ..Default::default()
    };
    agent.send_prompt(&Ctx::background(), prompt).await.unwrap();
    assert_eq!(
        prov.calls()[0].messages[0].content[0].text,
        "[phase: review]\nInspect the diff."
    );
    assert_eq!(agent.transcript()[0].display_text, "/review");

    // A display text equal to the prompt is not stored twice.
    let same = Prompt {
        text: " same ".into(),
        display_text: "same".into(),
        ..Default::default()
    };
    agent.send_prompt(&Ctx::background(), same).await.unwrap();
    assert_eq!(agent.transcript()[2].display_text, "");
}

#[tokio::test]
async fn empty_prompt_sends_nothing_and_unreadable_images_are_noted() {
    let prov = FakeProvider::new(vec![text("ok")]);
    let agent = test_agent(prov.clone(), vec![]);
    assert_eq!(agent.send(&Ctx::background(), "").await.unwrap(), "");
    assert_eq!(prov.calls().len(), 0);

    let prompt = Prompt {
        text: "look".into(),
        image_paths: vec!["/nonexistent/x.png".into()],
        ..Default::default()
    };
    agent.send_prompt(&Ctx::background(), prompt).await.unwrap();
    assert_eq!(
        prov.calls()[0].messages[0].content[0].text,
        "look\n\n[could not attach: /nonexistent/x.png (stat /nonexistent/x.png: no such file or directory)]"
    );
}

// Go: TestAgent_ToolUseFollowedByText
#[tokio::test]
async fn tool_use_followed_by_text() {
    let prov = FakeProvider::new(vec![
        tool_use("call_1", "echo", input(json!({"text": "pong"}))),
        text("done"),
    ]);
    let agent = test_agent(prov, vec![Arc::new(EchoTool)]);
    let out = agent.send(&Ctx::background(), "ping").await.unwrap();
    assert_eq!(out, "done");
    assert_paired(&agent.transcript());
}

// Go: TestAgent_SteeringIsAppliedAfterToolBoundary
#[tokio::test]
async fn steering_is_applied_after_tool_boundary() {
    let (started, release) = (Latch::new(), Latch::new());
    let prov = FakeProvider::new(vec![
        tool_response(vec![tool_use_block("call_1", "block")]),
        text("redirected"),
    ]);
    let agent = test_agent(
        prov.clone(),
        vec![Arc::new(SteeringBlockingTool {
            started: started.clone(),
            release: release.clone(),
        })],
    );
    let done = spawn_send(&agent, &Ctx::background(), "start");
    started.wait().await;
    assert!(agent.steer("inspect the fallback instead"));
    release.open();
    done.await.unwrap().unwrap();

    let calls = prov.calls();
    assert_eq!(calls.len(), 2);
    let content = &calls[1].messages[2].content;
    assert_eq!(content.len(), 2);
    assert_eq!(content[0].kind, "tool_result");
    assert_eq!(content[0].tool_use_id, "call_1");
    assert_eq!(content[1].kind, "text");
    assert_eq!(content[1].text, "inspect the fallback instead");
    assert_paired(&agent.transcript());
    assert!(!agent.steer("too late"));
}

// Go: TestAgent_SteeringSkipsStaleSiblingTools
#[tokio::test]
async fn steering_skips_stale_sibling_tools() {
    let (started, release) = (Latch::new(), Latch::new());
    let mutated = Arc::new(AtomicBool::new(false));
    let prov = FakeProvider::new(vec![
        tool_response(vec![
            tool_use_block("call_1", "block"),
            tool_use_block("call_2", "mutate"),
        ]),
        text("redirected"),
    ]);
    let agent = test_agent(
        prov.clone(),
        vec![
            Arc::new(SteeringBlockingTool {
                started: started.clone(),
                release: release.clone(),
            }),
            Arc::new(RecordingTool {
                name: "mutate",
                called: mutated.clone(),
            }),
        ],
    );
    let done = spawn_send(&agent, &Ctx::background(), "start");
    started.wait().await;
    assert!(agent.steer("stop before mutating"));
    release.open();
    done.await.unwrap().unwrap();
    assert!(!mutated.load(Ordering::SeqCst));

    let content = prov.calls()[1].messages[2].content.clone();
    assert_eq!(content.len(), 3);
    assert_eq!(content[1].kind, "tool_result");
    assert_eq!(content[1].tool_use_id, "call_2");
    assert!(content[1].is_error);
    assert_eq!(
        content[1].content,
        "skipped because the user steered the active turn"
    );
    assert_eq!(content[2].text, "stop before mutating");
    assert_paired(&agent.transcript());
}

// Go: TestAgent_ParallelSafeCallsOverlapAndKeepSourceOrder
#[tokio::test]
async fn parallel_safe_calls_overlap_and_keep_source_order() {
    let (tool, started, release, gauge) = ParallelProbeTool::new();
    let prov = FakeProvider::new(vec![
        tool_response(vec![
            ContentBlock::tool_use("call_a", "parallel_probe", input(json!({"id": "A"}))),
            ContentBlock::tool_use("call_b", "parallel_probe", input(json!({"id": "B"}))),
        ]),
        text("done"),
    ]);
    let (events, handler) = recorder();
    let mut cfg = Config::new(prov.clone(), "test");
    cfg.tools = registry(vec![tool]);
    cfg.on_event = Some(handler);
    let agent = Arc::new(Agent::new(cfg));
    let done = spawn_send(&agent, &Ctx::background(), "inspect");
    tokio::time::timeout(Duration::from_secs(1), started.wait())
        .await
        .expect("parallel calls did not overlap");
    release.open();
    done.await.unwrap().unwrap();
    assert_eq!(gauge.lock().unwrap().max, 2);

    let results = prov.calls()[1].messages[2].content.clone();
    assert_eq!(results.len(), 2);
    assert_eq!(
        (results[0].tool_use_id.as_str(), results[0].content.as_str()),
        ("call_a", "A")
    );
    assert_eq!(
        (results[1].tool_use_id.as_str(), results[1].content.as_str()),
        ("call_b", "B")
    );

    let events = events.lock().unwrap();
    assert!(events.len() >= 5);
    match &events[0] {
        Event::ParallelStart { group_id, calls } => {
            assert_eq!(group_id, "parallel-1");
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].id, "call_a");
        }
        other => panic!("first event = {other:?}"),
    }
    match (&events[1], &events[2]) {
        (Event::ToolCall(a), Event::ToolCall(b)) => {
            assert_eq!(
                (a.tool_use_id.as_str(), a.group_pos, a.group_size),
                ("call_a", 0, 2)
            );
            assert_eq!(
                (b.tool_use_id.as_str(), b.group_pos, b.group_size),
                ("call_b", 1, 2)
            );
            assert_eq!(a.group_id, "parallel-1");
        }
        other => panic!("call events lost source order: {other:?}"),
    }
    match (&events[3], &events[4]) {
        (Event::ToolResult { call: a, .. }, Event::ToolResult { call: b, .. }) => {
            assert_eq!(a.tool_use_id, "call_a");
            assert_eq!(b.tool_use_id, "call_b");
        }
        other => panic!("result events lost source order: {other:?}"),
    }
}

// Go: TestAgent_ApprovalTurnsParallelSafeCallsIntoSerialBarriers
#[tokio::test]
async fn approval_turns_parallel_safe_calls_into_serial_barriers() {
    let gauge = Arc::new(Mutex::new(Gauge::default()));
    let prov = FakeProvider::new(vec![
        tool_response(vec![
            tool_use_block("call_a", "approval_probe"),
            tool_use_block("call_b", "approval_probe"),
        ]),
        text("done"),
    ]);
    let (events, handler) = recorder();
    let mut cfg = Config::new(prov, "test");
    cfg.tools = registry(vec![Arc::new(ApprovalProbeTool {
        gauge: gauge.clone(),
    })]);
    cfg.requires_approval = Some(require_approval());
    cfg.approve = Some(allow_all());
    cfg.on_event = Some(handler);
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "inspect").await.unwrap();
    assert_eq!(gauge.lock().unwrap().max, 1);
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .all(|e| !matches!(e, Event::ParallelStart { .. })));
}

// Go: TestAgent_ParallelConcurrencyIsBounded
#[tokio::test]
async fn parallel_concurrency_is_bounded() {
    let (tool, started, release, gauge) = ParallelProbeTool::new();
    let prov = FakeProvider::new(vec![
        tool_response(vec![
            tool_use_block("call_a", "parallel_probe"),
            tool_use_block("call_b", "parallel_probe"),
            tool_use_block("call_c", "parallel_probe"),
        ]),
        text("done"),
    ]);
    let mut cfg = Config::new(prov, "test");
    cfg.tools = registry(vec![tool]);
    cfg.max_parallel_tools = 2;
    let agent = Arc::new(Agent::new(cfg));
    let done = spawn_send(&agent, &Ctx::background(), "inspect");
    started.wait().await;
    // Give a third call the chance to start if the cap were not enforced.
    tokio::time::sleep(Duration::from_millis(20)).await;
    release.open();
    done.await.unwrap().unwrap();
    assert_eq!(gauge.lock().unwrap().max, 2);
}

// Go: TestAgent_SteeringAfterParallelGroupSkipsWriteBarrier
#[tokio::test]
async fn steering_after_parallel_group_skips_write_barrier() {
    let (probe, started, release, _) = ParallelProbeTool::new();
    let mutated = Arc::new(AtomicBool::new(false));
    let prov = FakeProvider::new(vec![
        tool_response(vec![
            ContentBlock::tool_use("call_a", "parallel_probe", input(json!({"id": "A"}))),
            ContentBlock::tool_use("call_b", "parallel_probe", input(json!({"id": "B"}))),
            tool_use_block("call_write", "mutate"),
        ]),
        text("redirected"),
    ]);
    let agent = test_agent(
        prov.clone(),
        vec![
            probe,
            Arc::new(RecordingTool {
                name: "mutate",
                called: mutated.clone(),
            }),
        ],
    );
    let done = spawn_send(&agent, &Ctx::background(), "start");
    started.wait().await;
    assert!(agent.steer("do not write"));
    release.open();
    done.await.unwrap().unwrap();
    assert!(!mutated.load(Ordering::SeqCst));
    let blocks = prov.calls()[1].messages[2].content.clone();
    assert_eq!(blocks.len(), 4);
    assert_eq!(blocks[2].tool_use_id, "call_write");
    assert!(blocks[2].is_error);
    assert!(blocks[2].content.contains("steered"));
    assert_eq!(blocks[3].text, "do not write");
    assert_paired(&agent.transcript());
}

// Go: TestAgent_CancellationPairsParallelAndUnstartedCalls
#[tokio::test]
async fn cancellation_pairs_parallel_and_unstarted_calls() {
    let (probe, started, _release, _) = ParallelProbeTool::new();
    let mutated = Arc::new(AtomicBool::new(false));
    let prov = FakeProvider::new(vec![tool_response(vec![
        tool_use_block("call_a", "parallel_probe"),
        tool_use_block("call_b", "parallel_probe"),
        tool_use_block("call_write", "mutate"),
    ])]);
    let agent = test_agent(
        prov,
        vec![
            probe,
            Arc::new(RecordingTool {
                name: "mutate",
                called: mutated.clone(),
            }),
        ],
    );
    let ctx = Ctx::background().with_cancel();
    let done = spawn_send(&agent, &ctx, "start");
    started.wait().await;
    ctx.cancel();
    let err = done.await.unwrap().unwrap_err();
    assert!(err.error.is_canceled(), "error = {err}");
    assert_eq!(err.to_string(), "context canceled");
    assert!(!mutated.load(Ordering::SeqCst));
    let transcript = agent.transcript();
    assert_paired(&transcript);
    let results = &transcript[2].content;
    assert_eq!(results.len(), 3);
    assert_eq!(results[2].tool_use_id, "call_write");
    assert!(results[2].is_error);
    assert_eq!(
        results[2].content,
        "skipped because the active turn was canceled"
    );
}

// Go: TestAgent_CancellationDoesNotStartCallsWaitingForParallelSlot
#[tokio::test]
async fn cancellation_does_not_start_calls_waiting_for_parallel_slot() {
    let started = Latch::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let prov = FakeProvider::new(vec![tool_response(vec![
        tool_use_block("call_a", "cancel_queue"),
        tool_use_block("call_b", "cancel_queue"),
    ])]);
    let mut cfg = Config::new(prov, "test");
    cfg.tools = registry(vec![Arc::new(CancelQueueTool {
        started: started.clone(),
        calls: calls.clone(),
    })]);
    cfg.max_parallel_tools = 1;
    let agent = Arc::new(Agent::new(cfg));
    let ctx = Ctx::background().with_cancel();
    let done = spawn_send(&agent, &ctx, "start");
    started.wait().await;
    ctx.cancel();
    let err = done.await.unwrap().unwrap_err();
    assert!(err.error.is_canceled());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_paired(&agent.transcript());
}

// Go: TestAgent_SteeringContinuesTextOnlyResponse
#[tokio::test]
async fn steering_continues_text_only_response() {
    let (started, release) = (Latch::new(), Latch::new());
    let prov = Arc::new(BlockingFirstProvider {
        started: started.clone(),
        release: release.clone(),
        responses: vec![text("initial answer"), text("revised answer")],
        calls: Mutex::new(Vec::new()),
    });
    let agent = test_agent(prov.clone(), vec![]);
    let done = spawn_send(&agent, &Ctx::background(), "start");
    started.wait().await;
    assert!(agent.steer("change direction"));
    release.open();
    let out = done.await.unwrap().unwrap();
    assert_eq!(out, "initial answer\nrevised answer");

    let calls = prov.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let last = calls[1].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(last.content.len(), 1);
    assert_eq!(last.content[0].text, "change direction");
}

// Go: TestAgent_StoresBoundedBashToolResultBeforeTranscript
#[tokio::test]
async fn stores_bounded_bash_tool_result_before_transcript() {
    let prov = FakeProvider::new(vec![
        tool_use(
            "call_1",
            "bash",
            input(json!({"command": "printf HEAD; printf '%300000s' ''; printf TAIL"})),
        ),
        text("done"),
    ]);
    let (events, handler) = recorder();
    let mut cfg = Config::new(prov.clone(), "test-model");
    cfg.tools = registry(vec![Arc::new(neo_tools::Bash::default())]);
    cfg.on_event = Some(handler);
    let agent = Agent::new(cfg);
    agent
        .send(&Ctx::background(), "run noisy command")
        .await
        .unwrap();

    let result = agent.transcript()[2].content[0].content.clone();
    assert!(result.len() <= MAX_TOOL_RESULT_CONTENT_BYTES);
    for want in ["HEAD", "[bash output truncated:", "TAIL"] {
        assert!(
            result.contains(want),
            "bounded bash result missing {want:?}"
        );
    }
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, Event::ToolResult { text, .. } if *text == result)));
    assert_eq!(prov.calls()[1].messages[2].content[0].content, result);
}

// Go: TestAgent_LeavesSmallToolResultUnchanged
#[tokio::test]
async fn leaves_small_tool_result_unchanged() {
    let prov = FakeProvider::new(vec![
        tool_use("call_1", "echo", input(json!({"text": "small\noutput"}))),
        text("done"),
    ]);
    let agent = test_agent(prov, vec![Arc::new(EchoTool)]);
    agent.send(&Ctx::background(), "ping").await.unwrap();
    assert_eq!(agent.transcript()[2].content[0].content, "small\noutput");
}

// Go: TestAgent_CappedToolResultPersistsToSession
#[tokio::test]
async fn capped_tool_result_persists_to_session() {
    let large = "x\n".repeat(MAX_TOOL_RESULT_CONTENT_BYTES / 2 + 100);
    let prov = FakeProvider::new(vec![
        tool_use("call_1", "echo", input(json!({"text": large}))),
        text("done"),
    ]);
    let agent = test_agent(prov, vec![Arc::new(EchoTool)]);
    agent.send(&Ctx::background(), "ping").await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let store = neo_support::session::Store::new(dir.path());
    let mut session = neo_support::session::Session {
        metadata: neo_support::session::Metadata {
            id: "sess_test".into(),
            model: "test-model".into(),
            ..Default::default()
        },
        messages: agent.transcript(),
        usage: Usage::default(),
    };
    store.save(&mut session).unwrap();
    let loaded = store.load("sess_test").unwrap();
    let result = &loaded.messages[2].content[0].content;
    assert!(result.len() <= MAX_TOOL_RESULT_CONTENT_BYTES);
    assert_truncation_marker(result, large.len(), count_output_lines(&large));
    assert_ne!(*result, large);
}

// Go: TestAgent_RestoresTranscriptFromConfig
#[tokio::test]
async fn restores_transcript_from_config() {
    let prov = FakeProvider::new(vec![text("second reply")]);
    let mut cfg = Config::new(prov.clone(), "test-model");
    cfg.messages = vec![
        Message::user_text("first"),
        Message::new(Role::Assistant, vec![ContentBlock::text("first reply")]),
    ];
    let agent = Agent::new(cfg);
    let out = agent.send(&Ctx::background(), "second").await.unwrap();
    assert_eq!(out, "second reply");
    let calls = prov.calls();
    assert_eq!(calls[0].messages.len(), 3);
    assert_eq!(calls[0].messages[0].content[0].text, "first");
}

// Go: TestAgent_TranscriptReturnsCopy
#[tokio::test]
async fn transcript_returns_copy() {
    let agent = test_agent(FakeProvider::new(vec![text("hello")]), vec![]);
    agent.send(&Ctx::background(), "hi").await.unwrap();
    let mut transcript = agent.transcript();
    transcript[0].content[0].text = "mutated".into();
    assert_eq!(agent.transcript()[0].content[0].text, "hi");
}

// Go: TestAgent_ProviderErrorLeavesTranscriptClean
#[tokio::test]
async fn provider_error_leaves_transcript_clean() {
    let prov = FakeProvider::new(vec![tool_use(
        "call_1",
        "echo",
        input(json!({"text": "x"})),
    )]);
    let agent = test_agent(prov, vec![Arc::new(EchoTool)]);
    let err = agent.send(&Ctx::background(), "hi").await.unwrap_err();
    assert_eq!(err.to_string(), "fake: no scripted response for call 2");
    assert_eq!(err.text, "");
    assert_paired(&agent.transcript());
}

// Go: TestAgent_MaxTurnsReturnsSentinelWithPartialText
#[tokio::test]
async fn max_turns_returns_sentinel_with_partial_text() {
    let prov = FakeProvider::new(vec![
        text_and_tool_use("first partial", "call_1"),
        text_and_tool_use("second partial", "call_2"),
    ]);
    let (events, handler) = recorder();
    let mut cfg = Config::new(prov.clone(), "test-model");
    cfg.tools = registry(vec![Arc::new(EchoTool)]);
    cfg.max_turns = 2;
    cfg.on_event = Some(handler);
    let agent = Agent::new(cfg);

    let err = agent.send(&Ctx::background(), "hi").await.unwrap_err();
    assert!(matches!(err.error, Error::MaxTurns));
    assert_eq!(err.to_string(), "max turns reached");
    assert_eq!(err.text, "first partial\nsecond partial");
    assert_eq!(prov.calls().len(), 2);
    let events = events.lock().unwrap();
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::MaxTurnsReached { max_turns: 2 })));
    for want in ["first partial", "second partial"] {
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::AssistantCommentary(t) if t == want)));
    }
    assert_paired(&agent.transcript());
}

// Go: TestAgent_MaxOutputTokensEndsTurnWithPartialText
#[tokio::test]
async fn max_output_tokens_ends_turn_with_partial_text() {
    let prov = FakeProvider::new(vec![stopped(
        vec![ContentBlock::text("truncated answer")],
        "max_tokens",
    )]);
    let (events, handler) = recorder();
    let mut cfg = Config::new(prov.clone(), "test-model");
    cfg.on_event = Some(handler);
    let agent = Agent::new(cfg);
    let err = agent.send(&Ctx::background(), "hi").await.unwrap_err();
    assert!(matches!(err.error, Error::MaxOutputTokens));
    assert_eq!(
        err.to_string(),
        "response truncated: model hit its max output tokens limit"
    );
    assert_eq!(err.text, "truncated answer");
    assert_eq!(prov.calls().len(), 1);
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, Event::Error(Error::MaxOutputTokens))));
}

// Go: TestAgent_RefusalEndsTurnAfterOneProviderCall
#[tokio::test]
async fn refusal_ends_turn_after_one_provider_call() {
    let called = Arc::new(AtomicBool::new(false));
    let prov = FakeProvider::new(vec![
        stopped(
            vec![
                ContentBlock::text("I cannot help with that request."),
                ContentBlock::tool_use("call_1", "mutate", Input::new()),
            ],
            "refusal",
        ),
        text("Follow-up response."),
    ]);
    let agent = test_agent(
        prov.clone(),
        vec![Arc::new(RecordingTool {
            name: "mutate",
            called: called.clone(),
        })],
    );
    let out = agent.send(&Ctx::background(), "hi").await.unwrap();
    assert_eq!(out, "I cannot help with that request.");
    assert_eq!(prov.calls().len(), 1);
    assert!(!called.load(Ordering::SeqCst));
    let transcript = agent.transcript();
    assert_paired(&transcript);
    assert_eq!(transcript.last().unwrap().content[0].text, out);

    let follow_up = agent
        .send(&Ctx::background(), "safe follow-up")
        .await
        .unwrap();
    assert_eq!(follow_up, "Follow-up response.");
    assert_paired(&agent.transcript());
}

// Go: TestAgent_RefusalAppliesAcceptedSteering
#[tokio::test]
async fn refusal_applies_accepted_steering() {
    let (started, release) = (Latch::new(), Latch::new());
    let prov = Arc::new(BlockingFirstProvider {
        started: started.clone(),
        release: release.clone(),
        responses: vec![
            stopped(
                vec![ContentBlock::text("I cannot help with that request.")],
                "refusal",
            ),
            text("Revised answer."),
        ],
        calls: Mutex::new(Vec::new()),
    });
    let agent = test_agent(prov.clone(), vec![]);
    let done = spawn_send(&agent, &Ctx::background(), "start");
    started.wait().await;
    assert!(agent.steer("answer a safe version instead"));
    release.open();
    done.await.unwrap().unwrap();

    {
        let calls = prov.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let last = calls[1].messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert_eq!(last.content.len(), 1);
        assert_eq!(last.content[0].text, "answer a safe version instead");
    }
    assert_paired(&agent.transcript());
    assert!(!agent.steer("too late"));
}

// Go: TestAgent_PauseTurnContinuesWithAssistantResponse
#[tokio::test]
async fn pause_turn_continues_with_assistant_response() {
    let prov = FakeProvider::new(vec![
        stopped(vec![ContentBlock::text("Still working.")], "pause_turn"),
        text("Done."),
    ]);
    let agent = test_agent(prov.clone(), vec![]);
    let out = agent.send(&Ctx::background(), "hi").await.unwrap();
    assert_eq!(out, "Still working.\nDone.");
    let calls = prov.calls();
    assert_eq!(calls.len(), 2);
    let messages = &calls[1].messages;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[1].content[0].text, "Still working.");
}

// Go: TestAgent_UnexpectedStopReasonFailsWithoutRepeating
#[tokio::test]
async fn unexpected_stop_reason_fails_without_repeating() {
    let called = Arc::new(AtomicBool::new(false));
    let prov = FakeProvider::new(vec![
        stopped(
            vec![
                ContentBlock::text("Partial response."),
                ContentBlock::tool_use("call_1", "mutate", Input::new()),
            ],
            "new_provider_reason",
        ),
        text("Follow-up response."),
    ]);
    let agent = test_agent(
        prov.clone(),
        vec![Arc::new(RecordingTool {
            name: "mutate",
            called: called.clone(),
        })],
    );
    let err = agent.send(&Ctx::background(), "hi").await.unwrap_err();
    assert!(matches!(err.error, Error::UnexpectedStopReason { .. }));
    assert_eq!(
        err.to_string(),
        "unexpected provider stop reason \"new_provider_reason\" from fake"
    );
    assert_eq!(err.text, "Partial response.");
    assert_eq!(prov.calls().len(), 1);
    assert!(!called.load(Ordering::SeqCst));
    assert_paired(&agent.transcript());

    let follow_up = agent
        .send(&Ctx::background(), "safe follow-up")
        .await
        .unwrap();
    assert_eq!(follow_up, "Follow-up response.");
    assert_paired(&agent.transcript());
}

// Go: TestAgent_ContextWindowExceededReturnsPartialText
#[tokio::test]
async fn context_window_exceeded_returns_partial_text() {
    let called = Arc::new(AtomicBool::new(false));
    let prov = FakeProvider::new(vec![stopped(
        vec![
            ContentBlock::text("Partial response."),
            ContentBlock::tool_use("call_1", "mutate", Input::new()),
        ],
        "model_context_window_exceeded",
    )]);
    let agent = test_agent(
        prov.clone(),
        vec![Arc::new(RecordingTool {
            name: "mutate",
            called: called.clone(),
        })],
    );
    let err = agent.send(&Ctx::background(), "hi").await.unwrap_err();
    assert!(matches!(err.error, Error::ContextWindowExceeded));
    assert_eq!(
        err.to_string(),
        "response truncated: model context window exceeded"
    );
    assert_eq!(err.text, "Partial response.");
    assert_eq!(prov.calls().len(), 1);
    assert!(!called.load(Ordering::SeqCst));
    assert_paired(&agent.transcript());
}

// Go: TestAgent_MaxTokensWithToolCallsStillRunsTools
#[tokio::test]
async fn max_tokens_with_tool_calls_still_runs_tools() {
    let prov = FakeProvider::new(vec![
        stopped(
            vec![ContentBlock::tool_use(
                "call_1",
                "echo",
                input(json!({"text": "pong"})),
            )],
            "max_tokens",
        ),
        text("done"),
    ]);
    let agent = test_agent(prov, vec![Arc::new(EchoTool)]);
    let out = agent.send(&Ctx::background(), "ping").await.unwrap();
    assert_eq!(out, "done");
    assert_paired(&agent.transcript());
}

fn echo_script() -> Arc<FakeProvider> {
    FakeProvider::new(vec![
        tool_use("call_1", "echo", input(json!({"text": "pong"}))),
        text("done"),
    ])
}

// Go: TestAgent_ApprovalAllowsTool
#[tokio::test]
async fn approval_allows_tool() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let mut cfg = Config::new(echo_script(), "test-model");
    cfg.tools = registry(vec![Arc::new(EchoTool)]);
    cfg.requires_approval = Some(require_approval());
    cfg.approve = Some(Arc::new(move |tcx, request| {
        sink.lock().unwrap().push((tcx.call.tool_use_id, request));
        Box::pin(async { Ok(true) })
    }));
    let agent = Agent::new(cfg);
    assert_eq!(
        agent.send(&Ctx::background(), "ping").await.unwrap(),
        "done"
    );
    assert_paired(&agent.transcript());
    assert_eq!(agent.transcript()[2].content[0].content, "pong");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "call_1");
    assert_eq!(seen[0].1.tool_name, "echo");
    assert_eq!(seen[0].1.args, input(json!({"text": "pong"})));
}

// Go: TestAgent_ApprovalDenialBecomesToolError
#[tokio::test]
async fn approval_denial_becomes_tool_error() {
    let called = Arc::new(AtomicBool::new(false));
    let mut cfg = Config::new(echo_script(), "test-model");
    cfg.tools = registry(vec![Arc::new(RecordingTool {
        name: "echo",
        called: called.clone(),
    })]);
    cfg.requires_approval = Some(require_approval());
    cfg.approve = Some(Arc::new(|_, _| Box::pin(async { Ok(false) })));
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "ping").await.unwrap();
    let result = agent.transcript()[2].content[0].clone();
    assert!(result.is_error);
    assert_eq!(result.content, "user denied this tool call");
    assert!(!called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn approval_error_becomes_tool_error() {
    let mut cfg = Config::new(echo_script(), "test-model");
    cfg.tools = registry(vec![Arc::new(EchoTool)]);
    cfg.requires_approval = Some(require_approval());
    cfg.approve = Some(Arc::new(|_, _| {
        Box::pin(async { Err("prompt closed".to_string()) })
    }));
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "ping").await.unwrap();
    let result = agent.transcript()[2].content[0].clone();
    assert!(result.is_error);
    assert_eq!(result.content, "approval error: prompt closed");
}

// Go: TestAgent_NonMatchingApprovalRunsWithoutPrompt
#[tokio::test]
async fn non_matching_approval_runs_without_prompt() {
    let asked = Arc::new(AtomicBool::new(false));
    let flag = asked.clone();
    let mut cfg = Config::new(echo_script(), "test-model");
    cfg.tools = registry(vec![Arc::new(EchoTool)]);
    cfg.requires_approval = Some(Arc::new(|_, _| false));
    cfg.approve = Some(Arc::new(move |_, _| {
        flag.store(true, Ordering::SeqCst);
        Box::pin(async { Ok(false) })
    }));
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "ping").await.unwrap();
    assert!(!asked.load(Ordering::SeqCst));
    let result = agent.transcript()[2].content[0].clone();
    assert!(!result.is_error);
    assert_eq!(result.content, "pong");
}

// Go: TestAgent_MissingApproverDeniesAskedTool
#[tokio::test]
async fn missing_approver_denies_asked_tool() {
    let mut cfg = Config::new(echo_script(), "test-model");
    cfg.tools = registry(vec![Arc::new(EchoTool)]);
    cfg.requires_approval = Some(require_approval());
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "ping").await.unwrap();
    let result = agent.transcript()[2].content[0].clone();
    assert!(result.is_error);
    assert_eq!(
        result.content,
        "tool approval required but no approver is configured"
    );
}

// Go: TestAgent_RunToolUsesApprovalAndDoesNotMutateTranscript
#[tokio::test]
async fn run_tool_uses_approval_and_does_not_mutate_transcript() {
    let approvals = Arc::new(AtomicUsize::new(0));
    let counter = approvals.clone();
    let (events, handler) = recorder();
    let mut cfg = Config::new(FakeProvider::new(vec![]), "test-model");
    cfg.tools = registry(vec![Arc::new(NamedTool("bash"))]);
    cfg.requires_approval = Some(require_approval());
    cfg.approve = Some(Arc::new(move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(true) })
    }));
    cfg.on_event = Some(handler);
    let agent = Agent::new(cfg);

    let (out, is_error) = agent
        .run_tool(
            &Ctx::background(),
            0,
            "bash",
            input(json!({"command": "date"})),
        )
        .await;
    assert!(!is_error);
    assert_eq!(out, "ok");
    assert_eq!(approvals.load(Ordering::SeqCst), 1);
    assert_eq!(agent.transcript().len(), 0);
    assert_eq!(
        events.lock().unwrap().iter().map(kind).collect::<Vec<_>>(),
        ["tool_call", "tool_result"]
    );

    let (out, is_error) = agent
        .run_tool(&Ctx::background(), 0, "nope", Input::new())
        .await;
    assert!(is_error);
    assert_eq!(out, "unknown tool: nope");
}

// Go: TestAgent_RunToolCapsReturnedOutput
#[tokio::test]
async fn run_tool_caps_returned_output() {
    let mut cfg = Config::new(FakeProvider::new(vec![]), "test-model");
    cfg.tools = registry(vec![Arc::new(EchoTool)]);
    let agent = Agent::new(cfg);
    let big = "x".repeat(MAX_TOOL_RESULT_CONTENT_BYTES + 1);
    let (out, is_error) = agent
        .run_tool(&Ctx::background(), 0, "echo", input(json!({"text": big})))
        .await;
    assert!(!is_error);
    assert!(out.len() <= MAX_TOOL_RESULT_CONTENT_BYTES);
    assert_truncation_marker(&out, MAX_TOOL_RESULT_CONTENT_BYTES + 1, 1);
}

// Go: TestAgent_AccumulatesUsage
#[tokio::test]
async fn accumulates_usage() {
    let mut response = text("one");
    response.usage = usage(1, 2, 3, 4);
    let agent = test_agent(FakeProvider::new(vec![response]), vec![]);
    agent.send(&Ctx::background(), "hi").await.unwrap();
    assert_eq!(agent.usage(), usage(1, 2, 3, 4));
}

// Go: TestAgent_AccumulatesCompactionAndAnswerUsageExactlyOnce
#[tokio::test]
async fn accumulates_compaction_and_answer_usage_exactly_once() {
    let mut summary = text("summary");
    summary.usage = usage(10, 20, 30, 40);
    let mut answer = text("answer");
    answer.usage = usage(1, 2, 3, 4);
    let prov = FakeProvider::new(vec![summary, answer]);
    let mut cfg = Config::new(prov.clone(), "test-model");
    cfg.messages = long_transcript();
    cfg.compactor = Some(Arc::new(Summarizer {
        provider: prov.clone(),
        model: "test-model".into(),
        trigger_tokens: 1,
        keep_recent: 2,
    }));
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "continue").await.unwrap();
    assert_eq!(agent.usage(), usage(11, 22, 33, 44));
    assert_eq!(prov.calls().len(), 2);
    // The compacted transcript replaced the original one.
    assert!(agent.transcript()[0].content[0]
        .text
        .starts_with(compact::SUMMARY_PREAMBLE));
}

// Go: TestAgent_CountsUsageFromUnusableCompactionResponse
#[tokio::test]
async fn counts_usage_from_unusable_compaction_response() {
    let mut response = text("");
    response.usage = usage(7, 1, 0, 0);
    let prov = FakeProvider::new(vec![response]);
    let mut cfg = Config::new(prov.clone(), "test-model");
    cfg.messages = long_transcript()[..2].to_vec();
    cfg.compactor = Some(Arc::new(Summarizer {
        provider: prov,
        model: "test-model".into(),
        trigger_tokens: 1,
        keep_recent: 1,
    }));
    let agent = Agent::new(cfg);
    let err = agent
        .send(&Ctx::background(), "continue")
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "compact transcript: summarization returned no text"
    );
    assert_eq!(agent.usage(), usage(7, 1, 0, 0));
}

// Go: TestAgent_RestoresAndContinuesUsage
#[tokio::test]
async fn restores_and_continues_usage() {
    let mut response = text("next");
    response.usage = usage(1, 2, 3, 4);
    let mut cfg = Config::new(FakeProvider::new(vec![response]), "test-model");
    cfg.usage = usage(10, 20, 30, 40);
    let agent = Agent::new(cfg);
    assert_eq!(agent.usage(), usage(10, 20, 30, 40));
    agent.send(&Ctx::background(), "hi").await.unwrap();
    assert_eq!(agent.usage(), usage(11, 22, 33, 44));
}

// Go: TestAgent_ClearResetsUsage
#[test]
fn clear_resets_usage() {
    let mut cfg = Config::new(FakeProvider::new(vec![]), "");
    cfg.usage = usage(10, 20, 30, 40);
    cfg.messages = vec![Message::user_text("old")];
    let agent = Agent::new(cfg);
    agent.clear();
    assert!(agent.transcript().is_empty());
    assert_eq!(agent.usage(), Usage::default());
}

// Go: TestAgent_CancelledProviderReturnsContextCanceled
#[tokio::test]
async fn cancelled_provider_returns_context_canceled() {
    let agent = test_agent(Arc::new(CancelProvider), vec![]);
    let ctx = Ctx::background().with_cancel();
    ctx.cancel();
    let err = agent.send(&ctx, "hi").await.unwrap_err();
    assert!(err.error.is_canceled());
    assert_eq!(err.error.context(), Some(CtxError::Canceled));
}

// Go: TestAgent_CancelledToolCommitsRecoverableToolResult
#[tokio::test]
async fn cancelled_tool_commits_recoverable_tool_result() {
    let started = Latch::new();
    let prov = Arc::new(CancelAfterToolProvider::default());
    let agent = test_agent(
        prov.clone(),
        vec![Arc::new(BlockingTool {
            started: started.clone(),
        })],
    );
    let ctx = Ctx::background().with_cancel();
    let done = spawn_send(&agent, &ctx, "run tool");
    started.wait().await;
    ctx.cancel();
    let err = done.await.unwrap().unwrap_err();
    assert!(err.error.is_canceled());
    let transcript = agent.transcript();
    assert_paired(&transcript);
    assert_eq!(transcript.len(), 3);
    let result = &transcript[2].content[0];
    assert_eq!(result.kind, "tool_result");
    assert!(result.is_error);
    assert_eq!(result.content, "error: context canceled\npartial output");
    assert_eq!(prov.calls.load(Ordering::SeqCst), 1);
}

// Go: TestAgent_CancellationDoesNotPersistUnappliedSteering
#[tokio::test]
async fn cancellation_does_not_persist_unapplied_steering() {
    let (started, release) = (Latch::new(), Latch::new());
    let prov = FakeProvider::new(vec![tool_response(vec![tool_use_block("call_1", "block")])]);
    let (events, handler) = recorder();
    let mut cfg = Config::new(prov, "test-model");
    cfg.tools = registry(vec![Arc::new(SteeringBlockingTool {
        started: started.clone(),
        release,
    })]);
    cfg.on_event = Some(handler);
    let agent = Arc::new(Agent::new(cfg));
    let ctx = Ctx::background().with_cancel();
    let done = spawn_send(&agent, &ctx, "start");
    started.wait().await;
    assert!(agent.steer("unapplied"));
    ctx.cancel();
    let err = done.await.unwrap().unwrap_err();
    assert!(err.error.is_canceled());
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .all(|e| !matches!(e, Event::SteeringApplied(_))));
    let transcript = agent.transcript();
    assert_paired(&transcript);
    assert_eq!(transcript[2].content.len(), 1);
    assert_eq!(transcript[2].content[0].kind, "tool_result");
}

// Go: TestAgent_CompactorRunsBeforeProvider
#[tokio::test]
async fn compactor_runs_before_provider() {
    let compactor = Arc::new(CountingCompactor::default());
    let mut cfg = Config::new(FakeProvider::new(vec![text("ok")]), "test-model");
    cfg.compactor = Some(compactor.clone());
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "hi").await.unwrap();
    assert_eq!(compactor.prompt_tokens.lock().unwrap().len(), 1);
}

// Go: TestCompactorReceivesReportedPromptSize
#[tokio::test]
async fn compactor_receives_reported_prompt_size() {
    let mut first = text("one");
    first.usage = usage(100, 0, 900, 9000);
    let compactor = Arc::new(CountingCompactor::default());
    let mut cfg = Config::new(FakeProvider::new(vec![first, text("two")]), "m");
    cfg.compactor = Some(compactor.clone());
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "first").await.unwrap();
    agent.send(&Ctx::background(), "second").await.unwrap();
    assert_eq!(*compactor.prompt_tokens.lock().unwrap(), vec![0, 10000]);
}

// Go: TestPromptTokensIsIndependentOfCaching
#[test]
fn prompt_tokens_is_independent_of_caching() {
    for u in [
        usage(10000, 0, 0, 0),
        usage(100, 0, 0, 9900),
        usage(100, 0, 9900, 0),
    ] {
        assert_eq!(u.prompt_tokens(), 10000);
    }
}

// Go: TestToolUseStopWithoutToolCallFailsAfterOneCall
#[tokio::test]
async fn tool_use_stop_without_tool_call_fails_after_one_call() {
    let prov = FakeProvider::new(vec![
        stopped(vec![ContentBlock::text("I'll read that file.")], "tool_use"),
        text("should never be reached"),
    ]);
    let mut cfg = Config::new(prov.clone(), "m");
    cfg.max_turns = 20;
    let agent = Agent::new(cfg);
    let err = agent
        .send(&Ctx::background(), "read main.go")
        .await
        .unwrap_err();
    assert!(matches!(err.error, Error::MissingToolCall { .. }));
    assert_eq!(
        err.to_string(),
        "provider stopped for a tool call but sent none (from fake)"
    );
    assert_eq!(prov.calls().len(), 1);
    assert_eq!(err.text, "I'll read that file.");
    let transcript = agent.transcript();
    let last = transcript.last().unwrap();
    assert_eq!(last.role, Role::Assistant);
    assert_eq!(last.content[0].text, "I'll read that file.");
}

// Go: TestToolUseStopWithToolCallStillRuns
#[tokio::test]
async fn tool_use_stop_with_tool_call_still_runs() {
    let prov = FakeProvider::new(vec![tool_use("t1", "echo", Input::new()), text("done")]);
    let agent = test_agent(prov.clone(), vec![Arc::new(EchoTool)]);
    agent.send(&Ctx::background(), "go").await.unwrap();
    assert_eq!(prov.calls().len(), 2);
}

// Go: TestToolCannotMutateTheTranscript
#[tokio::test]
async fn tool_cannot_mutate_the_transcript() {
    let original = input(json!({"opts": {"path": "real.go"}, "paths": ["a.go", "b.go"]}));
    let prov = FakeProvider::new(vec![
        tool_use("t1", "mutate", original.clone()),
        text("done"),
    ]);
    let agent = test_agent(prov.clone(), vec![Arc::new(MutatingTool)]);
    agent.send(&Ctx::background(), "go").await.unwrap();
    let in_transcript = agent.transcript()[1].content[0].input.clone();
    assert_eq!(in_transcript, Some(original.clone()));
    // The same must hold for what the next provider request carried.
    assert_eq!(prov.calls()[1].messages[1].content[0].input, Some(original));
}

// Go: TestTranscriptCopyIsIsolated
#[tokio::test]
async fn transcript_copy_is_isolated() {
    let raw = serde_json::value::RawValue::from_string("{\"keep\":1}".to_string()).unwrap();
    let block = ContentBlock {
        kind: "tool_use".into(),
        id: "t1".into(),
        name: "echo".into(),
        input: Some(input(json!({"opts": {"k": "v"}}))),
        raw: Some(raw),
        source: Some(neo_llm::ImageSource {
            kind: "base64".into(),
            media_type: "image/png".into(),
            data: "abc".into(),
        }),
        ..Default::default()
    };
    let prov = FakeProvider::new(vec![tool_response(vec![block.clone()]), text("done")]);
    let agent = test_agent(prov, vec![Arc::new(EchoTool)]);
    agent.send(&Ctx::background(), "go").await.unwrap();

    // Mutate everything mutable in the returned copy.
    let mut copy = agent.transcript();
    let target = &mut copy[1].content[0];
    target.input = Some(input(json!({"opts": {"k": "CLOBBERED"}})));
    target.raw = None;
    if let Some(source) = target.source.as_mut() {
        source.data = "CLOBBERED".into();
    }
    assert_eq!(agent.transcript()[1].content[0], block);
}

// Go: TestEventArgsAreIsolated
#[tokio::test]
async fn event_args_are_isolated() {
    let original = input(json!({"opts": {"k": "v"}}));
    let prov = FakeProvider::new(vec![tool_use("a", "echo", original.clone()), text("done")]);
    let mut cfg = Config::new(prov, "m");
    cfg.tools = registry(vec![Arc::new(EchoTool)]);
    // A consumer mutating what it was handed must not reach the transcript.
    cfg.on_event = Some(Arc::new(|event| {
        if let Event::ToolCall(mut call) = event {
            call.args.insert("opts".into(), json!("CLOBBERED"));
        }
    }));
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "go").await.unwrap();
    assert_eq!(agent.transcript()[1].content[0].input, Some(original));
}

// ---- parallel_test.go ------------------------------------------------------

fn parallel_response(tool: &str, count: u8) -> Arc<FakeProvider> {
    let content = (0..count)
        .map(|i| tool_use_block(&char::from(b'a' + i).to_string(), tool))
        .collect();
    FakeProvider::new(vec![tool_response(content), text("done")])
}

// Go: TestAgent_ParallelApprovalMatchingRunsExactlyOnce
#[tokio::test]
async fn parallel_approval_matching_runs_exactly_once() {
    let matches = Arc::new(AtomicUsize::new(0));
    let counter = matches.clone();
    let mut cfg = Config::new(parallel_response("fast_parallel", 2), "test");
    cfg.tools = registry(vec![Arc::new(FastParallelTool)]);
    cfg.requires_approval = Some(Arc::new(move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        false
    }));
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "inspect").await.unwrap();
    assert_eq!(matches.load(Ordering::SeqCst), 2);
}

// Go: TestAgent_UnknownToolIsSerialBarrier
#[tokio::test]
async fn unknown_tool_is_serial_barrier() {
    let prov = FakeProvider::new(vec![
        tool_response(vec![
            tool_use_block("before_a", "fast_parallel"),
            tool_use_block("before_b", "fast_parallel"),
            tool_use_block("unknown", "missing"),
            tool_use_block("after_a", "fast_parallel"),
            tool_use_block("after_b", "fast_parallel"),
        ]),
        text("done"),
    ]);
    let (events, handler) = recorder();
    let mut cfg = Config::new(prov.clone(), "test");
    cfg.tools = registry(vec![Arc::new(FastParallelTool)]);
    cfg.on_event = Some(handler);
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "inspect").await.unwrap();
    let groups: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::ParallelStart { group_id, .. } => Some(group_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(groups, ["parallel-1", "parallel-2"]);
    let results = prov.calls()[1].messages[2].content.clone();
    assert_eq!(results.len(), 5);
    assert!(results[2].is_error);
    assert_eq!(results[2].content, "unknown tool: missing");
    assert_eq!(
        results
            .iter()
            .map(|r| r.tool_use_id.as_str())
            .collect::<Vec<_>>(),
        ["before_a", "before_b", "unknown", "after_a", "after_b"]
    );
}

// Go: TestAgent_TextBlockEndsParallelGroup
#[tokio::test]
async fn text_block_ends_parallel_group() {
    let prov = FakeProvider::new(vec![
        tool_response(vec![
            tool_use_block("call_a", "fast_parallel"),
            ContentBlock::text("between"),
            tool_use_block("call_b", "fast_parallel"),
        ]),
        text("done"),
    ]);
    let (events, handler) = recorder();
    let mut cfg = Config::new(prov, "test");
    cfg.tools = registry(vec![Arc::new(FastParallelTool)]);
    cfg.on_event = Some(handler);
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "inspect").await.unwrap();
    let kinds: Vec<&str> = events.lock().unwrap().iter().map(kind).collect();
    assert_eq!(
        kinds,
        [
            "tool_call",
            "tool_result",
            "assistant_commentary",
            "tool_call",
            "tool_result",
            "assistant_text",
            "done"
        ]
    );
}

#[derive(Default)]
struct BarrierState {
    parallel_running: usize,
    serial_done: bool,
    violated: bool,
}

struct BarrierParallelTool(Arc<Mutex<BarrierState>>);

impl Tool for BarrierParallelTool {
    fn name(&self) -> String {
        "barrier_parallel".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("barrier_parallel")
    }
    fn parallel_safe(&self, _: &Input) -> bool {
        true
    }
    fn run<'a>(&'a self, _: &'a ToolCtx, input: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let after = input.get("phase").and_then(|v| v.as_str()) == Some("after");
            {
                let mut state = self.0.lock().unwrap();
                if after && !state.serial_done {
                    state.violated = true;
                }
                state.parallel_running += 1;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.0.lock().unwrap().parallel_running -= 1;
            Ok("ok".to_string())
        })
    }
}

struct BarrierSerialTool(Arc<Mutex<BarrierState>>);

impl Tool for BarrierSerialTool {
    fn name(&self) -> String {
        "barrier_serial".into()
    }
    fn spec(&self) -> ToolSpec {
        spec("barrier_serial")
    }
    fn run<'a>(&'a self, _: &'a ToolCtx, _: Input) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            if state.parallel_running != 0 {
                state.violated = true;
            }
            state.serial_done = true;
            Ok("ok".to_string())
        })
    }
}

// Go: TestAgent_SerialToolIsBarrierBetweenParallelGroups
#[tokio::test]
async fn serial_tool_is_barrier_between_parallel_groups() {
    let state = Arc::new(Mutex::new(BarrierState::default()));
    let phase = |id: &str, phase: &str| {
        ContentBlock::tool_use(id, "barrier_parallel", input(json!({"phase": phase})))
    };
    let prov = FakeProvider::new(vec![
        tool_response(vec![
            phase("before_a", "before"),
            phase("before_b", "before"),
            tool_use_block("serial", "barrier_serial"),
            phase("after_a", "after"),
            phase("after_b", "after"),
        ]),
        text("done"),
    ]);
    let agent = test_agent(
        prov,
        vec![
            Arc::new(BarrierParallelTool(state.clone())),
            Arc::new(BarrierSerialTool(state.clone())),
        ],
    );
    agent.send(&Ctx::background(), "inspect").await.unwrap();
    let state = state.lock().unwrap();
    assert!(state.serial_done);
    assert!(!state.violated);
}

// Go: TestAgent_EventCallbackIsSerializedDuringParallelExecution
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn event_callback_is_serialized_during_parallel_execution() {
    let active = Arc::new(AtomicUsize::new(0));
    let concurrent = Arc::new(AtomicBool::new(false));
    let (a, c) = (active.clone(), concurrent.clone());
    let mut cfg = Config::new(parallel_response("fast_parallel", 8), "test");
    cfg.tools = registry(vec![Arc::new(FastParallelTool)]);
    cfg.on_event = Some(Arc::new(move |_| {
        if a.fetch_add(1, Ordering::SeqCst) != 0 {
            c.store(true, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(1));
        a.fetch_sub(1, Ordering::SeqCst);
    }));
    let agent = Agent::new(cfg);
    agent.send(&Ctx::background(), "inspect").await.unwrap();
    assert!(!concurrent.load(Ordering::SeqCst));
}

#[test]
fn stop_reasons_are_classified() {
    for (reason, want) in [
        ("", StopReason::EndTurn),
        ("end_turn", StopReason::EndTurn),
        ("stop_sequence", StopReason::EndTurn),
        ("tool_use", StopReason::ToolUse),
        ("max_tokens", StopReason::MaxTokens),
        ("refusal", StopReason::Refusal),
        ("pause_turn", StopReason::PauseTurn),
        (
            "model_context_window_exceeded",
            StopReason::ContextWindowExceeded,
        ),
        ("anything_else", StopReason::Unknown),
    ] {
        assert_eq!(StopReason::parse(reason), want, "{reason}");
    }
}
