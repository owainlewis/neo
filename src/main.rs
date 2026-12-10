#![forbid(unsafe_code)]

use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::Instant;

use clap::{Parser, Subcommand};
use serde_json::json;
use tokio::sync::watch;

use neo::agent::{Agent, AgentEvent};
use neo::auth::{AuthStore, neo_home};
use neo::bash::sandbox_write_roots;
use neo::plugins::{
    OPTIONAL_TOOLS, active_plugins, discover_plugins, effective_mcp_servers,
    effective_plugin_prompts, effective_tools, is_optional_tool, scaffold_plugin,
};
use neo::providers::{KNOWN_MODELS, fetch_remote_models};
use neo::session::{
    Config, collect_session_metas, collect_session_metas_for_workdir, create_worktree,
    default_neo_bin, find_latest_session, is_trusted_dir, new_session_dir, queue_image_view,
    render_system_prompt, resolve_agents_file, resolve_base_system_prompt, trust_dir, write_atomic,
};
use neo::{DEFAULT_PROMPT, NeoError, Result, VERSION};

#[derive(Debug, Parser)]
#[command(
    name = "neo",
    version = VERSION,
    about = "Minimal, fast coding agent in Rust with customizable prompts, tools, and plugins"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Run headless with a single prompt (pass `-` to read from stdin) and print the final reply
    #[arg(short = 'p', long = "prompt")]
    prompt: Option<String>,

    /// Stream NDJSON events and final usage/cost to stdout (requires -p)
    #[arg(long)]
    json: bool,

    /// Trust the working directory for this run (loads repo AGENTS.md, skills, and plugins without writing trusted.json)
    #[arg(long)]
    trust: bool,

    /// Continue the most recent session in this directory
    #[arg(short = 'c', long = "continue")]
    continue_last: bool,

    /// Provider: openai-responses | anthropic | openai-chat | gemini | openrouter
    #[arg(long)]
    provider: Option<String>,

    /// Model name
    #[arg(short = 'm', long)]
    model: Option<String>,

    /// Override API base URL
    #[arg(long)]
    api_base: Option<String>,

    /// Environment variable holding API key
    #[arg(long)]
    api_key_env: Option<String>,

    /// Auth mode: auto | chatgpt | api_key | none
    #[arg(long)]
    auth: Option<String>,

    /// Reasoning effort: low | medium | high
    #[arg(long)]
    effort: Option<String>,

    /// Enable the opt-in subagent tool for this run
    #[arg(long)]
    subagents: bool,

    /// Comma-separated list of enabled tools (default: bash; optional: subagent)
    #[arg(long, value_delimiter = ',')]
    tools: Option<Vec<String>>,

    /// Replace the default system prompt with inline text
    #[arg(long = "system-prompt", conflicts_with = "system_prompt_file")]
    system_prompt: Option<String>,

    /// Replace the default system prompt with a Markdown/text file
    #[arg(long = "system-prompt-file", conflicts_with = "system_prompt")]
    system_prompt_file: Option<PathBuf>,

    /// Append instructions to the active system prompt
    #[arg(long = "append-system-prompt")]
    append_system_prompt: Option<String>,

    /// Project instructions file relative to workdir root or absolute path (default: AGENTS.md)
    #[arg(long = "agents-file")]
    agents_file: Option<String>,

    /// Enable a plugin for this run (overrides disabled_plugins)
    #[arg(long = "enable-plugin")]
    enable_plugin: Vec<String>,

    /// Disable a plugin for this run
    #[arg(long = "disable-plugin")]
    disable_plugin: Vec<String>,

    /// Run inside a fresh git worktree
    #[arg(long, conflicts_with_all = ["continue_last", "session"])]
    worktree: bool,

    /// Restrict bash writes to workdir and session dir (sandbox-exec / bwrap)
    #[arg(long)]
    sandbox: bool,

    /// Allow specific env var(s) into bash despite secret scrubbing
    #[arg(long = "allow-env")]
    allow_env: Vec<String>,

    /// Max turns per prompt
    #[arg(long)]
    max_turns: Option<usize>,

    /// Max cost in USD before stopping
    #[arg(long)]
    max_cost: Option<f64>,

    /// Explicit session directory
    #[arg(long)]
    session: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Sign in with ChatGPT (default) or save a provider API key
    Login {
        /// Optional provider for API key: openai | anthropic | gemini | openrouter | <ENV_VAR>
        provider: Option<String>,
        /// Register a fresh ChatGPT account even if already signed in
        #[arg(long)]
        new_account: bool,
        /// Print login URL without opening a browser
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign out of ChatGPT
    Logout,
    /// View or set the default model and provider
    #[command(alias = "models")]
    Model {
        /// Model name to set as default (omit to view current and available models)
        name: Option<String>,
        /// Optional provider: openai-responses | anthropic | openai-chat | gemini | openrouter
        provider: Option<String>,
        /// Query the active provider's /models endpoint
        #[arg(short = 'l', long)]
        list: bool,
    },
    /// View or configure enabled default tools (bash default; subagent opt-in)
    Tools {
        /// Action: list | enable | disable (omit to list current tools)
        action: Option<String>,
        /// Tool name (e.g. subagent)
        name: Option<String>,
    },
    /// Manage modular Neo plugins (skills, lazy MCP servers, prompt snippets, hooks)
    #[command(alias = "plugin")]
    Plugins {
        #[command(subcommand)]
        action: Option<PluginCmd>,
    },
    /// Inspect, initialize, or reset the customizable system prompt
    Prompt {
        /// Action: show | path | init | reset (defaults to show)
        action: Option<String>,
    },
    /// List recent Neo sessions
    Sessions {
        /// Number of recent sessions to show
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,
        /// Show sessions across all directories (default: current directory only)
        #[arg(short = 'a', long)]
        all: bool,
    },
    /// Check Neo environment, config, auth, tools, plugins, and sandbox health
    Doctor,
    /// Attach an image to the active Neo session for the next turn
    View {
        /// Path to a PNG, JPEG, GIF, or WebP image
        path: PathBuf,
        /// Session directory (defaults to $NEO_SESSION)
        #[arg(long)]
        session: Option<PathBuf>,
    },
    /// Call configured MCP servers lazily from bash
    Mcp {
        #[command(subcommand)]
        action: McpCmd,
    },
    /// Expose Neo over ACP v1 JSON-RPC on stdio
    Acp {
        #[arg(long)]
        provider: Option<String>,
        #[arg(short = 'm', long)]
        model: Option<String>,
        #[arg(long)]
        subagents: bool,
        #[arg(long)]
        sandbox: bool,
    },
    /// Print token efficiency, cache hit rate, and cost summary across recent sessions
    Stats {
        /// Number of recent sessions to include
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Print version
    Version,
}

#[derive(Debug, Subcommand)]
enum PluginCmd {
    /// List discovered user and trusted project plugins
    List,
    /// Enable a plugin in ~/.neo/config.json
    Enable { name: String },
    /// Disable a plugin in ~/.neo/config.json
    Disable { name: String },
    /// Show details for a discovered plugin
    Info { name: String },
    /// Scaffold a new plugin in ~/.neo/plugins/<name>/
    Init { name: String },
}

#[derive(Debug, Subcommand)]
enum McpCmd {
    /// List configured MCP server names
    Servers,
    /// List tools exposed by a server
    Tools { server: String },
    /// Call a tool on a server with a JSON arguments object
    Call {
        server: String,
        tool: String,
        #[arg(default_value = "{}")]
        args: String,
    },
}

fn main() {
    if let Err(err) = run() {
        eprintln!("neo: {err}");
        std::process::exit(1);
    }
}

fn run_async(fut: impl std::future::Future<Output = Result<()>>) -> Result<()> {
    build_runtime()?.block_on(fut)
}

#[inline(never)]
fn build_runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Runtime::new()?)
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let home = neo_home();

    if let Some(cmd) = cli.command {
        return match cmd {
            Commands::Version => {
                println!("neo {VERSION}");
                Ok(())
            }
            Commands::Login {
                provider,
                new_account,
                no_browser,
            } => run_async(handle_login(
                &home,
                provider.as_deref(),
                new_account,
                no_browser,
            )),
            Commands::Logout => run_async(async move {
                let store = AuthStore::new(home);
                let client = reqwest::Client::new();
                let revoked = store.logout_chatgpt(&client).await?;
                println!(
                    "Signed out of ChatGPT{}.",
                    if revoked { " (token revoked)" } else { "" }
                );
                Ok(())
            }),
            Commands::Model {
                name,
                provider,
                list,
            } => run_async(handle_model_cmd(
                &home,
                name.as_deref(),
                provider.as_deref(),
                list,
            )),
            Commands::Tools { action, name } => {
                handle_tools_cmd(&home, action.as_deref(), name.as_deref())
            }
            Commands::Plugins { action } => {
                let cwd = std::env::current_dir()?;
                let trusted = is_trusted_dir(&home, &cwd);
                handle_plugins_cmd(&home, &cwd, trusted, action)
            }
            Commands::Prompt { action } => {
                let cwd = std::env::current_dir()?;
                let trusted = is_trusted_dir(&home, &cwd);
                handle_prompt_cmd(&home, &cwd, trusted, action.as_deref())
            }
            Commands::Sessions { limit, all } => {
                let cwd = std::env::current_dir()?;
                print_sessions(&home, &cwd, limit, all);
                Ok(())
            }
            Commands::Doctor => {
                let cwd = std::env::current_dir()?;
                run_doctor(&home, &cwd)
            }
            Commands::View { path, session } => {
                let sdir = session
                    .or_else(|| std::env::var("NEO_SESSION").ok().map(PathBuf::from))
                    .ok_or_else(|| {
                        NeoError::Message(
                            "NEO_SESSION is not set; pass --session or run from inside Neo".into(),
                        )
                    })?;
                let cfg = Config::load_global(&home)?;
                let msg = queue_image_view(&sdir, &path, cfg.image_max_bytes)?;
                println!("{msg}");
                Ok(())
            }
            Commands::Mcp { action } => {
                let cwd = std::env::current_dir()?;
                let trusted = is_trusted_dir(&home, &cwd);
                let cfg = Config::load_global(&home)?;
                let servers = effective_mcp_servers(&home, &cwd, trusted, &cfg);
                match action {
                    McpCmd::Servers => {
                        for name in servers.keys() {
                            println!("{name}");
                        }
                        Ok(())
                    }
                    McpCmd::Tools { server } => run_async(async move {
                        let out = neo::mcp::list_tools_from(&servers, &server).await?;
                        println!("{out}");
                        Ok(())
                    }),
                    McpCmd::Call { server, tool, args } => {
                        let parsed: serde_json::Value = serde_json::from_str(&args)?;
                        run_async(async move {
                            let out =
                                neo::mcp::call_tool_from(&servers, &server, &tool, parsed).await?;
                            println!("{out}");
                            Ok(())
                        })
                    }
                }
            }
            Commands::Acp {
                provider,
                model,
                subagents,
                sandbox,
            } => {
                let mut cfg = Config::load_global(&home)?;
                if let Some(p) = provider {
                    validate_provider(&p)?;
                    cfg.apply_provider_defaults(&p);
                }
                if let Some(m) = model {
                    cfg.model = m;
                }
                if subagents {
                    cfg.enable_tool("subagent");
                }
                cfg.sandbox = cfg.sandbox || sandbox;
                run_async(neo::acp::run_stdio(home, cfg))
            }
            Commands::Stats { limit } => {
                print_stats(&home, limit);
                Ok(())
            }
        };
    }

    run_async(run_agent(cli, home))
}

