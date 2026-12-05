//! The agent loop. Port of `internal/agent`.
//!
//! The loop is policy-free and provider-neutral: it keeps the transcript,
//! calls the provider, runs the tools a response asks for and feeds their
//! results back until the model stops. Configuration, sessions, the UI and
//! anything specific to one provider live elsewhere and reach the loop only
//! through [`Config`].

mod event;
mod image;
mod tool_result;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use neo_base::{logx, BoxFuture, Ctx};
use neo_llm::{
    BlockKind, ContentBlock, Input, Message, Provider, Request, Role, SystemBlock, Usage,
};
use neo_tools::{CallMetadata, Registry, Tool, ToolCtx};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::compact::{Compaction, Compactor, NoCompaction};

pub use event::{Error, Event, ToolCall, ToolCallRef, TurnError};
pub use tool_result::MAX_TOOL_RESULT_CONTENT_BYTES;

/// A high safety fuse for runaway tool loops, not a normal work budget. Coding
/// tasks can legitimately need many model/tool cycles; the model should usually
/// stop because it is done, not because neo reached this.
pub const DEFAULT_MAX_TURNS: usize = 500;

pub const DEFAULT_MAX_PARALLEL_TOOLS: usize = 8;

const SKIPPED_CANCELED: &str = "skipped because the active turn was canceled";
const SKIPPED_STEERED: &str = "skipped because the user steered the active turn";

/// A tool call waiting for the user's decision.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub tool_name: String,
    pub args: Input,
}

pub type EventHandler = Arc<dyn Fn(Event) + Send + Sync>;
/// Decides whether a call must be approved before it runs.
pub type RequiresApproval = Arc<dyn Fn(&str, &Input) -> bool + Send + Sync>;
/// Asks the user. `Ok(false)` is a denial; `Err` is reported to the model as
/// `approval error: <message>`.
pub type Approver =
    Arc<dyn Fn(ToolCtx, ApprovalRequest) -> BoxFuture<'static, Result<bool, String>> + Send + Sync>;

pub struct Config {
    pub model: String,
    /// The flattened system prompt. `system_blocks`, when set, carries the same
    /// prompt as ordered segments so the provider can place cache breakpoints;
    /// the loop passes both and providers use whichever they support.
    pub system: String,
    pub system_blocks: Vec<SystemBlock>,
    pub provider: Arc<dyn Provider>,
    pub tools: Registry,
    /// `None` never compacts.
    pub compactor: Option<Arc<dyn Compactor>>,
    pub requires_approval: Option<RequiresApproval>,
    pub approve: Option<Approver>,
    /// 0 means [`DEFAULT_MAX_TURNS`].
    pub max_turns: usize,
    /// 0 means [`DEFAULT_MAX_PARALLEL_TOOLS`].
    pub max_parallel_tools: usize,
    pub on_event: Option<EventHandler>,
    /// A transcript to continue from.
    pub messages: Vec<Message>,
    /// Usage already spent on that transcript.
    pub usage: Usage,
}

impl Config {
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Config {
            model: model.into(),
            system: String::new(),
            system_blocks: Vec::new(),
            provider,
            tools: Registry::default(),
            compactor: None,
            requires_approval: None,
            approve: None,
            max_turns: 0,
            max_parallel_tools: 0,
            on_event: None,
            messages: Vec::new(),
            usage: Usage::default(),
        }
    }
}

/// One user turn.
#[derive(Debug, Clone, Default)]
pub struct Prompt {
    /// The text sent to the provider.
    pub text: String,
    /// A shorter user-visible value kept for transcript replay, session titles
    /// and local search. Empty keeps the prompt text visible.
    pub display_text: String,
    /// Images placed before the text, which is how vision models expect a
    /// "here is an image, now my question" message. Paths that cannot be read
    /// are skipped with an inline note rather than aborting the turn.
    pub image_paths: Vec<PathBuf>,
    /// Tags the work this turn starts (see `ToolCtx::conversation_generation`).
    pub conversation_generation: u64,
}

impl Prompt {
    pub fn text(text: impl Into<String>) -> Self {
        Prompt {
            text: text.into(),
            ..Default::default()
        }
    }
}

#[derive(Clone)]
struct Backend {
    provider: Arc<dyn Provider>,
    model: String,
    compactor: Arc<dyn Compactor>,
}

#[derive(Default)]
struct Hooks {
    on_event: Option<EventHandler>,
    approve: Option<Approver>,
}

#[derive(Default)]
struct State {
    messages: Vec<Message>,
    usage: Usage,
    /// The full prompt size the provider reported for the last request, used
    /// to decide when to compact.
    prompt_tokens: u64,
    group_seq: u64,
}

#[derive(Default)]
struct Steering {
    active: bool,
    pending: Vec<String>,
}

