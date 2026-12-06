//! Neo Terminal-First Agent Control Plane CLI and workspace TUI.

#![forbid(unsafe_code)]

mod app;
mod cli;
mod tui;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use neo_daemon::{Daemon, DaemonClient, DaemonConfig, ensure_daemon_running, worktree};
use neo_protocol::{
    ClientCmd, DaemonMsg, ThreadSummary, ToolCallStatus, TranscriptItem, WorkspaceConfig,
    default_socket_path, find_in_path, neo_state_dir,
};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

use crate::app::App;
use crate::cli::{ApproveArgs, Cli, Command, DiffArgs, LogsArgs, LsArgs, NewArgs};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        None => {
            let socket = resolve_socket_path(cli.socket)?;
            let state_dir = resolve_state_dir(None)?;
            run_ui(socket, state_dir, None).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Ui(args)) => {
            let socket = resolve_socket_path(cli.socket)?;
            let state_dir = resolve_state_dir(None)?;
            run_ui(socket, state_dir, args.thread).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Daemon(args)) => {
            let socket = resolve_socket_path(cli.socket)?;
            let state_dir = resolve_state_dir(args.state_dir)?;
            run_daemon(socket, state_dir).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Ls(args)) => {
            let socket = resolve_socket_path(cli.socket)?;
            run_ls(socket, args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::New(args)) => {
            let socket = resolve_socket_path(cli.socket)?;
            let state_dir = resolve_state_dir(None)?;
            run_new(socket, state_dir, args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Logs(args)) => {
            let socket = resolve_socket_path(cli.socket)?;
            run_logs(socket, args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Diff(args)) => {
            let socket = resolve_socket_path(cli.socket)?;
            run_diff(socket, args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Approve(args)) => {
            let socket = resolve_socket_path(cli.socket)?;
            run_approve(socket, args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::StopDaemon) => {
            let socket = resolve_socket_path(cli.socket)?;
            run_stop_daemon(socket).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Doctor) => {
            let socket = resolve_socket_path(cli.socket)?;
            let state_dir = resolve_state_dir(None)?;
            Ok(run_doctor(&socket, &state_dir).await)
        }
        Some(Command::Version) => {
            println!("neo {VERSION}");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn current_dir() -> Result<PathBuf, String> {
    std::env::current_dir().map_err(|err| format!("failed to determine current directory: {err}"))
}

fn resolve_socket_path(override_path: Option<PathBuf>) -> Result<PathBuf, String> {
    match override_path {
        Some(p) => Ok(p),
        None => default_socket_path().map_err(|err| err.to_string()),
    }
}

fn resolve_state_dir(override_path: Option<PathBuf>) -> Result<PathBuf, String> {
    match override_path {
        Some(p) => Ok(p),
        None => neo_state_dir().map_err(|err| err.to_string()),
    }
}

/// Loads `WorkspaceConfig` checking:
/// 1. `<cwd>/.neo/workspace.yaml`
/// 2. `<state_dir>/workspace.yaml` (supports `NEO_STATE_DIR` and `--state-dir`)
/// 3. `$HOME/.neo/workspace.yaml` (unless `NEO_STATE_DIR` is explicitly set)
/// 4. Defaults
fn load_workspace_config(cwd: &Path, state_dir: &Path) -> Result<WorkspaceConfig, String> {
    let local = cwd.join(".neo").join("workspace.yaml");
    if local.is_file() {
        return WorkspaceConfig::load_from(cwd, None).map_err(|err| err.to_string());
    }

    let state_cfg = state_dir.join("workspace.yaml");
    if state_cfg.is_file() {
        return read_workspace_yaml(&state_cfg);
    }

    if std::env::var_os("NEO_STATE_DIR").is_some_and(|v| !v.is_empty()) {
        return Ok(WorkspaceConfig::default());
    }

    WorkspaceConfig::load(cwd).map_err(|err| err.to_string())
}

fn read_workspace_yaml(path: &Path) -> Result<WorkspaceConfig, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read config {}: {err}", path.display()))?;
    let mut cfg: WorkspaceConfig = if content.trim().is_empty() {
        WorkspaceConfig::default()
    } else {
        serde_yaml_ng::from_str(&content)
            .map_err(|err| format!("invalid YAML in {}: {err}", path.display()))?
    };
    cfg.source = path.display().to_string();
    Ok(cfg)
}

async fn connect_or_autostart(socket_path: &Path) -> Result<DaemonClient, String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("failed to resolve neo binary path: {err}"))?;
    ensure_daemon_running(socket_path, &exe)
        .await
        .map_err(|err| format!("failed to start neo daemon: {err}"))?;
    DaemonClient::connect(socket_path).await.map_err(|err| {
        format!(
            "failed to connect to daemon at {}: {err}",
            socket_path.display()
        )
    })
}

async fn run_daemon(socket_path: PathBuf, state_dir: PathBuf) -> Result<(), String> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let cwd = current_dir()?;
    let workspace_config = load_workspace_config(&cwd, &state_dir)?;
    let config = DaemonConfig {
        socket_path,
        state_dir,
        workspace_config,
        version: VERSION.to_string(),
    };

    let cancel = CancellationToken::new();
    spawn_signal_handler(cancel.clone());

    Daemon::new(config)
        .serve(cancel)
        .await
        .map_err(|err| format!("daemon exited with error: {err}"))
}

fn spawn_signal_handler(cancel: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut term = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(sig) = term.as_mut() {
                        sig.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                () = cancel.cancelled() => return,
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                () = cancel.cancelled() => return,
            }
        }
        cancel.cancel();
    });
}