async fn run_agent(cli: Cli, home: PathBuf) -> Result<()> {
    if cli.json && cli.prompt.is_none() {
        return Err(NeoError::Message("--json requires -p/--prompt".into()));
    }

    let cwd = std::env::current_dir()?;
    let (session_dir, mut cfg) = if let Some(dir) = cli.session {
        let scfg_path = dir.join("config.json");
        let cfg = if scfg_path.is_file() {
            Config::load_file(&scfg_path)?
        } else {
            let mut c = Config::load_global(&home)?;
            c.workdir = cwd.clone();
            c
        };
        (dir, cfg)
    } else if cli.continue_last {
        let dir = find_latest_session(&home, &cwd).ok_or_else(|| {
            NeoError::Message("no previous session found for this directory".into())
        })?;
        let scfg_path = dir.join("config.json");
        let cfg = if scfg_path.is_file() {
            Config::load_file(&scfg_path)?
        } else {
            let mut c = Config::load_global(&home)?;
            c.workdir = cwd.clone();
            c
        };
        (dir, cfg)
    } else {
        let mut cfg = Config::load_global(&home)?;
        cfg.workdir = if cli.worktree {
            let wt = create_worktree(&home, &cwd)?;
            if !cli.json {
                eprintln!("[neo] worktree: {}", wt.display());
            }
            wt
        } else {
            cwd.clone()
        };
        (new_session_dir(&home)?, cfg)
    };

    if let Some(p) = &cli.provider {
        validate_provider(p)?;
        cfg.apply_provider_defaults(p);
    }
    if let Some(m) = cli.model {
        cfg.model = m;
    }
    if let Some(base) = cli.api_base {
        cfg.api_base = base;
    }
    if let Some(env_name) = cli.api_key_env {
        cfg.api_key_env = env_name;
    }
    if let Some(auth) = cli.auth {
        validate_auth_mode(&auth)?;
        cfg.auth = auth;
    }
    if let Some(effort) = cli.effort {
        validate_effort(&effort)?;
        cfg.reasoning_effort = Some(effort);
    }
    if let Some(tools) = cli.tools {
        let mut parsed_tools = Vec::new();
        for raw in tools {
            let t = raw.trim();
            if t.is_empty() {
                continue;
            }
            if t != "bash" && !is_optional_tool(t) {
                return Err(NeoError::Message(format!(
                    "unknown tool `{t}` (supported: bash, subagent)"
                )));
            }
            if !parsed_tools.iter().any(|x| x == t) {
                parsed_tools.push(t.to_string());
            }
        }
        if !parsed_tools.iter().any(|x| x == "bash") {
            parsed_tools.insert(0, "bash".to_string());
        }
        cfg.tools = parsed_tools;
    }
    if cli.subagents {
        cfg.enable_tool("subagent");
    }
    if let Some(sp) = cli.system_prompt {
        cfg.system_prompt = Some(sp);
        cfg.system_prompt_file = None;
    }
    if let Some(spf) = cli.system_prompt_file {
        cfg.system_prompt_file = Some(spf);
        cfg.system_prompt = None;
    }
    if let Some(append) = cli.append_system_prompt {
        cfg.system_prompt_append = Some(append);
    }
    if let Some(af) = cli.agents_file {
        cfg.agents_file = af;
    }
    for name in cli.enable_plugin {
        cfg.enable_plugin(&name);
    }
    for name in cli.disable_plugin {
        cfg.disable_plugin(&name);
    }
    if let Some(mt) = cli.max_turns {
        cfg.max_turns = mt;
    }
    if let Some(mc) = cli.max_cost {
        cfg.max_cost_usd = Some(mc);
    }
    if cli.sandbox {
        cfg.sandbox = true;
    }
    cfg.allow_env.extend(cli.allow_env);

    let workdir = cfg.workdir.clone();
    let trusted = if cli.trust {
        true
    } else {
        resolve_trust(&home, &workdir, &cfg.agents_file, cli.prompt.is_none())?
    };
    let mut agent = Agent::open(home, session_dir, cfg)?;
    agent.set_trusted(trusted);
    agent.save_config()?;

    if let Some(raw_prompt) = cli.prompt {
        let prompt = if raw_prompt == "-" {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf)?;
            buf
        } else {
            raw_prompt
        };
        if prompt.trim().is_empty() {
            return Err(NeoError::Message(
                "prompt cannot be empty; pass a non-empty string to `-p`".into(),
            ));
        }
        let (tx, mut rx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = tx.send(true);
        });

        if cli.json {
            let started = Instant::now();
            write_ndjson_line(&json!({
                "type": "init",
                "version": VERSION,
                "session_id": agent.meta.session_id,
                "model": agent.cfg.model,
                "provider": agent.cfg.provider,
                "workdir": agent.cfg.workdir,
                "trusted": trusted,
                "tools": agent.effective_tools_for_session(),
            }))?;

            let mut on_event = |ev: AgentEvent| {
                let payload = agent_event_to_json(ev);
                let _ = write_ndjson_line(&payload);
            };
            let outcome = agent
                .submit(&prompt, trusted, &[], &mut on_event, &mut rx)
                .await;
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let m = &agent.meta;
            let total_tokens = m.input_tokens.saturating_add(m.output_tokens);

            match outcome {
                Ok(res) => {
                    let is_error = res.status != "done";
                    let err_msg = if is_error {
                        Some(format!("ended with status: {}", res.status))
                    } else {
                        None
                    };
                    write_ndjson_line(&json!({
                        "type": "result",
                        "status": res.status,
                        "is_error": is_error,
                        "reply": res.reply,
                        "error": err_msg,
                        "model": m.model,
                        "provider": m.provider,
                        "session_id": m.session_id,
                        "turns": m.turn,
                        "model_calls": m.model_calls,
                        "bash_calls": m.bash_calls,
                        "duration_ms": duration_ms,
                        "usage": {
                            "input_tokens": m.input_tokens,
                            "cached_tokens": m.cached_tokens,
                            "cache_write_tokens": m.cache_write_tokens,
                            "output_tokens": m.output_tokens,
                            "reasoning_tokens": m.reasoning_tokens,
                            "total_tokens": total_tokens,
                        },
                        "cost_usd": m.cost_usd,
                        "cost_known": m.cost_known,
                    }))?;
                    if let Some(msg) = err_msg {
                        return Err(NeoError::Message(msg));
                    }
                    Ok(())
                }
                Err(err) => {
                    let status = if matches!(err, NeoError::Cancelled) {
                        "cancelled"
                    } else {
                        "error"
                    };
                    let _ = write_ndjson_line(&json!({
                        "type": "result",
                        "status": status,
                        "is_error": true,
                        "reply": "",
                        "error": err.to_string(),
                        "model": m.model,
                        "provider": m.provider,
                        "session_id": m.session_id,
                        "turns": m.turn,
                        "model_calls": m.model_calls,
                        "bash_calls": m.bash_calls,
                        "duration_ms": duration_ms,
                        "usage": {
                            "input_tokens": m.input_tokens,
                            "cached_tokens": m.cached_tokens,
                            "cache_write_tokens": m.cache_write_tokens,
                            "output_tokens": m.output_tokens,
                            "reasoning_tokens": m.reasoning_tokens,
                            "total_tokens": total_tokens,
                        },
                        "cost_usd": m.cost_usd,
                        "cost_known": m.cost_known,
                    }));
                    Err(err)
                }
            }
        } else {
            let mut on_event = |ev: AgentEvent| match ev {
                AgentEvent::ModelCallStart { .. }
                | AgentEvent::TextDelta(_)
                | AgentEvent::ReasoningDelta(_)
                | AgentEvent::ToolArgsDelta(_) => {}
                AgentEvent::ToolStart { description, .. } => {
                    eprintln!("● bash · {description}");
                }
                AgentEvent::ToolEnd {
                    exit_code,
                    killed,
                    duration_s,
                    ..
                } => {
                    if killed {
                        eprintln!("  ✗ killed after timeout ({duration_s:.1}s)");
                    } else if exit_code != 0 {
                        eprintln!("  ✗ exit {exit_code} ({duration_s:.1}s)");
                    } else {
                        eprintln!("  ✓ {duration_s:.1}s");
                    }
                }
                AgentEvent::SubagentStart { id, description } => {
                    eprintln!("◆ subagent [{id}] · {description}");
                }
                AgentEvent::SubagentEnd {
                    id,
                    turns,
                    bash_calls,
                    duration_s,
                    ok,
                    ..
                } => {
                    let mark = if ok { "✓" } else { "✗" };
                    eprintln!(
                        "  {mark} subagent [{id}] · {turns} turns · {bash_calls} bash · {duration_s:.1}s"
                    );
                }
                AgentEvent::TranscriptEdited { before, after } => {
                    eprintln!("↺ transcript.json edited ({before} -> {after} items)");
                }
                AgentEvent::StatusLine(line) => {
                    eprintln!("{line}");
                }
                AgentEvent::Notice(msg) => {
                    eprintln!("! {msg}");
                }
            };
            let res = agent
                .submit(&prompt, trusted, &[], &mut on_event, &mut rx)
                .await?;
            println!("{}", res.reply);
            if res.status != "done" {
                return Err(NeoError::Message(format!(
                    "ended with status: {}",
                    res.status
                )));
            }
            Ok(())
        }
    } else {
        neo::repl::run_interactive(agent, trusted).await
    }
}