pub struct Agent {
    system: String,
    system_blocks: Vec<SystemBlock>,
    tools: Registry,
    requires_approval: Option<RequiresApproval>,
    max_turns: usize,
    max_parallel_tools: usize,
    backend: RwLock<Backend>,
    hooks: RwLock<Hooks>,
    state: Mutex<State>,
    steering: Mutex<Steering>,
}

/// A provider stop reason, as the loop understands it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    /// "end_turn", "stop_sequence" or no reason at all.
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal,
    PauseTurn,
    ContextWindowExceeded,
    Unknown,
}

impl StopReason {
    fn parse(reason: &str) -> Self {
        match reason {
            "" | "end_turn" | "stop_sequence" => StopReason::EndTurn,
            "tool_use" => StopReason::ToolUse,
            "max_tokens" => StopReason::MaxTokens,
            "refusal" => StopReason::Refusal,
            "pause_turn" => StopReason::PauseTurn,
            "model_context_window_exceeded" => StopReason::ContextWindowExceeded,
            _ => StopReason::Unknown,
        }
    }
}

/// What running one tool call produced.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolOutcome {
    Success(String),
    Failure(String),
}

impl ToolOutcome {
    fn canceled() -> Self {
        ToolOutcome::Failure(SKIPPED_CANCELED.to_string())
    }

    fn capped(self) -> Self {
        match self {
            ToolOutcome::Success(text) => {
                ToolOutcome::Success(tool_result::cap_tool_result_content(text))
            }
            ToolOutcome::Failure(text) => {
                ToolOutcome::Failure(tool_result::cap_tool_result_content(text))
            }
        }
    }

    fn into_parts(self) -> (String, bool) {
        match self {
            ToolOutcome::Success(text) => (text, false),
            ToolOutcome::Failure(text) => (text, true),
        }
    }
}

/// The result of looking a call up in the registry, decided on the task that
/// drives the turn so approval matching happens exactly once per call.
enum Lookup {
    Unknown,
    Found {
        tool: Arc<dyn Tool>,
        approval_required: bool,
    },
}

struct PreparedCall {
    block: ContentBlock,
    lookup: Lookup,
}

impl PreparedCall {
    /// Whether the call can run without the coordinator: the tool exists and
    /// nobody has to approve it.
    fn runnable(&self) -> Option<&Arc<dyn Tool>> {
        match &self.lookup {
            Lookup::Found {
                tool,
                approval_required: false,
            } => Some(tool),
            Lookup::Found {
                approval_required: true,
                ..
            }
            | Lookup::Unknown => None,
        }
    }

    fn approval_required(&self) -> bool {
        matches!(
            self.lookup,
            Lookup::Found {
                approval_required: true,
                ..
            }
        )
    }
}

/// Why tool execution stops before the response's calls are exhausted.
enum Stop {
    Canceled,
    Steered(Vec<String>),
}

impl Stop {
    fn reason(&self) -> &'static str {
        match self {
            Stop::Canceled => SKIPPED_CANCELED,
            Stop::Steered(_) => SKIPPED_STEERED,
        }
    }

    fn into_steering(self) -> Vec<String> {
        match self {
            Stop::Canceled => Vec::new(),
            Stop::Steered(pending) => pending,
        }
    }
}