async fn run_ui(
    socket_path: PathBuf,
    state_dir: PathBuf,
    initial_thread: Option<String>,
) -> Result<(), String> {
    let cwd = current_dir()?;
    let cfg = load_workspace_config(&cwd, &state_dir)?;
    let client = connect_or_autostart(&socket_path).await?;
    let app = App::new(
        cwd,
        cfg.default_worktree,
        cfg.default_harness,
        initial_thread,
    );
    tui::run_tui(client, app).await
}

async fn run_ls(socket_path: PathBuf, args: LsArgs) -> Result<(), String> {
    let mut client = connect_or_autostart(&socket_path).await?;
    client
        .send(&ClientCmd::ListThreads)
        .await
        .map_err(|err| err.to_string())?;

    let threads = loop {
        match client.recv().await {
            Some(DaemonMsg::Threads { threads }) => break threads,
            Some(DaemonMsg::Error { message }) => return Err(message),
            Some(_) => continue,
            None => return Err("daemon closed connection before replying".to_string()),
        }
    };

    if args.json {
        let json = serde_json::to_string_pretty(&threads).map_err(|err| err.to_string())?;
        println!("{json}");
    } else {
        print_threads_table(&threads);
    }
    Ok(())
}

fn print_threads_table(threads: &[ThreadSummary]) {
    if threads.is_empty() {
        println!("No threads.");
        return;
    }

    let rows: Vec<[String; 7]> = threads
        .iter()
        .map(|t| {
            let diff = if t.diff_stats.is_empty() {
                "-".to_string()
            } else {
                format!("+{} -{}", t.diff_stats.insertions, t.diff_stats.deletions)
            };
            [
                t.id.clone(),
                t.status.to_string(),
                t.harness_id.clone(),
                t.model.clone().unwrap_or_else(|| "-".to_string()),
                diff,
                t.branch.clone().unwrap_or_else(|| "-".to_string()),
                t.title.clone(),
            ]
        })
        .collect();

    let headers = [
        "ID", "STATUS", "HARNESS", "MODEL", "DIFF", "BRANCH", "TITLE",
    ];
    let mut widths: [usize; 7] = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }

    println!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {:<w5$}  {}",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        headers[5],
        headers[6],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
        w5 = widths[5],
    );
    for row in &rows {
        println!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {:<w5$}  {}",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            row[5],
            row[6],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
        );
    }
}