fn write_ndjson_line(value: &serde_json::Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn agent_event_to_json(ev: AgentEvent) -> serde_json::Value {
    match ev {
        AgentEvent::ModelCallStart { turn } => json!({
            "type": "turn_start",
            "turn": turn,
        }),
        AgentEvent::TextDelta(delta) => json!({
            "type": "text_delta",
            "delta": delta,
        }),
        AgentEvent::ReasoningDelta(delta) => json!({
            "type": "reasoning_delta",
            "delta": delta,
        }),
        AgentEvent::ToolArgsDelta(bytes) => json!({
            "type": "tool_args_delta",
            "bytes": bytes,
        }),
        AgentEvent::ToolStart {
            name,
            description,
            command,
        } => json!({
            "type": "tool_start",
            "name": name,
            "description": description,
            "command": command,
        }),
        AgentEvent::ToolEnd {
            name,
            exit_code,
            killed,
            duration_s,
            output_file,
            preview,
        } => json!({
            "type": "tool_end",
            "name": name,
            "exit_code": exit_code,
            "killed": killed,
            "duration_s": duration_s,
            "output_file": output_file,
            "preview": preview,
        }),
        AgentEvent::SubagentStart { id, description } => json!({
            "type": "subagent_start",
            "id": id,
            "description": description,
        }),
        AgentEvent::SubagentEnd {
            id,
            description,
            turns,
            bash_calls,
            duration_s,
            cost_usd,
            ok,
        } => json!({
            "type": "subagent_end",
            "id": id,
            "description": description,
            "turns": turns,
            "bash_calls": bash_calls,
            "duration_s": duration_s,
            "cost_usd": cost_usd,
            "ok": ok,
        }),
        AgentEvent::TranscriptEdited { before, after } => json!({
            "type": "transcript_edited",
            "before": before,
            "after": after,
        }),
        AgentEvent::StatusLine(line) => json!({
            "type": "status_line",
            "line": line,
        }),
        AgentEvent::Notice(message) => json!({
            "type": "notice",
            "message": message,
        }),
    }
}

async fn handle_model_cmd(
    home: &std::path::Path,
    name: Option<&str>,
    provider: Option<&str>,
    list: bool,
) -> Result<()> {
    let mut cfg = Config::load_global(home)?;
    if let Some(model_name) = name {
        let prov = provider.or_else(|| {
            KNOWN_MODELS
                .iter()
                .find(|(m, _)| *m == model_name)
                .map(|(_, p)| *p)
        });
        if let Some(p) = prov {
            validate_provider(p)?;
            cfg.apply_provider_defaults(p);
        }
        cfg.model = model_name.to_string();
        cfg.save_global(home)?;
        println!("Default model set to {} ({}).", cfg.model, cfg.provider);
        return Ok(());
    }

    let store = AuthStore::new(home.to_path_buf());
    let auth_state = if store.plan_signs(&cfg.provider, &cfg.auth, &cfg.api_base, &cfg.api_key_env)
    {
        "ChatGPT subscription"
    } else if store.resolve_api_key(&cfg.api_key_env).is_some() {
        &cfg.api_key_env
    } else {
        "not signed in"
    };
    println!("model:    {}", cfg.model);
    println!("provider: {} ({})", cfg.provider, cfg.api_base);
    println!(
        "effort:   {}",
        cfg.reasoning_effort.as_deref().unwrap_or("default")
    );
    println!("auth:     {auth_state}");
    println!("tools:    {}", cfg.tools.join(", "));

    if list {
        let client = reqwest::Client::new();
        let token = store
            .credentials(
                &client,
                &cfg.provider,
                &cfg.auth,
                &cfg.api_base,
                &cfg.api_key_env,
                None,
            )
            .await
            .ok()
            .and_then(|(t, _)| t);
        match fetch_remote_models(&client, &cfg, token.as_deref()).await {
            Ok(models) if !models.is_empty() => {
                println!("\nAvailable models from {}:", cfg.api_base);
                for (slug, display) in models {
                    let mark = if slug == cfg.model { "*" } else { " " };
                    if display == slug {
                        println!(" {mark} {slug}");
                    } else {
                        println!(" {mark} {slug} ({display})");
                    }
                }
                return Ok(());
            }
            Ok(_) => {}
            Err(e) => eprintln!("(could not fetch remote model list: {e}; showing built-in list)"),
        }
    }

    println!("\nKnown models (set with `neo model <name> [provider]`):");
    for (m, p) in KNOWN_MODELS {
        let mark = if *m == cfg.model { "*" } else { " " };
        println!(" {mark} {:<20} {p}", m);
    }
    Ok(())
}

fn handle_tools_cmd(
    home: &std::path::Path,
    action: Option<&str>,
    name: Option<&str>,
) -> Result<()> {
    let mut cfg = Config::load_global(home)?;
    match (action, name) {
        (None, _) | (Some("list"), _) => {
            println!("  [on]  bash      Core execution tool (always enabled)");
            for (tool, desc) in OPTIONAL_TOOLS {
                let mark = if cfg.has_tool(tool) { "on " } else { "off" };
                println!("  [{mark}] {tool:<9} {desc}");
            }
            println!(
                "\nToggle optional tools: `neo tools enable <name>` | `neo tools disable <name>`"
            );
            Ok(())
        }
        (Some("enable"), Some(tool)) if is_optional_tool(tool) => {
            cfg.enable_tool(tool);
            cfg.save_global(home)?;
            println!(
                "Enabled `{tool}` in ~/.neo/config.json (tools: {}).",
                cfg.tools.join(", ")
            );
            Ok(())
        }
        (Some("enable"), Some("bash")) => {
            println!("`bash` is always enabled.");
            Ok(())
        }
        (Some("disable"), Some(tool)) if is_optional_tool(tool) => {
            cfg.disable_tool(tool);
            cfg.save_global(home)?;
            println!(
                "Disabled `{tool}` in ~/.neo/config.json (tools: {}).",
                cfg.tools.join(", ")
            );
            Ok(())
        }
        (Some("disable"), Some("bash")) => Err(NeoError::Message(
            "`bash` is the core execution tool and cannot be disabled".into(),
        )),
        _ => Err(NeoError::Message(
            "usage: neo tools [list | enable <tool> | disable <tool>] (optional tools: subagent)"
                .into(),
        )),
    }
}

fn handle_plugins_cmd(
    home: &std::path::Path,
    cwd: &std::path::Path,
    trusted: bool,
    action: Option<PluginCmd>,
) -> Result<()> {
    let mut cfg = Config::load_global(home)?;
    match action.unwrap_or(PluginCmd::List) {
        PluginCmd::List => {
            let plugins = discover_plugins(home, cwd, trusted, &cfg);
            if plugins.is_empty() {
                println!("No plugins found.");
                println!(
                    "Create one with `neo plugins init <name>` (stored in ~/.neo/plugins/<name>/)."
                );
                return Ok(());
            }
            for p in plugins {
                let mark = if p.load_error.is_some() {
                    "err"
                } else if p.enabled {
                    "on "
                } else {
                    "off"
                };
                let desc = p
                    .load_error
                    .as_deref()
                    .or(p.manifest.description.as_deref())
                    .unwrap_or("");
                let caps = p.capabilities_summary();
                println!("  [{mark}] {:<18} {:<8} ({caps})  {desc}", p.name, p.scope);
            }
            println!("\nManage plugins: `neo plugins enable|disable|info|init <name>`");
            Ok(())
        }
        PluginCmd::Enable { name } => {
            cfg.enable_plugin(&name);
            cfg.save_global(home)?;
            println!("Enabled plugin `{name}` in ~/.neo/config.json.");
            Ok(())
        }
        PluginCmd::Disable { name } => {
            cfg.disable_plugin(&name);
            cfg.save_global(home)?;
            println!("Disabled plugin `{name}` in ~/.neo/config.json.");
            Ok(())
        }
        PluginCmd::Info { name } => {
            let plugins = discover_plugins(home, cwd, trusted, &cfg);
            let Some(p) = plugins.into_iter().find(|p| p.name == name) else {
                return Err(NeoError::Message(format!("plugin `{name}` not found")));
            };
            println!("name:        {}", p.name);
            println!(
                "status:      {}",
                if p.enabled { "enabled" } else { "disabled" }
            );
            println!("scope:       {}", p.scope);
            println!("path:        {}", p.dir.display());
            if let Some(v) = &p.manifest.version {
                println!("version:     {v}");
            }
            if let Some(d) = &p.manifest.description {
                println!("description: {d}");
            }
            if let Some(err) = &p.load_error {
                println!("error:       {err}");
            }
            let skills: Vec<String> = p.skills().into_iter().map(|s| s.name).collect();
            if !skills.is_empty() {
                println!("skills:      {}", skills.join(", "));
            }
            if !p.manifest.mcp_servers.is_empty() {
                let names: Vec<&str> = p.manifest.mcp_servers.keys().map(String::as_str).collect();
                println!("mcp:         {}", names.join(", "));
            }
            if !p.manifest.tools.is_empty() {
                println!("tools:       {}", p.manifest.tools.join(", "));
            }
            if let Some(hook) = p.resolved_pre_bash_hook() {
                println!("pre_bash:    {hook}");
            }
            if p.prompt_text().is_some() {
                println!("prompt:      yes");
            }
            Ok(())
        }
        PluginCmd::Init { name } => {
            let dir = scaffold_plugin(home, &name)?;
            println!("Created plugin `{name}` at {}", dir.display());
            println!(
                "Edit {}/plugin.json to configure skills, MCP servers, prompt snippets, or hooks.",
                dir.display()
            );
            Ok(())
        }
    }
}

fn handle_prompt_cmd(
    home: &std::path::Path,
    cwd: &std::path::Path,
    trusted: bool,
    action: Option<&str>,
) -> Result<()> {
    let mut cfg = Config::load_global(home)?;
    cfg.workdir = cwd.to_path_buf();
    let user_prompt_path = home.join("prompt.md");

    match action.unwrap_or("show") {
        "show" => {
            let (base, source) = resolve_base_system_prompt(home, &cfg)?;
            let plugins = active_plugins(home, cwd, trusted, &cfg);
            let tools = effective_tools(&cfg, &plugins);
            let tools_line = if tools.iter().any(|t| t == "subagent") {
                "Tools: bash, subagent."
            } else {
                "Tool: bash."
            };
            let plugin_prompts = effective_plugin_prompts(&plugins);
            let rendered = render_system_prompt(
                &base,
                &cfg,
                &plugin_prompts,
                tools_line,
                &home.join("sessions/<id>/transcript.json"),
                &default_neo_bin(),
            );
            println!("source: {source}");
            if let Some(append) = &cfg.system_prompt_append {
                println!("append: {} chars", append.chars().count());
            }
            if !plugin_prompts.is_empty() {
                let names: Vec<&str> = plugin_prompts.iter().map(|(n, _)| n.as_str()).collect();
                println!("plugin prompts: {}", names.join(", "));
            }
            println!(
                "length: {} words ({} chars)\n---\n{}",
                rendered.split_whitespace().count(),
                rendered.chars().count(),
                rendered
            );
            Ok(())
        }
        "path" => {
            println!("{}", user_prompt_path.display());
            Ok(())
        }
        "init" => {
            if user_prompt_path.exists() {
                println!(
                    "Custom prompt already exists at {}",
                    user_prompt_path.display()
                );
            } else {
                write_atomic(&user_prompt_path, DEFAULT_PROMPT.as_bytes())?;
                println!(
                    "Wrote default system prompt to {}\nEdit this file to customize Neo's system prompt globally.",
                    user_prompt_path.display()
                );
            }
            Ok(())
        }
        "reset" => {
            cfg.system_prompt = None;
            cfg.system_prompt_file = None;
            cfg.system_prompt_append = None;
            cfg.save_global(home)?;
            if user_prompt_path.exists() {
                println!(
                    "Cleared prompt overrides in ~/.neo/config.json.\nNote: {} still exists; remove it to return to the built-in default.",
                    user_prompt_path.display()
                );
            } else {
                println!("Reset system prompt to built-in default.");
            }
            Ok(())
        }
        other => Err(NeoError::Message(format!(
            "unknown prompt action `{other}` (use: show | path | init | reset)"
        ))),
    }
}

fn print_sessions(home: &std::path::Path, cwd: &std::path::Path, limit: usize, all: bool) {
    let filtered = collect_session_metas_for_workdir(home, (!all).then_some(cwd), limit);

    if filtered.is_empty() {
        println!(
            "No sessions found{}.",
            if all {
                ""
            } else {
                " for this directory (try `neo sessions --all`)"
            }
        );
        return;
    }

    println!(
        "{:<24} {:<18} {:>5} {:>7}  WORKDIR",
        "SESSION", "MODEL", "TURNS", "COST"
    );
    for (name, m) in filtered {
        let cost = if m.cost_known {
            format!("${:.2}", m.cost_usd)
        } else {
            "-".into()
        };
        println!(
            "{:<24} {:<18} {:>5} {:>7}  {}",
            truncate_chars(&name, 24),
            truncate_chars(&m.model, 18),
            m.turn,
            cost,
            m.workdir.display()
        );
    }
    println!(
        "\nResume latest here: `neo -c`  |  Resume specific: `neo --session ~/.neo/sessions/<id>`"
    );
}

fn run_doctor(home: &std::path::Path, cwd: &std::path::Path) -> Result<()> {
    println!("neo doctor · v{VERSION}");
    println!("  binary:   {}", default_neo_bin());
    println!("  home:     {}", home.display());
    println!("  workdir:  {}", cwd.display());

    let cfg_path = home.join("config.json");
    let cfg = match Config::load_global(home) {
        Ok(c) => {
            if cfg_path.exists() {
                println!("  config:   ok ({})", cfg_path.display());
            } else {
                println!("  config:   defaults (no {})", cfg_path.display());
            }
            c
        }
        Err(e) => {
            println!("  config:   ERROR ({e})");
            return Err(e);
        }
    };

    let mut hard_errors: Vec<String> = Vec::new();

    let store = AuthStore::new(home.to_path_buf());
    let auth_state = if store.plan_signs(&cfg.provider, &cfg.auth, &cfg.api_base, &cfg.api_key_env)
    {
        "ok (ChatGPT subscription)".to_string()
    } else if store.resolve_api_key(&cfg.api_key_env).is_some() {
        format!("ok ({})", cfg.api_key_env)
    } else if cfg.auth == "none" {
        "ok (auth disabled)".to_string()
    } else {
        format!("not signed in (run `neo login` or set {})", cfg.api_key_env)
    };
    println!("  auth:     {auth_state}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ap = store.auth_path();
        if let Ok(meta) = std::fs::metadata(&ap) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                println!(
                    "    ! WARNING: {} has mode {:04o}; run `chmod 600 {}`",
                    ap.display(),
                    mode,
                    ap.display()
                );
            }
        }
    }
    println!("  model:    {} ({})", cfg.model, cfg.provider);

    let trusted = is_trusted_dir(home, cwd);
    println!(
        "  trust:    {}",
        if trusted { "trusted" } else { "untrusted" }
    );

    match resolve_base_system_prompt(home, &cfg) {
        Ok((_, src)) => println!("  prompt:   {src}"),
        Err(e) => {
            println!("  prompt:   ERROR ({e})");
            hard_errors.push(format!("prompt: {e}"));
        }
    }
    let agents_status = if cfg.agents_file.trim().is_empty() {
        "disabled".to_string()
    } else if let Some(p) = resolve_agents_file(cwd, &cfg.agents_file) {
        format!("{} (found)", p.display())
    } else {
        format!("{} (not present)", cfg.agents_file)
    };
    println!("  agents:   {agents_status}");

    let plugins = discover_plugins(home, cwd, trusted, &cfg);
    let enabled_plugins: Vec<_> = plugins
        .iter()
        .filter(|p| p.enabled && p.load_error.is_none())
        .collect();
    let tools = effective_tools(&cfg, &plugins);
    println!("  tools:    {}", tools.join(", "));
    println!(
        "  plugins:  {} enabled / {} discovered",
        enabled_plugins.len(),
        plugins.len()
    );
    for p in &plugins {
        if let Some(err) = &p.load_error {
            println!("    ! plugin `{}`: {err}", p.name);
        }
    }

    let bash_ok = find_in_path("bash");
    println!("  bash:     {}", if bash_ok { "ok" } else { "MISSING" });
    if !bash_ok {
        hard_errors.push("bash not found in PATH".to_string());
    }

    let sandbox_bin = if cfg!(target_os = "macos") {
        "sandbox-exec"
    } else {
        "bwrap"
    };
    let sandbox_ok = find_in_path(sandbox_bin);
    let sandbox_mode = if cfg.sandbox { "on" } else { "off" };
    println!(
        "  sandbox:  {sandbox_mode}, {} ({sandbox_bin}, restricts writes only)",
        if sandbox_ok {
            "available"
        } else {
            "unavailable"
        }
    );
    let write_roots = sandbox_write_roots(cwd, None)
        .into_iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    println!("  writes:   {write_roots} (+ session dir & TMPDIR when --sandbox is active)");
    if cfg.allow_env.is_empty() {
        println!(
            "  env:      pattern scrubbing active (*KEY*, *SECRET*, *TOKEN*, *PASSWORD*, *CREDENTIAL*, *PRIVATE*, *AUTH*)"
        );
    } else {
        println!(
            "  env:      pattern scrubbing active; allow_env passthrough: {}",
            cfg.allow_env.join(", ")
        );
    }
    if !hard_errors.is_empty() {
        return Err(NeoError::Message(format!(
            "doctor found blocking issue(s): {}",
            hard_errors.join("; ")
        )));
    }
    Ok(())
}