/// How the steering inbox answered when the loop was about to finish.
enum Inbox {
    /// Nothing was pending; the inbox is now closed so a late instruction
    /// cannot be accepted after the loop decided to finish.
    Closed,
    Pending(Vec<String>),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Agent {
    pub fn new(cfg: Config) -> Self {
        let compactor: Arc<dyn Compactor> = cfg.compactor.unwrap_or_else(|| Arc::new(NoCompaction));
        Agent {
            system: cfg.system,
            system_blocks: cfg.system_blocks,
            tools: cfg.tools,
            requires_approval: cfg.requires_approval,
            max_turns: if cfg.max_turns == 0 {
                DEFAULT_MAX_TURNS
            } else {
                cfg.max_turns
            },
            max_parallel_tools: if cfg.max_parallel_tools == 0 {
                DEFAULT_MAX_PARALLEL_TOOLS
            } else {
                cfg.max_parallel_tools
            },
            backend: RwLock::new(Backend {
                provider: cfg.provider,
                model: cfg.model,
                compactor,
            }),
            hooks: RwLock::new(Hooks {
                on_event: cfg.on_event,
                approve: cfg.approve,
            }),
            state: Mutex::new(State {
                messages: cfg.messages,
                usage: cfg.usage,
                prompt_tokens: 0,
                group_seq: 0,
            }),
            steering: Mutex::new(Steering::default()),
        }
    }

    fn emit(&self, event: Event) {
        let handler = self
            .hooks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .on_event
            .clone();
        if let Some(handler) = handler {
            handler(event);
        }
    }

    /// Replace the event callback. Useful when the consumer is not constructed
    /// until after the agent.
    pub fn set_event_handler(&self, handler: Option<EventHandler>) {
        self.hooks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .on_event = handler;
    }

    pub fn set_approver(&self, approver: Option<Approver>) {
        self.hooks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .approve = approver;
    }

    /// A copy of the transcript.
    pub fn transcript(&self) -> Vec<Message> {
        lock(&self.state).messages.clone()
    }

    pub fn max_turns(&self) -> usize {
        self.max_turns
    }

    pub fn model(&self) -> String {
        self.backend().model
    }

    /// A consistent `(provider name, model)` pair for display and session
    /// persistence.
    pub fn backend_names(&self) -> (String, String) {
        let backend = self.backend();
        (backend.provider.name(), backend.model)
    }

    pub fn set_model(&self, model: &str) {
        let model = model.trim();
        if model.is_empty() {
            return;
        }
        self.backend
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .model = model.to_string();
    }

    /// Change the provider, model and compactor as one unit, so no reader can
    /// observe a half-switched backend. A `None` compactor never compacts.
    pub fn set_backend(
        &self,
        provider: Arc<dyn Provider>,
        model: &str,
        compactor: Option<Arc<dyn Compactor>>,
    ) -> Result<(), BackendError> {
        let model = model.trim();
        if model.is_empty() {
            return Err(BackendError::ModelRequired);
        }
        let next = Backend {
            provider,
            model: model.to_string(),
            compactor: compactor.unwrap_or_else(|| Arc::new(NoCompaction)),
        };
        *self.backend.write().unwrap_or_else(PoisonError::into_inner) = next;
        Ok(())
    }

    fn backend(&self) -> Backend {
        self.backend
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Forget the transcript and its usage.
    pub fn clear(&self) {
        let mut state = lock(&self.state);
        state.messages.clear();
        state.usage = Usage::default();
        state.prompt_tokens = 0;
    }

    pub fn usage(&self) -> Usage {
        lock(&self.state).usage
    }

    /// Run a tool directly through the same approval path used for
    /// model-requested calls. Emits the normal call/result events but does not
    /// touch the transcript. Returns the (capped) output and whether it is an
    /// error.
    pub async fn run_tool(
        &self,
        ctx: &Ctx,
        conversation_generation: u64,
        name: &str,
        input: Input,
    ) -> (String, bool) {
        let call = ToolCall {
            name: name.to_string(),
            args: input.clone(),
            ..Default::default()
        };
        self.emit(Event::ToolCall(call.clone()));
        let prepared = self.prepare_tool(ContentBlock::tool_use("", name, input));
        let tcx = ToolCtx {
            ctx: ctx.clone(),
            call: CallMetadata::default(),
            conversation_generation,
        };
        let (text, is_error) = self
            .run_prepared(tcx, &prepared)
            .await
            .capped()
            .into_parts();
        self.emit(Event::ToolResult {
            call,
            text: text.clone(),
            is_error,
        });
        (text, is_error)
    }

    /// Send a plain-text user turn and run the loop until the model stops.
    /// Returns the trimmed, newline-joined text of every assistant response in
    /// the turn.
    pub async fn send(&self, ctx: &Ctx, text: &str) -> Result<String, TurnError> {
        self.send_prompt(ctx, Prompt::text(text)).await
    }

    /// Send a user turn that may carry images and a display text.
    pub async fn send_prompt(&self, ctx: &Ctx, prompt: Prompt) -> Result<String, TurnError> {
        let mut content = Vec::new();
        let mut skipped = Vec::new();
        for path in &prompt.image_paths {
            match image::image_block(path) {
                Ok(block) => content.push(block),
                Err(err) => skipped.push(format!("{} ({err})", path.display())),
            }
        }
        let mut text = prompt.text.clone();
        if !skipped.is_empty() {
            text = format!("{text}\n\n[could not attach: {}]", skipped.join("; "))
                .trim()
                .to_string();
        }
        if !text.is_empty() {
            content.push(ContentBlock::text(text.clone()));
        }
        if content.is_empty() {
            return Ok(String::new());
        }

        self.begin_steering();
        let _steering = SteeringGuard(self);
        let mut visible = prompt.display_text.trim();
        if visible == prompt.text.trim() {
            visible = "";
        }
        let messages_before = {
            let mut state = lock(&self.state);
            let before = state.messages.len();
            state.messages.push(Message {
                role: Role::User,
                content,
                display_text: visible.to_string(),
            });
            before
        };
        logx::debug(
            "agent turn queued",
            &[
                ("model", json!(self.backend().model)),
                ("messages_before", json!(messages_before)),
                ("images", json!(prompt.image_paths.len())),
                ("text", json!(logx::safe_string(&text, 240))),
            ],
        );
        self.run(ctx, prompt.conversation_generation).await
    }

    /// Add a user instruction to the active turn. The loop consumes it only
    /// after the current provider response and any requested tools have
    /// completed, preserving tool_use/tool_result pairing in the transcript.
    /// Returns false when no turn is active or the text is blank.
    pub fn steer(&self, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() {
            return false;
        }
        let mut steering = lock(&self.steering);
        if !steering.active {
            return false;
        }
        steering.pending.push(text.to_string());
        true
    }

    fn begin_steering(&self) {
        let mut steering = lock(&self.steering);
        steering.active = true;
        steering.pending.clear();
    }

    fn end_steering(&self) {
        let mut steering = lock(&self.steering);
        steering.active = false;
        steering.pending.clear();
    }

    /// Drain pending instructions, leaving the inbox open.
    fn take_steering(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.steering).pending)
    }

