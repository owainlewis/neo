//! Runs chat-spawned subagents on the core agent loop. Port of
//! `internal/subagent/runner.go`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use neo_base::{BoxFuture, Ctx};
use neo_llm::Provider;
use neo_tools::{Bash, Glob, Grep, Registry, Tool, DEFAULT_BASH_TIMEOUT};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use super::supervisor::{RunError, Runner};
use super::{AgentEvent, AgentEventKind, RunOptions};
use crate::agent::{self, Agent, Prompt};
use crate::compact::Summarizer;

pub const SYSTEM_PROMPT: &str = include_str!("system_prompt.txt");

#[derive(Clone)]
struct Backend {
    provider: Arc<dyn Provider>,
    model: String,
}

/// Each call gets a fresh agent with the standard coding tool set and no
/// nested agent tool.
pub struct AgentRunner {
    backend: RwLock<Backend>,
    /// The configured compaction window applied to each fresh worker. Zero
    /// keeps the summarizer's default.
    pub context_window_tokens: i64,
    /// Search root for grep and glob.
    pub root: PathBuf,
    /// Zero means the bash tool's default.
    pub bash_timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("model is required")]
pub struct ModelRequired;

impl AgentRunner {
    pub fn new(provider: Arc<dyn Provider>, default_model: impl Into<String>) -> Self {
        AgentRunner {
            backend: RwLock::new(Backend {
                provider,
                model: default_model.into(),
            }),
            context_window_tokens: 0,
            root: PathBuf::new(),
            bash_timeout: Duration::ZERO,
        }
    }

    /// Change the provider and model used by future workers. Running workers
    /// keep the backend they started with.
    pub fn set_backend(
        &self,
        provider: Arc<dyn Provider>,
        model: &str,
    ) -> Result<(), ModelRequired> {
        let model = model.trim();
        if model.is_empty() {
            return Err(ModelRequired);
        }
        *self.backend.write().unwrap_or_else(PoisonError::into_inner) = Backend {
            provider,
            model: model.to_string(),
        };
        Ok(())
    }

    fn backend(&self) -> Backend {
        self.backend
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn compactor(&self, provider: Arc<dyn Provider>, model: &str) -> Summarizer {
        Summarizer::for_context_window(provider, model, self.context_window_tokens)
    }

    pub(crate) fn registry_with_options(&self, dir: &Path, opts: &RunOptions) -> Registry {
        let timeout = if self.bash_timeout.is_zero() {
            DEFAULT_BASH_TIMEOUT
        } else {
            self.bash_timeout
        };
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(Bash {
                timeout,
                cwd: dir.to_path_buf(),
            }),
            Arc::new(Grep {
                root: self.root.clone(),
            }),
            Arc::new(Glob {
                root: self.root.clone(),
            }),
        ];
        tools.extend(neo_tools::new_file_tools());
        Registry::new(tools).filter(&opts.tools)
    }
}

impl Runner for AgentRunner {
    fn run_agent_with_options<'a>(
        &'a self,
        ctx: &'a Ctx,
        generation: u64,
        dir: &'a Path,
        input: &'a str,
        events: UnboundedSender<AgentEvent>,
        opts: RunOptions,
    ) -> BoxFuture<'a, Result<String, RunError>> {
        Box::pin(async move {
            let backend = self.backend();
            let mut cfg = agent::Config::new(backend.provider.clone(), backend.model.clone());
            cfg.system = SYSTEM_PROMPT.to_string();
            cfg.tools = self.registry_with_options(dir, &opts);
            cfg.compactor = Some(Arc::new(self.compactor(backend.provider, &backend.model)));
            cfg.max_turns = agent::DEFAULT_MAX_TURNS;
            let sink = events.clone();
            cfg.on_event = Some(Arc::new(move |event| {
                if let Some(translated) = translate(&event) {
                    // The receiver only goes away once the run is over.
                    let _ = sink.send(translated);
                }
            }));
            let agent = Agent::new(cfg);
            let prompt = Prompt {
                text: input.to_string(),
                conversation_generation: generation,
                ..Default::default()
            };
            let result = agent.send_prompt(ctx, prompt).await;
            let usage = agent.usage();
            let _ = events.send(AgentEvent::new(
                AgentEventKind::Usage,
                format!(
                    "tokens in={} out={} cached={}",
                    usage.input_tokens, usage.output_tokens, usage.cache_read_tokens
                ),
            ));
            result.map_err(|err| RunError {
                output: err.text,
                message: err.error.to_string(),
            })
        })
    }
}