async fn handle_login(
    home: &std::path::Path,
    provider: Option<&str>,
    new_account: bool,
    no_browser: bool,
) -> Result<()> {
    let store = AuthStore::new(home.to_path_buf());
    match provider {
        None | Some("chatgpt") => {
            let client = reqwest::Client::new();
            let acct = store
                .login_chatgpt(&client, new_account, no_browser)
                .await?;
            println!(
                "Signed in to ChatGPT as {}.",
                acct.email.as_deref().unwrap_or(&acct.subject)
            );
            Ok(())
        }
        Some(other) => {
            let (env_name, suggested_model) = match other {
                "openai" => ("OPENAI_API_KEY", Some("gpt-6-astra")),
                "anthropic" => ("ANTHROPIC_API_KEY", Some("claude-sonnet-5-5")),
                "gemini" => ("GEMINI_API_KEY", Some("gemini-4-neon")),
                "openrouter" => ("OPENROUTER_API_KEY", Some("deepseek-v4-pro")),
                custom => (custom, None),
            };
            eprint!("Paste value for {env_name}: ");
            io::stderr().flush()?;
            let key = read_secret_line()?;
            let trimmed = key.trim();
            if trimmed.is_empty() {
                return Err(NeoError::Message("empty key; nothing saved".into()));
            }
            store.set_api_key(env_name, Some(trimmed))?;
            println!("Saved {env_name} in {}.", store.auth_path().display());
            if let Some(model) = suggested_model {
                let active_env = Config::load_global(home)
                    .ok()
                    .map(|c| c.api_key_env)
                    .unwrap_or_else(|| "OPENAI_API_KEY".to_string());
                if active_env != env_name {
                    println!("Next: `neo model {model}` to switch your default provider.");
                }
            }
            Ok(())
        }
    }
}