    /// Drain pending instructions, atomically closing the inbox when there
    /// are none.
    fn take_steering_or_close(&self) -> Inbox {
        let mut steering = lock(&self.steering);
        if steering.pending.is_empty() {
            steering.active = false;
            return Inbox::Closed;
        }
        Inbox::Pending(std::mem::take(&mut steering.pending))
    }

    fn fail(&self, turn: usize, what: &str, text: &str, error: Error) -> TurnError {
        logx::debug(
            what,
            &[("turn", json!(turn)), ("error", json!(error.to_string()))],
        );
        self.emit(Event::Error(error.clone()));
        TurnError {
            text: text.trim().to_string(),
            error,
        }
    }

    async fn run(&self, ctx: &Ctx, generation: u64) -> Result<String, TurnError> {
        let mut final_text = String::new();
        for turn in 1..=self.max_turns {
            let backend = self.backend();
            let provider_name = backend.provider.name();
            let (snapshot, prompt_tokens) = {
                let state = lock(&self.state);
                (state.messages.clone(), state.prompt_tokens)
            };
            logx::debug(
                "agent turn start",
                &[
                    ("turn", json!(turn)),
                    ("max_turns", json!(self.max_turns)),
                    ("messages", json!(snapshot.len())),
                    ("provider", json!(provider_name)),
                    ("model", json!(backend.model)),
                ],
            );

            let messages = match backend
                .compactor
                .compact(ctx, &snapshot, prompt_tokens)
                .await
            {
                Ok(Compaction::Unchanged) => snapshot,
                Ok(Compaction::Replaced { messages, usage }) => {
                    let mut state = lock(&self.state);
                    state.usage = state.usage.plus(usage);
                    state.messages.clone_from(&messages);
                    messages
                }
                Err(err) => {
                    {
                        let mut state = lock(&self.state);
                        state.usage = state.usage.plus(err.usage);
                    }
                    return Err(self.fail(
                        turn,
                        "agent compaction error",
                        "",
                        Error::Compaction(err),
                    ));
                }
            };

            let request = Request {
                model: backend.model.clone(),
                system: self.system.clone(),
                system_blocks: self.system_blocks.clone(),
                messages,
                tools: self.tools.specs(),
                max_tokens: 0,
            };
            let response = match backend.provider.complete(ctx, request).await {
                Ok(response) => response,
                Err(err) => {
                    return Err(self.fail(
                        turn,
                        "agent provider error",
                        "",
                        Error::Provider(Arc::new(err)),
                    ));
                }
            };
            {
                let mut state = lock(&self.state);
                state.usage = state.usage.plus(response.usage);
                state.prompt_tokens = response.usage.prompt_tokens();
            }
            logx::debug(
                "agent provider response",
                &[
                    ("turn", json!(turn)),
                    ("stop_reason", json!(response.stop_reason)),
                    ("content_blocks", json!(response.content.len())),
                    (
                        "usage",
                        serde_json::to_value(response.usage).unwrap_or(Value::Null),
                    ),
                ],
            );

            let stop = StopReason::parse(&response.stop_reason);
            let content = response.content;

            // Responses whose tool calls must not run: keep their text, drop
            // their tool calls, and end (or redirect) the turn.
            match stop {
                StopReason::Unknown => {
                    self.append_safe_assistant_message(&content);
                    self.process_response_text(&content, &mut final_text);
                    return Err(self.fail(
                        turn,
                        "agent unexpected stop reason",
                        &final_text,
                        Error::UnexpectedStopReason {
                            reason: response.stop_reason,
                            provider: provider_name,
                        },
                    ));
                }
                StopReason::Refusal => {
                    self.append_safe_assistant_message(&content);
                    self.process_response_text(&content, &mut final_text);
                    if let Some(err) = ctx.err() {
                        return Err(self.fail(
                            turn,
                            "agent turn canceled after provider refusal",
                            &final_text,
                            Error::Context(err),
                        ));
                    }
                    match self.take_steering_or_close() {
                        Inbox::Pending(steering) => {
                            self.push_steering_message(steering);
                            continue;
                        }
                        Inbox::Closed => {
                            logx::debug("agent turn refused", &[("turn", json!(turn))]);
                            self.emit(Event::Done);
                            return Ok(final_text.trim().to_string());
                        }
                    }
                }
                StopReason::ToolUse if !has_tool_use(&content) => {
                    // Nothing to execute means nothing to reply with, so the
                    // next request would be identical and the loop would spin
                    // to the turn limit. Fail closed after one call.
                    self.append_safe_assistant_message(&content);
                    self.process_response_text(&content, &mut final_text);
                    return Err(self.fail(
                        turn,
                        "agent tool_use stop with no tool call",
                        &final_text,
                        Error::MissingToolCall {
                            provider: provider_name,
                        },
                    ));
                }
                StopReason::ContextWindowExceeded => {
                    self.append_safe_assistant_message(&content);
                    self.process_response_text(&content, &mut final_text);
                    return Err(self.fail(
                        turn,
                        "agent model context window exceeded",
                        &final_text,
                        Error::ContextWindowExceeded,
                    ));
                }
                StopReason::EndTurn
                | StopReason::ToolUse
                | StopReason::MaxTokens
                | StopReason::PauseTurn => {}
            }

            // Run the tools before committing anything: the assistant message
            // and its tool results enter the transcript together, so it never
            // holds a tool_use without its tool_result.
            let (mut tool_results, mut steering) = self
                .process_response_content(ctx, generation, &content, &mut final_text)
                .await;
            let assistant = Message::new(Role::Assistant, content);

            if !tool_results.is_empty() {
                if let Some(err) = ctx.err() {
                    {
                        let mut state = lock(&self.state);
                        state.messages.push(assistant);
                        state.messages.push(Message::new(Role::User, tool_results));
                    }
                    return Err(self.fail(
                        turn,
                        "agent turn canceled after tool results",
                        &final_text,
                        Error::Context(err),
                    ));
                }
                if steering.is_empty() {
                    steering = self.take_steering();
                }
                self.append_steering(&mut tool_results, steering);
                let mut state = lock(&self.state);
                state.messages.push(assistant);
                state.messages.push(Message::new(Role::User, tool_results));
                continue;
            }
            lock(&self.state).messages.push(assistant);

            match stop {
                StopReason::EndTurn => {
                    if let Some(err) = ctx.err() {
                        return Err(self.fail(
                            turn,
                            "agent turn canceled after provider response",
                            &final_text,
                            Error::Context(err),
                        ));
                    }
                    match self.take_steering_or_close() {
                        Inbox::Pending(steering) => self.push_steering_message(steering),
                        Inbox::Closed => {
                            logx::debug(
                                "agent turn complete",
                                &[
                                    ("turn", json!(turn)),
                                    ("stop_reason", json!(response.stop_reason)),
                                ],
                            );
                            self.emit(Event::Done);
                            return Ok(final_text.trim().to_string());
                        }
                    }
                }
                StopReason::MaxTokens => {
                    return Err(self.fail(
                        turn,
                        "agent max output tokens",
                        &final_text,
                        Error::MaxOutputTokens,
                    ));
                }
                StopReason::PauseTurn => {
                    if let Some(err) = ctx.err() {
                        return Err(self.fail(
                            turn,
                            "agent turn canceled while paused",
                            &final_text,
                            Error::Context(err),
                        ));
                    }
                    logx::debug(
                        "agent provider requested continuation",
                        &[("turn", json!(turn))],
                    );
                }
                // A tool_use stop always carries a tool call here, so it was
                // answered above; the other reasons returned before the tools.
                StopReason::ToolUse
                | StopReason::Refusal
                | StopReason::ContextWindowExceeded
                | StopReason::Unknown => {}
            }
        }
        logx::debug(
            "agent max turns reached",
            &[("max_turns", json!(self.max_turns))],
        );
        self.emit(Event::MaxTurnsReached {
            max_turns: self.max_turns,
        });
        Err(TurnError {
            text: final_text.trim().to_string(),
            error: Error::MaxTurns,
        })
    }

