//! Interactive chat: everything between the command line and the UI. Port of
//! `runChatSession` and friends in `cmd/neo/main.go` and `cmd/neo/subagent.go`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use neo_base::{BoxFuture, Ctx};
use neo_llm::{Provider, Request, Response};
use neo_support::approval::Matcher;
use neo_support::config::Config;
use neo_support::session::{self, Metadata, Session, Store};
use neo_support::skills::{self, Skill};
use neo_support::workspace;
use neo_tools::Tool;
use tokio::sync::mpsc;

use super::headless::chat_compactor;
use super::io::{Output, Streams};
use super::prompt::{chat_system, getwd, new_registry};
use super::provider::{
    adapter_openai_auth, chat_session_provider, model_choices, new_provider, session_backend,
    session_provider_id,
};
use super::sessions::load_session_store;
use super::{load_config, load_profile, VERSION};
use crate::agent::{self, Agent};
use crate::subagent::{self, AgentRunner, AgentTool, Budget, Supervisor};
use crate::tui;
use crate::workflow::{self, WorkflowTool};

pub(crate) async fn run_chat(ctx: &Ctx, agent_name: &str, streams: Streams) -> i32 {
    let Some(store) = load_session_store(&streams.err) else {
        return 1;
    };
    run_chat_session(ctx, store, None, agent_name, streams).await
}

pub(crate) async fn resume_session(ctx: &Ctx, id: &str, agent_name: &str, streams: Streams) -> i32 {
    let Some(store) = load_session_store(&streams.err) else {
        return 1;
    };
    let session = match store.load(id) {
        Ok(session) => session,
        Err(err) if err.is_not_found() => {
            streams.err.line(format!("session not found: {id}"));
            return 1;
        }
        Err(err) => {
            streams.err.line(format!("load session: {err}"));
            return 1;
        }
    };
    restore_session_cwd(&session.metadata.cwd, &streams.err);
    // A resumed session keeps the agent it was started with unless the user
    // names a different one; reverting to the coding prompt mid-conversation
    // would change who the agent is.
    let agent_name = if agent_name.is_empty() {
        session.metadata.agent.clone()
    } else {
        agent_name.to_string()
    };
    run_chat_session(ctx, store, Some(session), &agent_name, streams).await
}

fn restore_session_cwd(cwd: &str, err_out: &Output) {
    if cwd.is_empty() {
        return;
    }
    if !std::fs::metadata(cwd).is_ok_and(|info| info.is_dir()) {
        err_out.line(format!(
            "warning: session cwd {cwd} is unavailable; using current directory"
        ));
        return;
    }
    if let Err(err) = std::env::set_current_dir(cwd) {
        err_out.line(format!(
            "warning: session cwd {cwd}: {}; using current directory",
            neo_base::atomicfile::GoIoError::new("chdir", cwd, err)
        ));
        return;
    }
    // Keep `$PWD` truthful for `getwd` and for the commands the agent runs.
    std::env::set_var("PWD", cwd);
}