fn validate_provider(provider: &str) -> Result<()> {
    match provider {
        "openai-responses" | "anthropic" | "openai-chat" | "gemini" | "openrouter" => Ok(()),
        other => Err(NeoError::Message(format!(
            "unknown provider `{other}` (valid: openai-responses, anthropic, openai-chat, gemini, openrouter)"
        ))),
    }
}

fn validate_auth_mode(auth: &str) -> Result<()> {
    match auth {
        "auto" | "chatgpt" | "api_key" | "none" => Ok(()),
        other => Err(NeoError::Message(format!(
            "unknown auth mode `{other}` (valid: auto, chatgpt, api_key, none)"
        ))),
    }
}

fn validate_effort(effort: &str) -> Result<()> {
    match effort {
        "low" | "medium" | "high" => Ok(()),
        other => Err(NeoError::Message(format!(
            "unknown reasoning effort `{other}` (valid: low, medium, high)"
        ))),
    }
}

fn find_in_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(bin);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 != 0 {
                    return true;
                }
            }
            #[cfg(not(unix))]
            {
                return true;
            }
        }
    }
    false
}

fn read_secret_line() -> Result<String> {
    if !io::stdin().is_terminal() {
        let mut key = String::new();
        io::stdin().read_line(&mut key)?;
        return Ok(key);
    }
    struct RawModeGuard;
    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
    crossterm::terminal::enable_raw_mode()?;
    let _guard = RawModeGuard;
    let mut buf = String::new();
    loop {
        match crossterm::event::read()? {
            crossterm::event::Event::Key(k)
                if matches!(
                    k.kind,
                    crossterm::event::KeyEventKind::Press | crossterm::event::KeyEventKind::Repeat
                ) =>
            {
                match (k.code, k.modifiers) {
                    (crossterm::event::KeyCode::Enter, _) => {
                        eprintln!();
                        return Ok(buf);
                    }
                    (
                        crossterm::event::KeyCode::Char('c'),
                        crossterm::event::KeyModifiers::CONTROL,
                    )
                    | (crossterm::event::KeyCode::Esc, _) => {
                        eprintln!();
                        return Err(NeoError::Cancelled);
                    }
                    (crossterm::event::KeyCode::Backspace, _) => {
                        buf.pop();
                    }
                    (crossterm::event::KeyCode::Char(c), m)
                        if !m.contains(crossterm::event::KeyModifiers::CONTROL) =>
                    {
                        buf.push(c);
                    }
                    _ => {}
                }
            }
            crossterm::event::Event::Paste(text) => {
                buf.push_str(text.trim_matches(['\r', '\n']));
            }
            _ => {}
        }
    }
}