    /// Record the non-tool content of a terminal or rejected response. Tool
    /// calls are excluded because these branches do not run them, and an
    /// unmatched tool_use would make the next request invalid.
    fn append_safe_assistant_message(&self, content: &[ContentBlock]) {
        let safe: Vec<ContentBlock> = content
            .iter()
            .filter(|block| block.kind() != BlockKind::ToolUse)
            .cloned()
            .collect();
        if safe.is_empty() {
            return;
        }
        lock(&self.state)
            .messages
            .push(Message::new(Role::Assistant, safe));
    }

    fn push_steering_message(&self, steering: Vec<String>) {
        let mut content = Vec::new();
        self.append_steering(&mut content, steering);
        lock(&self.state)
            .messages
            .push(Message::new(Role::User, content));
    }

    fn append_steering(&self, content: &mut Vec<ContentBlock>, steering: Vec<String>) {
        for text in steering {
            content.push(ContentBlock::text(text.clone()));
            self.emit(Event::SteeringApplied(text));
        }
    }

    /// Keep the useful text of a response whose tool calls must not run.
    fn process_response_text(&self, content: &[ContentBlock], final_text: &mut String) {
        let has_tools = has_tool_use(content);
        for block in content {
            if block.kind() == BlockKind::Text {
                self.append_response_text(&block.text, has_tools, final_text);
            }
        }
    }