async fn run_chat_session(
    ctx: &Ctx,
    store: Store,
    session: Option<Session>,
    agent_name: &str,
    streams: Streams,
) -> i32 {
    let Some(cfg) = load_config(&streams.err) else {
        return 1;
    };
    let saved = session
        .as_ref()
        .map(|session| session.metadata.clone())
        .unwrap_or_default();
    let (mut provider_name, mut model) = session_backend(&cfg, &saved, &streams.err);
    let provider = match chat_session_provider(ctx, &cfg, session.as_ref(), &provider_name).await {
        Ok(provider) => provider,
        Err(err) if provider_name != cfg.provider => {
            streams.err.line(format!(
                "warning: cannot resume with {provider_name} ({err}); continuing with {} model {}",
                cfg.provider, cfg.model
            ));
            provider_name.clone_from(&cfg.provider);
            model.clone_from(&cfg.model);
            match new_provider(&cfg, &cfg.provider) {
                Ok(provider) => provider,
                Err(err) => {
                    streams.err.line(err);
                    return 1;
                }
            }
        }
        Err(err) => {
            streams.err.line(err);
            return 1;
        }
    };

    // No working directory: cwd-dependent capabilities are skipped.
    let cwd = getwd();
    let cwd_path = cwd.clone().unwrap_or_default();
    let root = match &cwd {
        Some(cwd) => workspace::root(cwd),
        None => PathBuf::new(),
    };
    let Some(profile) = load_profile(&cwd_path, agent_name, &streams.err) else {
        return 1;
    };

    if !tui::AVAILABLE {
        // Everything above is validated exactly as it would be for a real
        // session. What follows only makes sense with a UI attached: it
        // creates a session file and may fetch a model catalogue.
        streams.err.line(tui::Error::NotAvailable.to_string());
        return 1;
    }

    // The chat agent is the primary coordinator. It gets the agent tool so it
    // can spawn amnesiac subagents with self-contained prompts directly from
    // the conversation. Sequencing is the agent's judgment, not a stored
    // workflow artifact.
    let (workflow_tx, workflow_events) = mpsc::channel::<workflow::Event>(128);
    let mut extra: Vec<Arc<dyn Tool>> = vec![Arc::new(WorkflowTool {
        events: Some(workflow_tx),
    })];
    let mut follower: Option<Arc<AgentRunner>> = None;
    let mut subagent_events = None;
    if let Some(cwd) = &cwd {
        let worker = subagent_backend(ctx, &cfg, provider.clone(), &model).await;
        let (tool, events, runner) =
            chat_agent_tool(worker.provider, &worker.model, cwd, &root, &cfg);
        if worker.follows_coordinator {
            follower = Some(runner);
        }
        subagent_events = Some(events);
        extra.push(Arc::new(tool));
    }
    let registry = new_registry(&cwd_path, &root, extra);

    let session = match session {
        Some(session) => session,
        None => {
            let adapter = provider.name();
            let created = store.create(Metadata {
                cwd: cwd_path.to_string_lossy().into_owned(),
                agent: profile.name.clone(),
                model: model.clone(),
                provider: session_provider_id(&adapter).to_string(),
                openai_auth: adapter_openai_auth(&adapter).to_string(),
                ..Default::default()
            });
            match created {
                Ok(session) => session,
                Err(err) => {
                    streams.err.line(format!("create session: {err}"));
                    return 1;
                }
            }
        }
    };
    // Skills are loaded once: the catalog is advertised in the system prompt
    // and the same list drives `$name` and `/name` expansion in the UI.
    let skills = load_skills(&cfg, cwd.as_deref(), &streams.err);
    let (system, system_blocks) = chat_system(
        &cfg,
        cwd.as_deref(),
        &skills,
        &profile,
        Some(&registry),
        &streams.err,
    );

    let mut config = agent::Config::new(provider.clone(), model.clone());
    config.system = system;
    config.system_blocks = system_blocks;
    config.tools = registry;
    config.compactor = Some(Arc::new(chat_compactor(provider.clone(), &model, &cfg)));
    if !cfg.tool_approvals.is_empty() {
        let matcher = Matcher::new(cfg.tool_approvals.clone());
        config.requires_approval = Some(Arc::new(move |tool, args| matcher.requires(tool, args)));
    }
    config.messages.clone_from(&session.messages);
    config.usage = session.usage;
    let agent = Arc::new(Agent::new(config));

    let after_send: tui::AfterSend = {
        let agent = agent.clone();
        let session = Mutex::new(session);
        let cwd = cwd_path.to_string_lossy().into_owned();
        let agent_name = profile.name.clone();
        Box::new(move || {
            let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
            save_chat_session(&store, &mut session, &agent, &cwd, &agent_name)
                .map_err(|err| err.to_string())
        })
    };
    let switch_model: tui::ModelSwitcher = {
        let agent = agent.clone();
        let provider = provider.clone();
        let cfg = cfg.clone();
        Box::new(move |next: &str| {
            if let Some(runner) = &follower {
                runner
                    .set_backend(provider.clone(), next)
                    .map_err(|err| err.to_string())?;
            }
            let compactor = Arc::new(chat_compactor(provider.clone(), next, &cfg));
            agent
                .set_backend(provider.clone(), next, Some(compactor))
                .map_err(|err| err.to_string())
        })
    };
    let options = tui::Options {
        agent,
        model,
        version: VERSION,
        cwd,
        skills,
        after_send,
        model_choices: model_choices(ctx, &cfg, &provider_name, &streams.err).await,
        provider_name,
        switch_model,
        workflow_events,
        subagent_events,
        verbose: cfg.verbose_enabled(),
        streams,
    };
    let err_out = options.streams.err.clone();
    match tui::run(ctx, options).await {
        Ok(()) => 0,
        Err(err) => {
            err_out.line(err.to_string());
            1
        }
    }
}

