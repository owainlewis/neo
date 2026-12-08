#![forbid(unsafe_code)]

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tokio::sync::watch;

use neo::agent::{Agent, AgentEvent};
use neo::auth::{AuthStore, neo_home};
use neo::providers::{KNOWN_MODELS, fetch_remote_models};
use neo::session::{
    Config, collect_session_metas, create_worktree, find_latest_session, is_trusted_dir,
    new_session_dir, queue_image_view, trust_dir,
};
use neo::{NeoError, Result, VERSION};

#[derive(Debug, Parser)]
#[command(
    name = "neo",
    version = VERSION,
    about = "Ultra-minimalist coding agent harness"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Run headless with a single prompt and print the final reply to stdout
    #[arg(short = 'p', long = "prompt")]
    prompt: Option<String>,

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

    /// Run inside a fresh git worktree
    #[arg(long)]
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
        /// Action: enable | disable (omit to show current tools)
        action: Option<String>,
        /// Tool name (e.g. subagent)
        name: Option<String>,
    },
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

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("neo: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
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
            } => handle_login(&home, provider.as_deref(), new_account, no_browser).await,
            Commands::Logout => {
                let store = AuthStore::new(home);
                let client = reqwest::Client::new();
                let revoked = store.logout_chatgpt(&client).await?;
                println!(
                    "Signed out of ChatGPT{}.",
                    if revoked { " (token revoked)" } else { "" }
                );
                Ok(())
            }
            Commands::Model {
                name,
                provider,
                list,
            } => handle_model_cmd(&home, name.as_deref(), provider.as_deref(), list).await,
            Commands::Tools { action, name } => {
                handle_tools_cmd(&home, action.as_deref(), name.as_deref())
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
                let cfg = Config::load_global(&home)?;
                match action {
                    McpCmd::Servers => {
                        for name in cfg.mcp_servers.keys() {
                            println!("{name}");
                        }
                        Ok(())
                    }
                    McpCmd::Tools { server } => {
                        let out = neo::mcp::list_tools(&cfg, &server).await?;
                        println!("{out}");
                        Ok(())
                    }
                    McpCmd::Call { server, tool, args } => {
                        let parsed: serde_json::Value = serde_json::from_str(&args)?;
                        let out = neo::mcp::call_tool(&cfg, &server, &tool, parsed).await?;
                        println!("{out}");
                        Ok(())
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
                    cfg.apply_provider_defaults(&p);
                }
                if let Some(m) = model {
                    cfg.model = m;
                }
                if subagents {
                    cfg.enable_tool("subagent");
                }
                cfg.sandbox = cfg.sandbox || sandbox;
                neo::acp::run_stdio(home, cfg).await
            }
            Commands::Stats { limit } => {
                print_stats(&home, limit);
                Ok(())
            }
        };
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
            eprintln!("[neo] worktree: {}", wt.display());
            wt
        } else {
            cwd.clone()
        };
        (new_session_dir(&home)?, cfg)
    };

    if let Some(p) = &cli.provider {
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
        cfg.auth = auth;
    }
    if let Some(effort) = cli.effort {
        cfg.reasoning_effort = Some(effort);
    }
    if let Some(tools) = cli.tools {
        cfg.tools = tools
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if !cfg.has_tool("bash") {
            cfg.tools.insert(0, "bash".to_string());
        }
    }
    if cli.subagents {
        cfg.enable_tool("subagent");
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
    let trusted = resolve_trust(&home, &workdir, cli.prompt.is_none())?;
    let mut agent = Agent::open(home, session_dir, cfg)?;
    agent.save_config()?;

    if let Some(prompt) = cli.prompt {
        let (tx, mut rx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = tx.send(true);
        });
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
    } else {
        neo::repl::run_interactive(agent, trusted).await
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
                false,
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
        (None, _) => {
            println!("enabled tools: {}", cfg.tools.join(", "));
            println!("optional tools: subagent (enable with `neo tools enable subagent`)");
            Ok(())
        }
        (Some("enable"), Some("subagent")) => {
            cfg.enable_tool("subagent");
            cfg.save_global(home)?;
            println!(
                "Enabled `subagent` tool in ~/.neo/config.json (tools: {}).",
                cfg.tools.join(", ")
            );
            Ok(())
        }
        (Some("disable"), Some("subagent")) => {
            cfg.disable_tool("subagent");
            cfg.save_global(home)?;
            println!(
                "Disabled `subagent` tool in ~/.neo/config.json (tools: {}).",
                cfg.tools.join(", ")
            );
            Ok(())
        }
        (Some("disable"), Some("bash")) => Err(NeoError::Message(
            "`bash` is the core execution tool and cannot be disabled".into(),
        )),
        _ => Err(NeoError::Message(
            "usage: neo tools [enable|disable] subagent".into(),
        )),
    }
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
            let env_name = match other {
                "openai" => "OPENAI_API_KEY",
                "anthropic" => "ANTHROPIC_API_KEY",
                "gemini" => "GEMINI_API_KEY",
                "openrouter" => "OPENROUTER_API_KEY",
                custom => custom,
            };
            eprint!("Paste value for {env_name}: ");
            io::stderr().flush()?;
            let mut key = String::new();
            io::stdin().read_line(&mut key)?;
            let trimmed = key.trim();
            if trimmed.is_empty() {
                return Err(NeoError::Message("empty key; nothing saved".into()));
            }
            store.set_api_key(env_name, Some(trimmed))?;
            println!("Saved {env_name} in {}.", store.auth_path().display());
            Ok(())
        }
    }
}

fn resolve_trust(
    home: &std::path::Path,
    workdir: &std::path::Path,
    interactive: bool,
) -> Result<bool> {
    if is_trusted_dir(home, workdir) {
        return Ok(true);
    }
    let has_repo_context = workdir.join("AGENTS.md").is_file()
        || workdir.join("CLAUDE.md").is_file()
        || workdir.join(".neo").join("skills").is_dir();
    if !has_repo_context || !interactive || !io::stdin().is_terminal() {
        return Ok(false);
    }
    eprint!(
        "Trust {} to load its AGENTS.md and .neo/skills? [y/N]: ",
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
            &name[..name.len().min(24)],
            &m.model[..m.model.len().min(18)],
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