    fn append_response_text(&self, text: &str, commentary: bool, final_text: &mut String) {
        if text.is_empty() {
            return;
        }
        self.emit(if commentary {
            Event::AssistantCommentary(text.to_string())
        } else {
            Event::AssistantText(text.to_string())
        });
        final_text.push_str(text);
        final_text.push('\n');
    }

    /// Walk a response in source order: report its text, run its tool calls
    /// (parallel-safe neighbours together, everything else alone) and return
    /// one tool_result per tool_use, plus any steering that interrupted it.
    async fn process_response_content(
        &self,
        ctx: &Ctx,
        generation: u64,
        content: &[ContentBlock],
        final_text: &mut String,
    ) -> (Vec<ContentBlock>, Vec<String>) {
        let mut results = Vec::new();
        let has_tools = has_tool_use(content);
        let mut i = 0;
        while i < content.len() {
            let block = &content[i];
            match block.kind() {
                BlockKind::Text => {
                    self.append_response_text(&block.text, has_tools, final_text);
                    i += 1;
                    continue;
                }
                BlockKind::ToolUse => {}
                BlockKind::ToolResult | BlockKind::Image | BlockKind::Raw | BlockKind::Other => {
                    i += 1;
                    continue;
                }
            }

            if let Some(stop) = self.execution_stop(ctx) {
                results.extend(skipped_tool_results(&content[i..], stop.reason()));
                return (results, stop.into_steering());
            }

            if !self.parallel_safe(block) {
                let prepared = self.prepare_tool(block.clone());
                results.push(self.execute_serial(ctx, generation, &prepared).await);
                i += 1;
                if let Some(stop) = self.execution_stop(ctx) {
                    results.extend(skipped_tool_results(&content[i..], stop.reason()));
                    return (results, stop.into_steering());
                }
                continue;
            }

            let mut j = i;
            while j < content.len()
                && content[j].kind() == BlockKind::ToolUse
                && self.parallel_safe(&content[j])
            {
                j += 1;
            }
            let prepared: Vec<PreparedCall> = content[i..j]
                .iter()
                .map(|candidate| self.prepare_tool(candidate.clone()))
                .collect();
            let (processed, batch, steering) = self
                .execute_prepared_calls(ctx, generation, &prepared)
                .await;
            results.extend(batch);
            let canceled = ctx.err().is_some();
            if processed < prepared.len() || !steering.is_empty() || canceled {
                let reason = if canceled {
                    SKIPPED_CANCELED
                } else {
                    SKIPPED_STEERED
                };
                results.extend(skipped_tool_results(&content[i + processed..], reason));
                return (results, steering);
            }
            i = j;
        }
        (results, Vec::new())
    }

    fn parallel_safe(&self, block: &ContentBlock) -> bool {
        match &block.input {
            Some(input) => self.tools.parallel_safe(&block.name, input),
            None => self.tools.parallel_safe(&block.name, &Input::new()),
        }
    }

    /// Split a run of parallel-safe calls around approval barriers: calls that
    /// need no approval run together, a call that needs one runs alone.
    async fn execute_prepared_calls(
        &self,
        ctx: &Ctx,
        generation: u64,
        calls: &[PreparedCall],
    ) -> (usize, Vec<ContentBlock>, Vec<String>) {
        let mut results = Vec::new();
        let mut processed = 0;
        while processed < calls.len() {
            if let Some(stop) = self.execution_stop(ctx) {
                return (processed, results, stop.into_steering());
            }
            let mut barrier = processed;
            while barrier < calls.len() && !calls[barrier].approval_required() {
                barrier += 1;
            }
            if barrier > processed {
                let segment = &calls[processed..barrier];
                results.extend(self.execute_group(ctx, generation, segment).await);
                processed = barrier;
                if let Some(stop) = self.execution_stop(ctx) {
                    return (processed, results, stop.into_steering());
                }
            }
            if processed < calls.len() {
                results.push(
                    self.execute_serial(ctx, generation, &calls[processed])
                        .await,
                );
                processed += 1;
                if let Some(stop) = self.execution_stop(ctx) {
                    return (processed, results, stop.into_steering());
                }
            }
        }
        (processed, results, Vec::new())
    }