async fn run_new(socket_path: PathBuf, state_dir: PathBuf, args: NewArgs) -> Result<(), String> {
    let cwd = current_dir()?;
    let cfg = load_workspace_config(&cwd, &state_dir)?;
    let mut client = connect_or_autostart(&socket_path).await?;

    let harness_id = match args.harness {
        Some(id) => id,
        None => {
            client
                .send(&ClientCmd::Hello)
                .await
                .map_err(|err| err.to_string())?;
            let harnesses = loop {
                match client.recv().await {
                    Some(DaemonMsg::Welcome { harnesses, .. }) => break harnesses,
                    Some(DaemonMsg::Error { message }) => return Err(message),
                    Some(_) => continue,
                    None => return Err("daemon closed connection during Hello".to_string()),
                }
            };
            let preferred = cfg
                .default_harness
                .as_deref()
                .and_then(|def| harnesses.iter().find(|h| h.id == def && h.available))
                .or_else(|| harnesses.iter().find(|h| h.available));
            match preferred {
                Some(spec) => spec.id.clone(),
                None => {
                    return Err(
                        "no available agent harnesses found; run 'neo doctor' to inspect".into(),
                    );
                }
            }
        }
    };

    let use_worktree = if args.no_worktree {
        false
    } else {
        cfg.default_worktree
    };
    let prompt_joined = args.prompt.join(" ");
    let initial_prompt = if prompt_joined.trim().is_empty() {
        None
    } else {
        Some(prompt_joined)
    };

    client
        .send(&ClientCmd::CreateThread {
            harness_id,
            cwd: cwd.clone(),
            use_worktree,
            title: args.title,
            model: args.model,
            initial_prompt,
        })
        .await
        .map_err(|err| err.to_string())?;
    // Sequential barrier so initial_prompt dispatch completes before returning.
    client
        .send(&ClientCmd::Ping)
        .await
        .map_err(|err| err.to_string())?;

    let mut created: Option<ThreadSummary> = None;
    loop {
        match client.recv().await {
            Some(DaemonMsg::ThreadCreated { summary }) => {
                if created.is_none() {
                    created = Some(summary);
                }
            }
            Some(DaemonMsg::Pong) => break,
            Some(DaemonMsg::Error { message }) => return Err(message),
            Some(_) => continue,
            None => return Err("daemon closed connection while creating thread".to_string()),
        }
    }

    let summary = created.ok_or_else(|| "daemon did not return created thread".to_string())?;
    if args.attach {
        drop(client);
        run_ui(socket_path, state_dir, Some(summary.id)).await?;
    } else {
        println!("{}", summary.id);
    }
    Ok(())
}

async fn run_logs(socket_path: PathBuf, args: LogsArgs) -> Result<(), String> {
    let mut client = connect_or_autostart(&socket_path).await?;
    client
        .send(&ClientCmd::GetThread {
            thread_id: args.thread_id,
        })
        .await
        .map_err(|err| err.to_string())?;

    let (summary, items) = loop {
        match client.recv().await {
            Some(DaemonMsg::ThreadDetail { summary, items, .. }) => break (summary, items),
            Some(DaemonMsg::Error { message }) => return Err(message),
            Some(_) => continue,
            None => return Err("daemon closed connection before replying".to_string()),
        }
    };

    print_transcript(&summary, &items);
    Ok(())
}

fn print_transcript(summary: &ThreadSummary, items: &[TranscriptItem]) {
    let branch = summary
        .branch
        .as_deref()
        .map(|b| format!(" branch={b}"))
        .unwrap_or_default();
    println!(
        "# {} ({}) [{}] status={}{}",
        summary.title, summary.id, summary.harness_id, summary.status, branch
    );
    if items.is_empty() {
        println!("(no transcript items yet)");
        return;
    }
    println!();

    for item in items {
        match item {
            TranscriptItem::User { text, .. } => {
                println!("User:");
                println!("{text}");
                println!();
            }
            TranscriptItem::Assistant { text, thinking, .. } => {
                if !thinking.trim().is_empty() {
                    println!("[thinking]");
                    for line in thinking.lines() {
                        println!("  {line}");
                    }
                }
                if !text.is_empty() {
                    println!("Assistant:");
                    println!("{text}");
                }
                println!();
            }
            TranscriptItem::Tool {
                title,
                status,
                output,
                diff,
                ..
            } => {
                let status_str = match status {
                    ToolCallStatus::Running => "running",
                    ToolCallStatus::Completed => "done",
                    ToolCallStatus::Failed => "failed",
                };
                println!("▸ {title} [{status_str}]");
                if let Some(out) = output
                    && !out.trim().is_empty()
                {
                    for line in out.lines() {
                        println!("  {line}");
                    }
                }
                if let Some(d) = diff
                    && !d.trim().is_empty()
                {
                    for line in d.lines() {
                        println!("  {line}");
                    }
                }
                println!();
            }
            TranscriptItem::System { text, .. } => {
                println!("[system] {text}");
                println!();
            }
        }
    }
}