/// Record the transcript and the backend actually in use.
pub(crate) fn save_chat_session(
    store: &Store,
    session: &mut Session,
    agent: &Agent,
    cwd: &str,
    agent_name: &str,
) -> Result<(), session::Error> {
    let (active_provider, active_model) = agent.backend_names();
    session.messages = agent.transcript();
    session.usage = agent.usage();
    session.metadata.cwd = cwd.to_string();
    // Resuming with a different --agent switches the session's agent, so
    // record the one in use rather than the one it was created with.
    session.metadata.agent = agent_name.to_string();
    session.metadata.model = active_model;
    session.metadata.provider = session_provider_id(&active_provider).to_string();
    session.metadata.openai_auth = adapter_openai_auth(&active_provider).to_string();
    store.save(session)
}

/// The built-in skills plus any discovered ones when the feature is enabled.
/// A discovery error warns and falls back to the built-ins.
fn load_skills(cfg: &Config, cwd: Option<&Path>, err_out: &Output) -> Vec<Skill> {
    let Some(cwd) = cwd.filter(|_| cfg.skills_enabled()) else {
        return skills::defaults();
    };
    match skills::load(cwd) {
        Ok(found) => found,
        Err(err) => {
            err_out.line(format!("warning: skills: {err}"));
            skills::defaults()
        }
    }
}

/// The backend chat-spawned workers run on.
pub(crate) struct WorkerBackend {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) model: String,
    /// True when workers use the coordinator's backend and must follow its
    /// model switches.
    pub(crate) follows_coordinator: bool,
}

/// Resolve the optional worker backend. With no `subagents` config, workers
/// follow the coordinator. A configured backend stays independent, and a
/// credential or setup failure becomes a worker failure so the coordinator
/// can report it and continue.
pub(crate) async fn subagent_backend(
    ctx: &Ctx,
    cfg: &Config,
    fallback: Arc<dyn Provider>,
    fallback_model: &str,
) -> WorkerBackend {
    if !cfg.subagents_configured() {
        return WorkerBackend {
            provider: fallback,
            model: fallback_model.to_string(),
            follows_coordinator: true,
        };
    }
    let provider = match super::provider::checked_provider(ctx, cfg, &cfg.subagents.provider).await
    {
        Ok(provider) => provider,
        Err(err) => Arc::new(UnavailableProvider {
            name: cfg.subagents.provider.clone(),
            message: format!(
                "subagent backend {}/{} is unavailable: {err}",
                cfg.subagents.provider, cfg.subagents.model
            ),
        }),
    };
    WorkerBackend {
        provider,
        model: cfg.subagents.model.clone(),
        follows_coordinator: false,
    }
}

/// Fails every request with the reason the backend could not be built.
struct UnavailableProvider {
    name: String,
    message: String,
}

impl Provider for UnavailableProvider {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn complete<'a>(
        &'a self,
        _ctx: &'a Ctx,
        _req: Request,
    ) -> BoxFuture<'a, Result<Response, neo_llm::Error>> {
        Box::pin(async move { Err(neo_llm::Error::msg(self.message.clone())) })
    }
}

