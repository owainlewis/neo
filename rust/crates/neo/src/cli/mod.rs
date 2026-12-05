//! The command line: dispatch, composition and product policy. Port of
//! `cmd/neo`.

mod args;
mod chat;
mod doctor;
mod headless;
pub mod io;
mod prompt;
mod provider;
mod sessions;
mod tabwriter;

use std::path::Path;

use neo_base::{logx, Ctx};
use neo_support::config::Config;
use neo_support::profile::{self, Profile};
use serde_json::json;
use tokio::signal::unix::{signal, SignalKind};

use io::{Output, Streams};

/// The version, fixed at build time through the `NEO_VERSION` environment
/// variable. Local builds say `dev`.
pub const VERSION: &str = match option_env!("NEO_VERSION") {
    Some(version) => version,
    None => "dev",
};

const USAGE_TEXT: &str = include_str!("prompts/usage.txt");

/// Process-lifetime setup and teardown around a command.
pub struct Lifecycle {
    pub init: Box<dyn FnOnce() -> Result<(), String>>,
    pub close: Box<dyn FnOnce()>,
}

impl Lifecycle {
    /// Debug logging configured from `NEO_LOG`.
    pub fn logging() -> Self {
        Lifecycle {
            init: Box::new(|| {
                logx::init_from_env().map_err(|err| neo_base::atomicfile::strerror(&err))
            }),
            close: Box::new(logx::close),
        }
    }
}

/// Run one command and return the process exit code. Owns setup and cleanup,
/// so cleanup is never skipped on failure.
pub async fn execute(args: Vec<String>, streams: Streams, life: Lifecycle) -> i32 {
    if let Err(err) = (life.init)() {
        streams.err.line(format!("warning: NEO_LOG: {err}"));
    }
    let code = run(args, streams).await;
    (life.close)();
    code
}

/// The testable command boundary: owns signal handling, dispatches one
/// command and returns its exit code without terminating the process.
pub async fn run(args: Vec<String>, streams: Streams) -> i32 {
    let ctx = Ctx::background().with_cancel();
    let signals = tokio::spawn(cancel_on_signal(ctx.clone()));
    let code = dispatch(&ctx, args, streams).await;
    signals.abort();
    code
}

/// SIGINT or SIGTERM cancels the root context; the command then unwinds and
/// reports what it had done.
async fn cancel_on_signal(ctx: Ctx) {
    let (Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        return;
    };
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    ctx.cancel();
    // Keep both handlers installed so a second signal does not kill the
    // process while it is unwinding.
    loop {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    }
}

async fn dispatch(ctx: &Ctx, args: Vec<String>, streams: Streams) -> i32 {
    logx::debug("neo start", &[("args", logx::safe_any(&json!(args)))]);

    // --agent is global: it selects the system prompt, not a subcommand, so it
    // is pulled out before dispatch and works with both chat and run.
    let (args, agent_name) = match args::take_agent_flag(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            streams.err.line(message);
            return 2;
        }
    };

    // `neo` with no subcommand defaults to chat, the common case.
    let Some(command) = args.first() else {
        return chat::run_chat(ctx, &agent_name, streams).await;
    };
    match command.as_str() {
        "chat" => chat::run_chat(ctx, &agent_name, streams).await,
        "run" => headless::run_headless(ctx, &args[1..], &agent_name, streams).await,
        "agents" => run_agents(&streams),
        "sessions" => sessions::run_sessions(ctx, &args[1..], &streams),
        "doctor" => doctor::run_doctor(&streams.out),
        "resume" => match args.get(1) {
            Some(id) => chat::resume_session(ctx, id, &agent_name, streams).await,
            None => {
                streams.err.line("usage: neo resume <session-id>");
                2
            }
        },
        "login" => provider::run_login(ctx, &streams).await,
        "logout" => provider::run_logout(&streams),
        "-v" | "--version" | "version" => {
            print_version(&streams.out);
            0
        }
        "-h" | "--help" | "help" => {
            streams.out.line(USAGE_TEXT);
            0
        }
        unknown => {
            logx::debug("neo unknown command", &[("command", json!(unknown))]);
            streams.err.line(format!("unknown command: {unknown}"));
            streams.out.line(USAGE_TEXT);
            2
        }
    }
}

fn print_version(out: &Output) {
    out.line(format!("neo version {VERSION}"));
}

fn run_agents(streams: &Streams) -> i32 {
    let cwd = prompt::getwd().unwrap_or_default();
    let found = match profile::list(&cwd) {
        Ok(found) => found,
        Err(err) => {
            streams.err.line(format!("agents: {err}"));
            return 1;
        }
    };
    if found.is_empty() {
        streams.out.line(
            "No agents defined. Create one at ~/.neo/agents/<name>.md or .neo/agents/<name>.md",
        );
        return 0;
    }
    let table: String = found
        .iter()
        .map(|profile| format!("{}\t{}\n", profile.name, profile.path.display()))
        .collect();
    streams.out.write(&tabwriter::format(&table));
    0
}

fn load_config(err_out: &Output) -> Option<Config> {
    match Config::load() {
        Ok(cfg) => Some(cfg),
        Err(err) => {
            err_out.line(format!("config: {err}"));
            None
        }
    }
}

/// Resolve `--agent`. An unknown name is fatal: continuing with the built-in
/// coding prompt would make a typo look like a working session.
fn load_profile(cwd: &Path, name: &str, err_out: &Output) -> Option<Profile> {
    if name.is_empty() {
        return Some(Profile::default());
    }
    match profile::load(cwd, name) {
        Ok(profile) => Some(profile),
        Err(err) => {
            err_out.line(err.to_string());
            None
        }
    }
}

#[cfg(test)]
mod tests;