async fn run_diff(socket_path: PathBuf, args: DiffArgs) -> Result<(), String> {
    let mut client = connect_or_autostart(&socket_path).await?;
    client
        .send(&ClientCmd::GetDiff {
            thread_id: args.thread_id,
        })
        .await
        .map_err(|err| err.to_string())?;

    let unified = loop {
        match client.recv().await {
            Some(DaemonMsg::Diff { unified, .. }) => break unified,
            Some(DaemonMsg::Error { message }) => return Err(message),
            Some(_) => continue,
            None => return Err("daemon closed connection before replying".to_string()),
        }
    };

    if unified.trim().is_empty() {
        println!("(no uncommitted changes)");
        return Ok(());
    }

    let color = should_use_color();
    print_unified_diff(&unified, color);
    Ok(())
}

fn should_use_color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn print_unified_diff(unified: &str, color: bool) {
    if !color {
        print!("{unified}");
        if !unified.ends_with('\n') {
            println!();
        }
        return;
    }

    for line in unified.lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
            println!("\x1b[1;33m{line}\x1b[0m");
        } else if line.starts_with("@@") {
            println!("\x1b[36m{line}\x1b[0m");
        } else if line.starts_with('+') {
            println!("\x1b[32m{line}\x1b[0m");
        } else if line.starts_with('-') {
            println!("\x1b[31m{line}\x1b[0m");
        } else {
            println!("{line}");
        }
    }
}

async fn run_approve(socket_path: PathBuf, args: ApproveArgs) -> Result<(), String> {
    let mut client = connect_or_autostart(&socket_path).await?;
    client
        .send(&ClientCmd::GetThread {
            thread_id: args.thread_id.clone(),
        })
        .await
        .map_err(|err| err.to_string())?;

    let summary = loop {
        match client.recv().await {
            Some(DaemonMsg::ThreadDetail { summary, .. }) => break summary,
            Some(DaemonMsg::Error { message }) => return Err(message),
            Some(_) => continue,
            None => return Err("daemon closed connection before replying".to_string()),
        }
    };

    let Some(perm) = summary.pending_permissions.first() else {
        return Err(format!(
            "no pending permission requests on thread '{}'",
            args.thread_id
        ));
    };

    let allow = !args.deny;
    let option_id = perm
        .options
        .iter()
        .find(|o| o.allow == allow)
        .map(|o| o.id.clone());

    client
        .send(&ClientCmd::ResolvePermission {
            thread_id: args.thread_id,
            permission_id: perm.id.clone(),
            allow,
            option_id,
        })
        .await
        .map_err(|err| err.to_string())?;
    client
        .send(&ClientCmd::Ping)
        .await
        .map_err(|err| err.to_string())?;

    loop {
        match client.recv().await {
            Some(DaemonMsg::Pong) => break,
            Some(DaemonMsg::Error { message }) => return Err(message),
            Some(_) => continue,
            None => return Err("daemon closed connection while resolving permission".to_string()),
        }
    }

    let verb = if allow { "Approved" } else { "Denied" };
    println!("{verb} {} ({})", perm.id, perm.title);
    Ok(())
}