    /// Run calls that need no approval. Two or more runnable calls start
    /// together, at most `max_parallel_tools` at a time; results keep source
    /// order whatever order the tools finish in.
    async fn execute_group(
        &self,
        ctx: &Ctx,
        generation: u64,
        calls: &[PreparedCall],
    ) -> Vec<ContentBlock> {
        let runnable = calls
            .iter()
            .filter(|call| call.runnable().is_some())
            .count();
        if calls.len() < 2 || runnable < 2 {
            let mut results = Vec::with_capacity(calls.len());
            for call in calls {
                results.push(self.execute_serial(ctx, generation, call).await);
            }
            return results;
        }

        let group_id = {
            let mut state = lock(&self.state);
            state.group_seq += 1;
            format!("parallel-{}", state.group_seq)
        };
        let size = calls.len();
        self.emit(Event::ParallelStart {
            group_id: group_id.clone(),
            calls: calls
                .iter()
                .map(|call| ToolCallRef {
                    id: call.block.id.clone(),
                    name: call.block.name.clone(),
                    args: call.block.input_or_empty(),
                })
                .collect(),
        });
        let announced: Vec<ToolCall> = calls
            .iter()
            .enumerate()
            .map(|(pos, call)| tool_call(&call.block, &group_id, size, pos))
            .collect();
        for call in &announced {
            self.emit(Event::ToolCall(call.clone()));
        }

        let mut outcomes: Vec<Option<ToolOutcome>> = vec![None; size];
        let semaphore = Arc::new(Semaphore::new(self.max_parallel_tools));
        let mut tasks = JoinSet::new();
        for (pos, call) in calls.iter().enumerate() {
            let tcx = ToolCtx {
                ctx: ctx.clone(),
                call: CallMetadata {
                    tool_use_id: call.block.id.clone(),
                    group_id: group_id.clone(),
                    group_size: size,
                    group_pos: pos,
                },
                conversation_generation: generation,
            };
            let Some(tool) = call.runnable() else {
                outcomes[pos] = Some(self.run_prepared(tcx, call).await);
                continue;
            };
            let tool = tool.clone();
            let semaphore = semaphore.clone();
            let name = call.block.name.clone();
            let input = call.block.input_or_empty();
            tasks.spawn(async move {
                if tcx.ctx.err().is_some() {
                    return (pos, ToolOutcome::canceled());
                }
                let permit = tokio::select! {
                    permit = semaphore.acquire_owned() => permit,
                    _ = tcx.ctx.done() => return (pos, ToolOutcome::canceled()),
                };
                // A call that waited for a slot must not start after the turn
                // was canceled.
                if permit.is_err() || tcx.ctx.err().is_some() {
                    return (pos, ToolOutcome::canceled());
                }
                let outcome = run_tool(tool.as_ref(), &tcx, &name, input).await;
                drop(permit);
                (pos, outcome)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((pos, outcome)) => outcomes[pos] = Some(outcome),
                Err(err) => logx::debug("tool task failed", &[("error", json!(err.to_string()))]),
            }
        }

        let mut results = Vec::with_capacity(size);
        for (call, outcome) in announced.into_iter().zip(outcomes) {
            // Only a task that panicked or was aborted leaves no outcome.
            let outcome = outcome
                .unwrap_or_else(|| ToolOutcome::Failure("error: tool task failed\n".to_string()));
            let (text, is_error) = outcome.capped().into_parts();
            results.push(ContentBlock::tool_result(
                call.tool_use_id.clone(),
                text.clone(),
                is_error,
            ));
            self.emit(Event::ToolResult {
                call,
                text,
                is_error,
            });
        }
        results
    }

    async fn execute_serial(
        &self,
        ctx: &Ctx,
        generation: u64,
        call: &PreparedCall,
    ) -> ContentBlock {
        let announced = tool_call(&call.block, "", 1, 0);
        self.emit(Event::ToolCall(announced.clone()));
        let tcx = ToolCtx {
            ctx: ctx.clone(),
            call: CallMetadata {
                tool_use_id: call.block.id.clone(),
                group_id: String::new(),
                group_size: 1,
                group_pos: 0,
            },
            conversation_generation: generation,
        };
        let (text, is_error) = self.run_prepared(tcx, call).await.capped().into_parts();
        let result = ContentBlock::tool_result(call.block.id.clone(), text.clone(), is_error);
        self.emit(Event::ToolResult {
            call: announced,
            text,
            is_error,
        });
        result
    }

    fn execution_stop(&self, ctx: &Ctx) -> Option<Stop> {
        if ctx.err().is_some() {
            return Some(Stop::Canceled);
        }
        let pending = self.take_steering();
        if pending.is_empty() {
            None
        } else {
            Some(Stop::Steered(pending))
        }
    }

    /// Look the tool up and match it against the approval rules. Approval
    /// itself is deferred so it can act as a serial execution barrier.
    fn prepare_tool(&self, block: ContentBlock) -> PreparedCall {
        let lookup = match self.tools.get(&block.name) {
            None => Lookup::Unknown,
            Some(tool) => {
                let approval_required = match &self.requires_approval {
                    Some(requires) => requires(&block.name, &block.input_or_empty()),
                    None => false,
                };
                Lookup::Found {
                    tool,
                    approval_required,
                }
            }
        };
        PreparedCall { block, lookup }
    }

    /// Resolve lookup failures and approval, then run the tool. The tool gets
    /// its own copy of the input: the original belongs to the response that
    /// becomes the assistant message in the transcript.
    async fn run_prepared(&self, tcx: ToolCtx, call: &PreparedCall) -> ToolOutcome {
        let name = call.block.name.as_str();
        let input = call.block.input_or_empty();
        match &call.lookup {
            Lookup::Unknown => {
                log_tool_call(name, &input);
                logx::debug("tool lookup failed", &[("name", json!(name))]);
                ToolOutcome::Failure(format!("unknown tool: {name}"))
            }
            Lookup::Found {
                tool,
                approval_required,
            } => {
                if *approval_required {
                    log_tool_call(name, &input);
                    let approver = self
                        .hooks
                        .read()
                        .unwrap_or_else(PoisonError::into_inner)
                        .approve
                        .clone();
                    let Some(approver) = approver else {
                        logx::debug("tool approval missing approver", &[("name", json!(name))]);
                        return ToolOutcome::Failure(
                            "tool approval required but no approver is configured".to_string(),
                        );
                    };
                    let request = ApprovalRequest {
                        tool_name: name.to_string(),
                        args: input.clone(),
                    };
                    match approver(tcx.clone(), request).await {
                        Err(err) => {
                            logx::debug(
                                "tool approval error",
                                &[("name", json!(name)), ("error", json!(err))],
                            );
                            return ToolOutcome::Failure(format!("approval error: {err}"));
                        }
                        Ok(false) => {
                            logx::debug("tool denied by user", &[("name", json!(name))]);
                            return ToolOutcome::Failure("user denied this tool call".to_string());
                        }
                        Ok(true) => logx::debug("tool approved", &[("name", json!(name))]),
                    }
                    return execute_tool(tool.as_ref(), &tcx, name, input).await;
                }
                run_tool(tool.as_ref(), &tcx, name, input).await
            }
        }
    }
}

/// Ends the steering window when a turn finishes, however it finishes
/// (including the caller dropping the future).
struct SteeringGuard<'a>(&'a Agent);