fn resolve_trust(
    home: &std::path::Path,
    workdir: &std::path::Path,
    agents_file: &str,
    interactive: bool,
) -> Result<bool> {
    if is_trusted_dir(home, workdir) {
        return Ok(true);
    }
    let has_repo_context = resolve_agents_file(workdir, agents_file).is_some()
        || workdir.join(".neo").join("skills").is_dir()
        || workdir.join(".neo").join("plugins").is_dir();
    if !has_repo_context || !interactive || !io::stdin().is_terminal() {
        return Ok(false);
    }
    let agents_label = if agents_file.trim().is_empty() {
        "AGENTS.md"
    } else {
        agents_file.trim()
    };
    eprint!(
        "Trust {} to load its {agents_label}, .neo/skills, and .neo/plugins? [y/N]: ",
        workdir.display()
    );
    io::stderr().flush()?;
    let mut ans = String::new();
    io::stdin().read_line(&mut ans)?;
    if matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        trust_dir(home, workdir)?;
        return Ok(true);
    }
    Ok(false)
}

fn print_stats(home: &std::path::Path, limit: usize) {
    let metas = collect_session_metas(home, limit);
    if metas.is_empty() {
        println!("No sessions recorded yet.");
        return;
    }
    let mut total_in = 0u64;
    let mut total_cached = 0u64;
    let mut total_out = 0u64;
    let mut total_cost = 0.0f64;
    let mut total_bash = 0u64;

    println!(
        "{:<24} {:<18} {:>5} {:>5} {:>9} {:>6} {:>7}",
        "SESSION", "MODEL", "TURNS", "BASH", "IN TOK", "CACHE", "COST"
    );
    for (name, m) in &metas {
        total_in += m.input_tokens;
        total_cached += m.cached_tokens;
        total_out += m.output_tokens;
        total_cost += m.cost_usd;
        total_bash += m.bash_calls;
        let cache_pct = (m.cached_tokens * 100)
            .checked_div(m.input_tokens)
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "-".into());
        let cost = if m.cost_known {
            format!("${:.2}", m.cost_usd)
        } else {
            "-".into()
        };
        println!(
            "{:<24} {:<18} {:>5} {:>5} {:>9} {:>6} {:>7}",
            truncate_chars(name, 24),
            truncate_chars(&m.model, 18),
            m.turn,
            m.bash_calls,
            m.input_tokens,
            cache_pct,
            cost
        );
    }
    let overall_cache = (total_cached * 100).checked_div(total_in).unwrap_or(0);
    println!(
        "\nTotals ({} sessions): {} bash calls | in {} (cached {}%) | out {} | ${:.2}",
        metas.len(),
        total_bash,
        total_in,
        overall_cache,
        total_out,
        total_cost
    );
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}