async fn run_stop_daemon(socket_path: PathBuf) -> Result<(), String> {
    let Ok(mut client) = DaemonClient::connect(&socket_path).await else {
        println!("neo daemon is not running");
        return Ok(());
    };

    client
        .send(&ClientCmd::ShutdownDaemon)
        .await
        .map_err(|err| err.to_string())?;

    loop {
        match client.recv().await {
            Some(DaemonMsg::ActionResult { message, .. }) => {
                println!("{message}");
                return Ok(());
            }
            Some(DaemonMsg::Error { message }) => return Err(message),
            Some(_) => continue,
            None => {
                println!("neo daemon stopped");
                return Ok(());
            }
        }
    }
}

async fn run_doctor(socket_path: &Path, state_dir: &Path) -> ExitCode {
    let color = should_use_color();
    let cwd = match current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            print_check("FAIL", &format!("working directory: {err}"), color);
            return ExitCode::FAILURE;
        }
    };

    println!("neo doctor (v{VERSION})");
    println!();

    // 1. Config check.
    let (config_ok, cfg) = match load_workspace_config(&cwd, state_dir) {
        Ok(cfg) => {
            print_check(
                "PASS",
                &format!(
                    "config: {} (default_worktree={})",
                    cfg.source, cfg.default_worktree
                ),
                color,
            );
            (true, Some(cfg))
        }
        Err(err) => {
            print_check("FAIL", &format!("config: {err}"), color);
            (false, None)
        }
    };

    // 2. Harnesses discovery check.
    let mut has_available_harness = false;
    if let Some(ref cfg) = cfg {
        let harnesses = cfg.resolve_harnesses();
        let avail_count = harnesses.iter().filter(|h| h.available).count();
        has_available_harness = avail_count > 0;
        if has_available_harness {
            print_check(
                "PASS",
                &format!("harnesses: {avail_count}/{} available", harnesses.len()),
                color,
            );
        } else {
            print_check(
                "FAIL",
                "harnesses: none installed (install 'agy', 'codex', 'claude-agent-acp', 'gemini', or configure workspace.yaml)",
                color,
            );
        }
        for spec in &harnesses {
            let status = if spec.available {
                "installed"
            } else {
                "not found"
            };
            let level = if spec.available { "PASS" } else { "WARN" };
            print_check(
                level,
                &format!(
                    "  harness {:<12} [{}] {} ({})",
                    spec.id, spec.protocol, spec.label, status
                ),
                color,
            );
        }
    }

    // 3. Git availability & current repo root.
    let path_var = std::env::var_os("PATH");
    if find_in_path("git", path_var.as_deref()) {
        match worktree::repo_root(&cwd).await {
            Some(root) => print_check(
                "PASS",
                &format!("git: available (repo root: {})", root.display()),
                color,
            ),
            None => print_check(
                "WARN",
                "git: available (current directory is not inside a git repository)",
                color,
            ),
        }
    } else {
        print_check("FAIL", "git: not found in PATH", color);
    }

    // 4. Daemon socket status.
    if UnixStream::connect(socket_path).await.is_ok() {
        print_check(
            "PASS",
            &format!("daemon: running ({})", socket_path.display()),
            color,
        );
    } else {
        print_check(
            "PASS",
            &format!(
                "daemon: idle ({}; auto-starts on demand)",
                socket_path.display()
            ),
            color,
        );
    }

    // 5. State dir check.
    if state_dir.is_dir() {
        print_check(
            "PASS",
            &format!("state dir: {} (exists)", state_dir.display()),
            color,
        );
    } else if state_dir.exists() {
        print_check(
            "FAIL",
            &format!(
                "state dir: {} exists but is not a directory",
                state_dir.display()
            ),
            color,
        );
    } else {
        print_check(
            "PASS",
            &format!(
                "state dir: {} (will be created on first run)",
                state_dir.display()
            ),
            color,
        );
    }

    if config_ok && has_available_harness {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_check(level: &str, message: &str, color: bool) {
    if !color {
        println!("[{level}] {message}");
        return;
    }
    let code = match level {
        "PASS" => "32",
        "WARN" => "33",
        "FAIL" => "31",
        _ => "0",
    };
    println!("\x1b[1;{code}m[{level}]\x1b[0m {message}");
}