impl Drop for SteeringGuard<'_> {
    fn drop(&mut self) {
        self.0.end_steering();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    #[error("model is required")]
    ModelRequired,
}

fn log_tool_call(name: &str, input: &Input) {
    logx::debug(
        "tool call",
        &[
            ("name", json!(name)),
            ("args", logx::safe_any(&Value::Object(input.clone()))),
        ],
    );
}

async fn run_tool(tool: &dyn Tool, tcx: &ToolCtx, name: &str, input: Input) -> ToolOutcome {
    log_tool_call(name, &input);
    execute_tool(tool, tcx, name, input).await
}

async fn execute_tool(tool: &dyn Tool, tcx: &ToolCtx, name: &str, input: Input) -> ToolOutcome {
    match tool.run(tcx, input).await {
        Ok(out) => {
            logx::debug(
                "tool result",
                &[("name", json!(name)), ("output", logx::payload_value(&out))],
            );
            ToolOutcome::Success(out)
        }
        Err(err) => {
            logx::debug(
                "tool error",
                &[
                    ("name", json!(name)),
                    ("error", json!(err.message)),
                    ("output", logx::payload_value(&err.output)),
                ],
            );
            ToolOutcome::Failure(format!("error: {}\n{}", err.message, err.output))
        }
    }
}

fn tool_call(
    block: &ContentBlock,
    group_id: &str,
    group_size: usize,
    group_pos: usize,
) -> ToolCall {
    ToolCall {
        name: block.name.clone(),
        args: block.input_or_empty(),
        tool_use_id: block.id.clone(),
        group_id: group_id.to_string(),
        group_size,
        group_pos,
    }
}

fn skipped_tool_results(content: &[ContentBlock], reason: &str) -> Vec<ContentBlock> {
    content
        .iter()
        .filter(|block| block.kind() == BlockKind::ToolUse)
        .map(|block| ContentBlock::tool_result(block.id.clone(), reason, true))
        .collect()
}

fn has_tool_use(content: &[ContentBlock]) -> bool {
    content
        .iter()
        .any(|block| block.kind() == BlockKind::ToolUse)
}