/// Build the agent tool for an interactive chat session.
pub(crate) fn chat_agent_tool(
    provider: Arc<dyn Provider>,
    model: &str,
    cwd: &Path,
    root: &Path,
    cfg: &Config,
) -> (AgentTool, mpsc::Receiver<subagent::Event>, Arc<AgentRunner>) {
    let mut runner = AgentRunner::new(provider, model);
    runner.context_window_tokens = cfg.compaction.context_window_tokens;
    runner.root = root.to_path_buf();
    runner.bash_timeout = Duration::from_secs(5 * 60);
    let runner = Arc::new(runner);
    let (supervisor, events) = Supervisor::new(runner.clone(), Budget::default());
    (
        AgentTool {
            sup: Arc::new(supervisor),
            dir: cwd.to_path_buf(),
        },
        events,
        runner,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::prompt::tests::config;
    use crate::cli::provider::tests::Env;
    use crate::compact::Summarizer;
    use crate::testutil::{text, FakeProvider};
    use neo_llm::{ContentBlock, Message, Role, Usage};

    // Go: TestSubagentBackendFollowsCoordinatorByDefault
    #[tokio::test]
    async fn subagent_backend_follows_coordinator_by_default() {
        let fallback = FakeProvider::named("coordinator", vec![]);
        let worker =
            subagent_backend(&Ctx::background(), &config(""), fallback, "main-model").await;
        assert_eq!(worker.provider.name(), "coordinator");
        assert_eq!(worker.model, "main-model");
        assert!(worker.follows_coordinator);
    }

    // Go: TestSubagentBackendUsesConfiguredProviderAndModel
    #[tokio::test]
    async fn subagent_backend_uses_configured_provider_and_model() {
        let _env = Env::new();
        std::env::set_var("ANTHROPIC_API_KEY", "test-key");
        let cfg = config("subagents:\n  provider: anthropic\n  model: worker-model\n");
        let worker = subagent_backend(
            &Ctx::background(),
            &cfg,
            FakeProvider::new(vec![]),
            "main-model",
        )
        .await;
        std::env::remove_var("ANTHROPIC_API_KEY");
        assert_eq!(worker.provider.name(), "anthropic");
        assert_eq!(worker.model, "worker-model");
        assert!(!worker.follows_coordinator);
    }

    // Go: TestSubagentBackendCredentialFailureDoesNotBreakCoordinator
    #[tokio::test]
    async fn subagent_backend_credential_failure_does_not_break_coordinator() {
        let _env = Env::new();
        let cfg = config("subagents:\n  provider: google\n  model: worker-model\n");
        let worker = subagent_backend(
            &Ctx::background(),
            &cfg,
            FakeProvider::new(vec![]),
            "main-model",
        )
        .await;
        assert_eq!(worker.provider.name(), "google");
        assert_eq!(worker.model, "worker-model");
        assert!(!worker.follows_coordinator);
        let err = worker
            .provider
            .complete(&Ctx::background(), Request::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(
                "subagent backend google/worker-model is unavailable: GOOGLE_API_KEY is not set. "
            ),
            "{err}"
        );
    }

    // Go: TestChatAgentToolPassesCompactionContextWindowToRunner
    #[test]
    fn chat_agent_tool_passes_compaction_context_window_to_runner() {
        let cfg = config("compaction:\n  context_window_tokens: 1000000\n");
        let dir = tempfile::tempdir().unwrap();
        let (tool, _events, runner) = chat_agent_tool(
            FakeProvider::new(vec![]),
            "worker-model",
            dir.path(),
            dir.path(),
            &cfg,
        );
        assert_eq!(runner.context_window_tokens, 1_000_000);
        assert_eq!(runner.bash_timeout, Duration::from_secs(300));
        assert_eq!(runner.root, dir.path());
        assert_eq!(tool.dir, dir.path());
    }

    fn saved(store: &Store, id: &str) -> Session {
        store.load(id).unwrap()
    }

    /// Go's tests build adapters without credentials; a named fake stands in
    /// for them, since only the adapter name reaches the session file.
    fn agent_named(adapter: &str, model: &str) -> Agent {
        Agent::new(agent::Config::new(
            FakeProvider::named(adapter, vec![]),
            model,
        ))
    }

    // Go: TestSaveChatSession_NormalizesCodexAdapterProviderForResume
    #[tokio::test]
    async fn save_normalizes_codex_adapter_provider_for_resume() {
        let env = Env::new();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut session = store
            .create(Metadata {
                model: "gpt-5-codex".into(),
                ..Default::default()
            })
            .unwrap();
        let agent = agent_named("openai-codex", "gpt-5-codex");
        save_chat_session(&store, &mut session, &agent, "/workspace", "").unwrap();
        let loaded = saved(&store, &session.metadata.id);
        assert_eq!(loaded.metadata.provider, "openai");
        assert_eq!(loaded.metadata.openai_auth, "subscription");
        assert_eq!(loaded.metadata.cwd, "/workspace");

        // Resuming under a subscription config restores the saved backend.
        let auth_store = neo_support::auth::Store::new(env.home.path().join(".neo/auth.json"));
        auth_store
            .set(
                neo_support::auth::PROVIDER_OPENAI_CODEX,
                neo_support::auth::Credentials {
                    access_token: "subscription-token".into(),
                    refresh_token: String::new(),
                    expires_at: neo_support::Timestamp::now().plus(Duration::from_secs(3600)),
                    account_id: "account-1".into(),
                },
            )
            .unwrap();
        let cfg =
            config("provider: anthropic\nmodel: claude-opus-4-8\nopenai_auth: subscription\n");
        let warnings = crate::cli::io::testing::Buffer::default();
        let (provider, model) = session_backend(&cfg, &loaded.metadata, &warnings.output());
        assert_eq!(
            (provider.as_str(), model.as_str()),
            ("openai", "gpt-5-codex")
        );
        assert_eq!(warnings.text(), "");
        let resumed = chat_session_provider(&Ctx::background(), &cfg, Some(&loaded), &provider)
            .await
            .ok()
            .unwrap();
        assert_eq!(resumed.name(), "openai-codex");

        // Under an API-key config the saved subscription model is not reused.
        std::env::set_var("OPENAI_API_KEY", "sk-test");
        let api = config("provider: openai\nmodel: gpt-5.2\nopenai_auth: api_key\n");
        let (provider, model) = session_backend(&api, &loaded.metadata, &warnings.output());
        assert_eq!((provider.as_str(), model.as_str()), ("openai", "gpt-5.2"));
        assert!(warnings
            .text()
            .contains("subscription does not match configured api_key"));
        let resumed = chat_session_provider(&Ctx::background(), &api, Some(&loaded), &provider)
            .await
            .ok()
            .unwrap();
        std::env::remove_var("OPENAI_API_KEY");
        assert_eq!(resumed.name(), "openai");
    }

    // Go: TestSaveChatSession_PreservesOpenAIAPIProvider
    #[tokio::test]
    async fn save_preserves_openai_api_provider() {
        let env = Env::new();
        std::env::set_var("OPENAI_API_KEY", "sk-test");
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut session = store
            .create(Metadata {
                model: "gpt-5.2".into(),
                ..Default::default()
            })
            .unwrap();
        let agent = agent_named("openai", "gpt-5.2");
        save_chat_session(&store, &mut session, &agent, "/workspace", "").unwrap();
        let loaded = saved(&store, &session.metadata.id);
        assert_eq!(loaded.metadata.provider, "openai");
        assert_eq!(loaded.metadata.model, "gpt-5.2");
        assert_eq!(loaded.metadata.openai_auth, "api_key");

        let api = config("provider: anthropic\nmodel: claude-opus-4-8\nopenai_auth: api_key\n");
        let warnings = crate::cli::io::testing::Buffer::default();
        let (provider, model) = session_backend(&api, &loaded.metadata, &warnings.output());
        assert_eq!((provider.as_str(), model.as_str()), ("openai", "gpt-5.2"));
        assert_eq!(warnings.text(), "");
        let resumed = chat_session_provider(&Ctx::background(), &api, Some(&loaded), &provider)
            .await
            .ok()
            .unwrap();
        assert_eq!(resumed.name(), "openai");

        let auth_store = neo_support::auth::Store::new(env.home.path().join(".neo/auth.json"));
        auth_store
            .set(
                neo_support::auth::PROVIDER_OPENAI_CODEX,
                neo_support::auth::Credentials {
                    access_token: "subscription-token".into(),
                    refresh_token: String::new(),
                    expires_at: neo_support::Timestamp::now().plus(Duration::from_secs(3600)),
                    account_id: "account-1".into(),
                },
            )
            .unwrap();
        let subscription =
            config("provider: openai\nmodel: gpt-5-codex\nopenai_auth: subscription\n");
        let (provider, model) =
            session_backend(&subscription, &loaded.metadata, &warnings.output());
        assert_eq!(
            (provider.as_str(), model.as_str()),
            ("openai", "gpt-5-codex")
        );
        assert!(warnings
            .text()
            .contains("api_key does not match configured subscription"));
        let resumed =
            chat_session_provider(&Ctx::background(), &subscription, Some(&loaded), &provider)
                .await
                .ok()
                .unwrap();
        std::env::remove_var("OPENAI_API_KEY");
        assert_eq!(resumed.name(), "openai-codex");
    }

    // Go: TestSaveChatSession_PersistsCompactionAndAnswerUsage
    #[tokio::test]
    async fn save_persists_compaction_and_answer_usage() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut session = store
            .create(Metadata {
                model: "test-model".into(),
                ..Default::default()
            })
            .unwrap();
        let usage = |n: u64| Usage {
            input_tokens: n,
            output_tokens: 2 * n,
            cache_creation_tokens: 3 * n,
            cache_read_tokens: 4 * n,
        };
        let mut summary = text("summary");
        summary.usage = usage(10);
        let mut answer = text("answer");
        answer.usage = usage(1);
        let provider = FakeProvider::new(vec![summary, answer]);
        let mut cfg = agent::Config::new(provider.clone(), "test-model");
        cfg.messages = (0..10)
            .map(|i| {
                let role = if i % 2 == 1 {
                    Role::Assistant
                } else {
                    Role::User
                };
                Message::new(role, vec![ContentBlock::text("x".repeat(400))])
            })
            .collect();
        cfg.compactor = Some(Arc::new(Summarizer {
            provider,
            model: "test-model".into(),
            trigger_tokens: 1,
            keep_recent: 2,
        }));
        let agent = Agent::new(cfg);
        agent.send(&Ctx::background(), "continue").await.unwrap();
        save_chat_session(&store, &mut session, &agent, "/workspace", "").unwrap();
        let loaded = saved(&store, &session.metadata.id);
        assert_eq!(loaded.usage, usage(11));
        assert_eq!(loaded.metadata.provider, "fake");
        assert_eq!(loaded.metadata.openai_auth, "");
        assert_eq!(loaded.messages, agent.transcript());
    }

    // Go: TestSaveChatSession_RecordsTheActiveAgent
    #[test]
    fn save_records_the_active_agent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut session = store
            .create(Metadata {
                agent: "assistant".into(),
                ..Default::default()
            })
            .unwrap();
        let agent = agent_named("fake", "m");
        // Resuming under a different profile switches the session's agent.
        save_chat_session(&store, &mut session, &agent, "/workspace", "reviewer").unwrap();
        assert_eq!(
            saved(&store, &session.metadata.id).metadata.agent,
            "reviewer"
        );
    }

    #[test]
    fn skills_fall_back_to_the_built_ins() {
        let _env = Env::new();
        let out = Output::new(std::io::sink());
        let names = |skills: Vec<Skill>| skills.into_iter().map(|s| s.name).collect::<Vec<_>>();
        let builtin = names(skills::defaults());
        assert_eq!(names(load_skills(&config(""), None, &out)), builtin);
        let dir = tempfile::tempdir().unwrap();
        let disabled = config("features:\n  skills: false\n");
        assert_eq!(
            names(load_skills(&disabled, Some(dir.path()), &out)),
            builtin
        );
    }
}