/// Map core agent loop events onto the subagent event stream.
pub(crate) fn translate(event: &agent::Event) -> Option<AgentEvent> {
    match event {
        agent::Event::AssistantText(text) | agent::Event::AssistantCommentary(text) => {
            Some(AgentEvent::new(AgentEventKind::Text, text.clone()))
        }
        agent::Event::ToolCall(call) => {
            if call.name == "agent" {
                return None;
            }
            Some(AgentEvent::new(AgentEventKind::Tool, summarize(call)))
        }
        agent::Event::ToolResult {
            call,
            text,
            is_error,
        } => is_error
            .then(|| AgentEvent::new(AgentEventKind::Tool, format!("{} error: {text}", call.name))),
        agent::Event::Error(err) => Some(AgentEvent::new(AgentEventKind::Error, err.to_string())),
        agent::Event::MaxTurnsReached { .. } => Some(AgentEvent::new(
            AgentEventKind::Error,
            agent::Error::MaxTurns.to_string(),
        )),
        agent::Event::ParallelStart { .. }
        | agent::Event::SteeringApplied(_)
        | agent::Event::Done => None,
    }
}

fn summarize(call: &agent::ToolCall) -> String {
    let arg = |key: &str| {
        call.args
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    match call.name.as_str() {
        "bash" => format!("$ {}", arg("command")),
        "read_file" => format!("read {}", arg("path")),
        "write_file" => format!("write {}", arg("path")),
        "edit_file" => format!("edit {}", arg("path")),
        "grep" => format!("grep {}", arg("pattern")),
        "glob" => format!("glob {}", arg("pattern")),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subagent::{DYNAMIC_AGENT_TOOLS, INSPECT_AGENT_TOOLS};
    use crate::testutil::{input, text, tool_use, FakeProvider};
    use neo_llm::{Request, Response, Usage};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::sync::mpsc::unbounded_channel;

    fn options(tools: &[&str]) -> RunOptions {
        RunOptions {
            tools: tools.iter().map(|t| (*t).to_string()).collect(),
        }
    }

    fn runner(provider: Arc<dyn Provider>, model: &str, root: &Path) -> AgentRunner {
        let mut runner = AgentRunner::new(provider, model);
        runner.root = root.to_path_buf();
        runner
    }

    // Go: TestRegistryHasCodingToolsWithoutNestedAgent
    #[test]
    fn registry_has_coding_tools_without_nested_agent() {
        let dir = tempfile::tempdir().unwrap();
        let r = runner(FakeProvider::new(vec![]), "m", dir.path());
        let names = r
            .registry_with_options(dir.path(), &options(&DYNAMIC_AGENT_TOOLS))
            .names();
        for want in DYNAMIC_AGENT_TOOLS {
            assert!(names.iter().any(|n| n == want), "{names:?} missing {want}");
        }
        assert!(!names.iter().any(|n| n == "agent"));
        // No restriction means the same full set.
        assert_eq!(
            r.registry_with_options(dir.path(), &RunOptions::default())
                .names(),
            names
        );
    }

    // Go: TestInspectRegistryHasOnlyReadTools
    #[test]
    fn inspect_registry_has_only_read_tools() {
        let dir = tempfile::tempdir().unwrap();
        let r = runner(FakeProvider::new(vec![]), "m", dir.path());
        let names = r
            .registry_with_options(dir.path(), &options(&INSPECT_AGENT_TOOLS))
            .names();
        assert_eq!(names, ["glob", "grep", "read_file"]);
    }

    // Go: TestRunAgentReportsUsageAndUsesFixedPrompt
    #[tokio::test]
    async fn run_agent_reports_usage_and_uses_fixed_prompt() {
        let mut response = text("VERDICT: PASS");
        response.usage = Usage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            ..Default::default()
        };
        let prov = FakeProvider::new(vec![response]);
        let dir = tempfile::tempdir().unwrap();
        let r = runner(prov.clone(), "model", dir.path());
        let (tx, mut rx) = unbounded_channel();
        let out = r
            .run_agent_with_options(
                &Ctx::background(),
                0,
                dir.path(),
                "PR #1",
                tx,
                options(&DYNAMIC_AGENT_TOOLS),
            )
            .await
            .unwrap();
        assert_eq!(out, "VERDICT: PASS");
        let calls = prov.calls();
        assert_eq!(calls[0].system, SYSTEM_PROMPT);
        assert_eq!(calls[0].model, "model");
        assert_eq!(calls[0].tools.len(), 6);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            [
                AgentEvent::new(AgentEventKind::Text, "VERDICT: PASS"),
                AgentEvent::new(
                    AgentEventKind::Usage,
                    "tokens in=1000000 out=100000 cached=0"
                ),
            ]
        );
    }

    // Go: TestAgentRunnerSetBackendAppliesToFutureWorkers
    #[tokio::test]
    async fn set_backend_applies_to_future_workers() {
        let old = FakeProvider::new(vec![]);
        let new = FakeProvider::new(vec![text("new backend")]);
        let dir = tempfile::tempdir().unwrap();
        let r = runner(old.clone(), "old-model", dir.path());
        r.set_backend(new.clone(), "new-model").unwrap();
        assert_eq!(r.set_backend(new.clone(), " "), Err(ModelRequired));
        let (tx, _rx) = unbounded_channel();
        let out = r
            .run_agent_with_options(
                &Ctx::background(),
                0,
                dir.path(),
                "task",
                tx,
                options(&DYNAMIC_AGENT_TOOLS),
            )
            .await
            .unwrap();
        assert_eq!(out, "new backend");
        assert_eq!(old.calls().len(), 0);
        assert_eq!(new.calls()[0].model, "new-model");
    }

    // Go: TestAgentRunnerCompactorUsesConfiguredContextWindow
    #[test]
    fn compactor_uses_configured_context_window() {
        let prov = FakeProvider::new(vec![]);
        let mut r = AgentRunner::new(prov.clone(), "small-model");
        r.context_window_tokens = 100;
        assert_eq!(r.compactor(prov, "small-model").trigger_tokens, 70);
    }

    /// Answers summary requests (no tools) with a summary and drives the main
    /// loop through eleven bash calls before finishing.
    #[derive(Default)]
    struct ToolLoopProvider {
        main_calls: AtomicUsize,
        summary_requests: Mutex<Vec<Request>>,
    }

    impl Provider for ToolLoopProvider {
        fn name(&self) -> String {
            "tool-loop".into()
        }

        fn complete<'a>(
            &'a self,
            _: &'a Ctx,
            req: Request,
        ) -> BoxFuture<'a, Result<Response, neo_llm::Error>> {
            Box::pin(async move {
                if req.tools.is_empty() {
                    self.summary_requests.lock().unwrap().push(req);
                    return Ok(text("compacted child history"));
                }
                let n = self.main_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n <= 11 {
                    let payload = "x".repeat(400);
                    return Ok(tool_use(
                        &format!("tool-{n}"),
                        "bash",
                        input(json!({"command": format!("printf '{payload}'")})),
                    ));
                }
                Ok(text("child complete"))
            })
        }
    }

    // Go: TestRunAgentCompactsToolHistoryWithConfiguredWindowAfterBackendSwitch
    #[tokio::test]
    async fn compacts_tool_history_with_configured_window_after_backend_switch() {
        let old = FakeProvider::new(vec![]);
        let new = Arc::new(ToolLoopProvider::default());
        let dir = tempfile::tempdir().unwrap();
        let mut r = runner(old.clone(), "old-model", dir.path());
        r.context_window_tokens = 100;
        r.set_backend(new.clone(), "small-model").unwrap();
        let (tx, _rx) = unbounded_channel();
        let out = r
            .run_agent_with_options(
                &Ctx::background(),
                0,
                dir.path(),
                "exercise a tool-heavy child",
                tx,
                options(&DYNAMIC_AGENT_TOOLS),
            )
            .await
            .unwrap();
        assert_eq!(out, "child complete");
        assert_eq!(old.calls().len(), 0);
        assert_eq!(new.main_calls.load(Ordering::SeqCst), 12);
        let summaries = new.summary_requests.lock().unwrap();
        assert_eq!(summaries.len(), 1);
        let req = &summaries[0];
        assert_eq!(req.model, "small-model");
        assert_eq!(req.messages.len(), 3);
        assert_eq!(req.messages[2].content[0].kind, "tool_result");
    }

    // Go: TestTranslateStatusLines
    #[test]
    fn translate_status_lines() {
        let call = |name: &str, args| agent::ToolCall {
            name: name.to_string(),
            args: input(args),
            ..Default::default()
        };
        let bash = translate(&agent::Event::ToolCall(call(
            "bash",
            json!({"command": "just test"}),
        )));
        assert_eq!(
            bash,
            Some(AgentEvent::new(AgentEventKind::Tool, "$ just test"))
        );
        assert_eq!(
            translate(&agent::Event::ToolCall(call("agent", json!({})))),
            None
        );
        assert_eq!(
            translate(&agent::Event::ToolCall(call(
                "read_file",
                json!({"path": "a.go"})
            ))),
            Some(AgentEvent::new(AgentEventKind::Tool, "read a.go"))
        );
        assert_eq!(
            translate(&agent::Event::ToolResult {
                call: call("grep", json!({})),
                text: "boom".into(),
                is_error: true,
            }),
            Some(AgentEvent::new(AgentEventKind::Tool, "grep error: boom"))
        );
        assert_eq!(
            translate(&agent::Event::ToolResult {
                call: call("grep", json!({})),
                text: "fine".into(),
                is_error: false,
            }),
            None
        );
        assert_eq!(
            translate(&agent::Event::MaxTurnsReached { max_turns: 3 }),
            Some(AgentEvent::new(AgentEventKind::Error, "max turns reached"))
        );
        assert_eq!(translate(&agent::Event::Done), None);
    }
}
