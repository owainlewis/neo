use std::collections::VecDeque;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::{Agent, AgentEvent, TurnResult};
use crate::bash::sandbox_write_roots;
use crate::plugins::{
    OPTIONAL_TOOLS, active_plugins, discover_plugins, effective_skills, is_optional_tool,
};
use crate::providers::{KNOWN_MODELS, default_context_window, fetch_remote_models};
use crate::session::{
    Config, active_instruction_files, collect_session_metas_for_workdir, load_skill_prompt,
    new_session_dir,
};
use crate::{NeoError, Result, VERSION};

const BUILTIN_SLASH_COMMANDS: &[&str] = &[
    "/model",
    "/prompt",
    "/tools",
    "/plugins",
    "/skills",
    "/effort",
    "/sandbox",
    "/verbose",
    "/sessions",
    "/context",
    "/stats",
    "/login",
    "/new",
    "/clear",
    "/help",
    "/exit",
];

// Restrained foreground-only palette (zero opaque fills so transparent terminals stay glass-clean).
const C_MUTED: Color = Color::Indexed(245);
const C_FAINT: Color = Color::Indexed(240);
const C_ACCENT: Color = Color::Indexed(109); // calm sage-teal
const C_CODE: Color = Color::Indexed(152); // cool mist
const C_SAGE: Color = Color::Indexed(114); // soft sage green
const C_AMBER: Color = Color::Indexed(221); // warm amber
const C_CORAL: Color = Color::Indexed(203); // soft coral

const SPINNER_GLYPH: &str = "λ";
const SPINNER_COLORS: &[Color] = &[C_FAINT, C_MUTED, C_ACCENT, C_CODE, C_ACCENT, C_MUTED];

/// Colour of the pulsing spinner glyph: one palette step every 2 ticks.
fn spinner_color(tick: usize) -> Color {
    SPINNER_COLORS[(tick / 2) % SPINNER_COLORS.len()]
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl TerminalGuard {
    fn enter(workdir: &Path) -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        let setup = (|| -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
            execute!(
                stdout,
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture
            )?;
            let name = workdir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("neo");
            let _ = write!(stdout, "\x1b]0;λ neo · {name}\x07");
            let _ = stdout.flush();
            let backend = CrosstermBackend::new(stdout);
            Ok(Terminal::new(backend)?)
        })();
        match setup {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                let mut out = io::stdout();
                let _ = execute!(
                    out,
                    DisableMouseCapture,
                    DisableBracketedPaste,
                    LeaveAlternateScreen,
                    Show
                );
                let _ = disable_raw_mode();
                Err(err)
            }
        }
    }

    fn suspend(&mut self) -> Result<()> {
        disable_raw_mode()?;
        execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        )?;
        self.terminal.show_cursor()?;
        Ok(())
    }

    fn resume(&mut self, workdir: &Path) -> Result<()> {
        enable_raw_mode()?;
        execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )?;
        let name = workdir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("neo");
        let _ = write!(self.terminal.backend_mut(), "\x1b]0;λ neo · {name}\x07");
        let _ = self.terminal.backend_mut().flush();
        self.terminal.clear()?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        );
        let _ = self.terminal.show_cursor();
    }
}

enum InputMsg {
    Key(KeyEvent),
    Paste(String),
    ScrollUp(usize),
    ScrollDown(usize),
    Resize,
}

#[derive(Clone)]
struct HeaderSnapshot {
    model: String,
    effort: String,
    dir: String,
    branch: Option<String>,
    auth_label: String,
    tools: String,
    active_plugins: usize,
    custom_prompt: bool,
    sandbox: bool,
    turn: u64,
    last_context_tokens: u64,
    context_window: Option<u64>,
    input_tokens: u64,
    cached_tokens: u64,
    cost_usd: f64,
    cost_known: bool,
}

impl HeaderSnapshot {
    fn from_agent(agent: &Agent, trusted: bool) -> Self {
        Self::from_agent_with_branch(agent, trusted, git_branch(&agent.cfg.workdir))
    }

    fn from_agent_with_branch(agent: &Agent, trusted: bool, branch: Option<String>) -> Self {
        let plugins = active_plugins(&agent.home, &agent.cfg.workdir, trusted, &agent.cfg);
        let eff_tools = agent.effective_tools_for_session();
        let custom_prompt = agent.prompt_source != "built-in default"
            || agent
                .cfg
                .system_prompt_append
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        Self {
            model: agent.cfg.model.clone(),
            effort: agent
                .cfg
                .reasoning_effort
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            dir: shorten_home(&agent.cfg.workdir),
            branch,
            auth_label: auth_status_label(agent),
            tools: eff_tools.join(", "),
            active_plugins: plugins.len(),
            custom_prompt,
            sandbox: agent.cfg.sandbox,
            turn: agent.meta.turn,
            last_context_tokens: agent.meta.last_context_tokens,
            context_window: agent
                .cfg
                .context_window
                .or_else(|| default_context_window(&agent.cfg.model)),
            input_tokens: agent.meta.input_tokens,
            cached_tokens: agent.meta.cached_tokens,
            cost_usd: agent.meta.cost_usd,
            cost_known: agent.meta.cost_known,
        }
    }
}

enum Block {
    User(String),
    Assistant {
        text: String,
        lines: Vec<Line<'static>>,
    },
    Tool {
        description: String,
        command: String,
        exit_code: i32,
        killed: bool,
        duration_s: f64,
        preview: String,
    },
    Subagent {
        description: String,
        turns: u64,
        bash_calls: u64,
        duration_s: f64,
        cost_usd: f64,
        ok: bool,
    },
    Note {
        glyph: &'static str,
        color: Color,
        text: String,
    },
    Plain(Vec<Line<'static>>),
}

impl Block {
    fn assistant(text: String) -> Self {
        let lines = render_markdown_lines(&text);
        Self::Assistant { text, lines }
    }
}

struct RunningState {
    started: Instant,
    label: String,
    tool_arg_bytes: usize,
    reasoning_buf: String,
    current_tool_desc: String,
    current_tool_cmd: String,
    active_subagents: usize,
    cancel_tx: watch::Sender<bool>,
    events_rx: mpsc::UnboundedReceiver<AgentEvent>,
    done_rx: oneshot::Receiver<(Agent, Result<TurnResult>)>,
}

struct App {
    blocks: Vec<Block>,
    input: String,
    cursor: usize, // byte offset in `input`
    history: Vec<String>,
    history_idx: Option<usize>,
    scroll_from_bottom: usize,
    last_max_scroll: usize,
    last_canvas_width: u16,
    pending_prompts: VecDeque<String>,
    verbose: bool,
    last_turn_s: Option<f64>,
    last_models: Vec<(String, Option<String>)>,
    slash_candidates: Vec<String>,
    header: HeaderSnapshot,
    spinner_tick: usize,
    last_ctrl_c: Option<Instant>,
    running: Option<RunningState>,
    should_quit: bool,
}

impl App {
    fn new(agent: &Agent, trusted: bool) -> Self {
        let history = load_history(&agent.home.join("history.txt"));
        let mut blocks = hydrate_blocks_from_items(&agent.items);
        if !blocks.is_empty() {
            let sid = agent
                .session_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session");
            blocks.insert(
                0,
                Block::Note {
                    glyph: "↺",
                    color: C_ACCENT,
                    text: format!("resumed {sid} · {} turn(s)", agent.meta.turn),
                },
            );
        }
        let mut app = Self {
            blocks,
            input: String::new(),
            cursor: 0,
            history,
            history_idx: None,
            scroll_from_bottom: 0,
            last_max_scroll: 0,
            last_canvas_width: 0,
            pending_prompts: VecDeque::new(),
            verbose: false,
            last_turn_s: None,
            last_models: Vec::new(),
            slash_candidates: Vec::new(),
            header: HeaderSnapshot::from_agent(agent, trusted),
            spinner_tick: 0,
            last_ctrl_c: None,
            running: None,
            should_quit: false,
        };
        app.refresh_slash_candidates(agent, trusted);
        app
    }

    fn refresh_slash_candidates(&mut self, agent: &Agent, trusted: bool) {
        let mut cmds: Vec<String> = BUILTIN_SLASH_COMMANDS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        for s in effective_skills(&agent.home, &agent.cfg.workdir, trusted, &agent.cfg) {
            let slash = format!("/{}", s.name);
            if !cmds.contains(&slash) {
                cmds.push(slash);
            }
        }
        self.slash_candidates = cmds;
    }

    fn insert_str(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        self.input.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
        self.history_idx = None;
    }

    fn push_note(&mut self, glyph: &'static str, color: Color, text: impl Into<String>) {
        self.blocks.push(Block::Note {
            glyph,
            color,
            text: text.into(),
        });
        self.scroll_from_bottom = 0;
    }

    fn push_note_preserve_scroll(
        &mut self,
        glyph: &'static str,
        color: Color,
        text: impl Into<String>,
    ) {
        self.blocks.push(Block::Note {
            glyph,
            color,
            text: text.into(),
        });
    }

    fn scroll_up(&mut self, lines: usize) {
        self.scroll_from_bottom = self
            .scroll_from_bottom
            .saturating_add(lines)
            .min(self.last_max_scroll);
    }

    fn scroll_down(&mut self, lines: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
    }

    fn push_assistant_delta(&mut self, delta: &str) {
        if let Some(Block::Assistant { text, lines }) = self.blocks.last_mut() {
            text.push_str(delta);
            *lines = render_markdown_lines(text);
        } else {
            self.blocks.push(Block::assistant(delta.to_string()));
        }
    }

    fn handle_agent_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::ModelCallStart { .. } => {
                if let Some(run) = self.running.as_mut() {
                    run.tool_arg_bytes = 0;
                    run.reasoning_buf.clear();
                    run.label = format!("thinking · {}", self.header.model);
                }
            }
            AgentEvent::ReasoningDelta(chunk) => {
                if let Some(run) = self.running.as_mut() {
                    run.reasoning_buf.push_str(&chunk);
                    if let Some(tail) = run
                        .reasoning_buf
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                    {
                        run.label = one_line(tail, 68);
                    }
                }
            }
            AgentEvent::ToolArgsDelta(n) => {
                if let Some(run) = self.running.as_mut() {
                    run.tool_arg_bytes += n;
                    let kb = run.tool_arg_bytes as f64 / 1024.0;
                    run.label = format!("preparing command · {kb:.1} KB");
                }
            }
            AgentEvent::TextDelta(delta) => {
                self.push_assistant_delta(&delta);
            }
            AgentEvent::ToolStart {
                description,
                command,
                ..
            } => {
                if let Some(run) = self.running.as_mut() {
                    run.current_tool_desc = description.clone();
                    run.current_tool_cmd = command;
                    run.label = description;
                }
            }
            AgentEvent::ToolEnd {
                exit_code,
                killed,
                duration_s,
                preview,
                ..
            } => {
                let (desc, cmd) = self
                    .running
                    .as_mut()
                    .map(|r| {
                        let d = if r.current_tool_desc.is_empty() {
                            "bash".to_string()
                        } else {
                            std::mem::take(&mut r.current_tool_desc)
                        };
                        let c = std::mem::take(&mut r.current_tool_cmd);
                        (d, c)
                    })
                    .unwrap_or_else(|| ("bash".to_string(), String::new()));
                self.blocks.push(Block::Tool {
                    description: desc,
                    command: cmd,
                    exit_code,
                    killed,
                    duration_s,
                    preview,
                });
            }
            AgentEvent::SubagentStart { description, .. } => {
                if let Some(run) = self.running.as_mut() {
                    run.active_subagents += 1;
                    run.label = if run.active_subagents == 1 {
                        format!("subagent · {description}")
                    } else {
                        format!("{} subagents running", run.active_subagents)
                    };
                }
            }
            AgentEvent::SubagentEnd {
                description,
                turns,
                bash_calls,
                duration_s,
                cost_usd,
                ok,
                ..
            } => {
                if let Some(run) = self.running.as_mut() {
                    run.active_subagents = run.active_subagents.saturating_sub(1);
                    if run.active_subagents > 0 {
                        run.label = format!("{} subagents running", run.active_subagents);
                    }
                }
                self.blocks.push(Block::Subagent {
                    description,
                    turns,
                    bash_calls,
                    duration_s,
                    cost_usd,
                    ok,
                });
            }
            AgentEvent::TranscriptEdited { before, after } => {
                self.push_note_preserve_scroll(
                    "↺",
                    C_MUTED,
                    format!("context pruned ({before} -> {after} items)"),
                );
            }
            AgentEvent::StatusLine(_) => {}
            AgentEvent::Notice(msg) => {
                self.push_note_preserve_scroll("!", C_AMBER, msg);
            }
        }
    }

    fn insert_char(&mut self, ch: char) {
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.history_idx = None;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = prev_char_boundary(&self.input, self.cursor);
        self.input.drain(prev..self.cursor);
        self.cursor = prev;
        self.history_idx = None;
    }

    fn delete_char(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let next = next_char_boundary(&self.input, self.cursor);
        self.input.drain(self.cursor..next);
        self.history_idx = None;
    }

    fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prefix = &self.input[..self.cursor];
        let trimmed = prefix.trim_end_matches(char::is_whitespace);
        let new_pos = trimmed
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        self.input.drain(new_pos..self.cursor);
        self.cursor = new_pos;
        self.history_idx = None;
    }

    fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_idx {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next);
        self.input = self.history[next].clone();
        self.cursor = self.input.len();
    }

    fn history_down(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_idx = None;
            self.input.clear();
            self.cursor = 0;
        } else {
            let next = idx + 1;
            self.history_idx = Some(next);
            self.input = self.history[next].clone();
            self.cursor = self.input.len();
        }
    }
}

fn spawn_input_reader(
    stop_flag: Arc<AtomicBool>,
    in_tx: mpsc::UnboundedSender<InputMsg>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => {
                    if let Ok(ev) = event::read() {
                        match ev {
                            Event::Key(k)
                                if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                            {
                                if in_tx.send(InputMsg::Key(k)).is_err() {
                                    break;
                                }
                            }
                            Event::Paste(text) => {
                                if in_tx.send(InputMsg::Paste(text)).is_err() {
                                    break;
                                }
                            }
                            Event::Mouse(m) => {
                                let scroll_msg = match m.kind {
                                    MouseEventKind::ScrollUp => Some(InputMsg::ScrollUp(3)),
                                    MouseEventKind::ScrollDown => Some(InputMsg::ScrollDown(3)),
                                    _ => None,
                                };
                                if let Some(msg) = scroll_msg
                                    && in_tx.send(msg).is_err()
                                {
                                    break;
                                }
                            }
                            Event::Resize(_, _) => {
                                let _ = in_tx.send(InputMsg::Resize);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(false) => {}
                Err(_) => break,
            }
        }
    })
}

pub async fn run_interactive(agent: Agent, trusted: bool) -> Result<()> {
    if !io::stdout().is_terminal() {
        return Err(NeoError::Message(
            "interactive mode requires a TTY; use `neo -p \"...\"` for non-interactive runs".into(),
        ));
    }

    let mut guard = TerminalGuard::enter(&agent.cfg.workdir)?;
    let mut app = App::new(&agent, trusted);
    let mut idle_agent: Option<Agent> = Some(agent);

    let mut stop_reader = Arc::new(AtomicBool::new(false));
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<InputMsg>();
    let mut reader_thread = spawn_input_reader(Arc::clone(&stop_reader), in_tx.clone());

    let mut tick = tokio::time::interval(Duration::from_millis(85));
    let mut dirty = true;

    while !app.should_quit {
        if dirty {
            guard.terminal.draw(|f| draw_ui(f, &mut app))?;
            dirty = false;
        }

        tokio::select! {
            _ = tick.tick() => {
                if app.running.is_some() {
                    app.spinner_tick = app.spinner_tick.wrapping_add(1);
                    dirty = true;
                }
                if poll_running(&mut app, &mut idle_agent, trusted) {
                    dirty = true;
                }
                if idle_agent.is_some()
                    && let Some(queued) = app.pending_prompts.pop_front()
                {
                    app.blocks.push(Block::User(queued.clone()));
                    app.scroll_from_bottom = 0;
                    start_turn(&mut app, &mut idle_agent, queued, trusted);
                    dirty = true;
                }
            }
            maybe_msg = in_rx.recv() => {
                let Some(msg) = maybe_msg else { break };
                dirty = true;
                match msg {
                    InputMsg::Resize => {}
                    InputMsg::ScrollUp(n) => app.scroll_up(n),
                    InputMsg::ScrollDown(n) => app.scroll_down(n),
                    InputMsg::Paste(text) => {
                        app.last_ctrl_c = None;
                        app.insert_str(&text);
                    }
                    InputMsg::Key(key) => {
                        if let Some(submitted) = handle_key(&mut app, key, guard.terminal.size().map(|s| s.height).unwrap_or(24)) {
                            let home_hist = idle_agent
                                .as_ref()
                                .map(|a| a.home.join("history.txt"))
                                .unwrap_or_else(|| crate::auth::neo_home().join("history.txt"));
                            app.history.push(submitted.clone());
                            append_history(&home_hist, &submitted);

                            if submitted.starts_with('/') {
                                if let Some(ref mut ag) = idle_agent {
                                    let prev_branch = app.header.branch.clone();
                                    match handle_slash(&submitted, ag, trusted, &mut app).await? {
                                        SlashOutcome::Exit => app.should_quit = true,
                                        SlashOutcome::Handled => {
                                            app.header = HeaderSnapshot::from_agent_with_branch(ag, trusted, prev_branch);
                                            app.refresh_slash_candidates(ag, trusted);
                                        }
                                        SlashOutcome::NewSession => {
                                            app.header = HeaderSnapshot::from_agent(ag, trusted);
                                            app.refresh_slash_candidates(ag, trusted);
                                        }
                                        SlashOutcome::Login => {
                                            // Suspend TUI cleanly so OAuth URL prints cleanly and Ctrl-C cancels immediately.
                                            stop_reader.store(true, Ordering::Relaxed);
                                            let _ = reader_thread.join();
                                            guard.suspend()?;
                                            let (cancel_tx, mut cancel_rx) = watch::channel(false);
                                            let login_res = tokio::select! {
                                                r = ag.store.login_chatgpt_cancellable(&ag.client, false, false, &mut cancel_rx) => r,
                                                _ = tokio::signal::ctrl_c() => {
                                                    let _ = cancel_tx.send(true);
                                                    Err(NeoError::Cancelled)
                                                }
                                            };
                                            guard.resume(&ag.cfg.workdir)?;
                                            stop_reader = Arc::new(AtomicBool::new(false));
                                            reader_thread = spawn_input_reader(Arc::clone(&stop_reader), in_tx.clone());
                                            match login_res {
                                                Ok(acct) => {
                                                    app.push_note(
                                                        "✓",
                                                        C_SAGE,
                                                        format!(
                                                            "signed in as {}",
                                                            acct.email.as_deref().unwrap_or(&acct.subject)
                                                        ),
                                                    );
                                                }
                                                Err(NeoError::Cancelled) => {
                                                    app.push_note("!", C_AMBER, "sign-in cancelled");
                                                }
                                                Err(err) => app.push_note("✗", C_CORAL, err.to_string()),
                                            }
                                            app.header = HeaderSnapshot::from_agent_with_branch(ag, trusted, prev_branch);
                                            app.refresh_slash_candidates(ag, trusted);
                                        }
                                        SlashOutcome::RunPrompt(expanded) => {
                                            app.header = HeaderSnapshot::from_agent_with_branch(ag, trusted, prev_branch);
                                            app.refresh_slash_candidates(ag, trusted);
                                            start_turn(&mut app, &mut idle_agent, expanded, trusted);
                                        }
                                    }
                                } else {
                                    app.push_note("!", C_AMBER, "wait for the current turn or press Esc to interrupt");
                                }
                            } else if idle_agent.is_some() {
                                app.blocks.push(Block::User(submitted.clone()));
                                app.scroll_from_bottom = 0;
                                start_turn(&mut app, &mut idle_agent, submitted, trusted);
                            } else {
                                app.pending_prompts.push_back(submitted.clone());
                                app.push_note("·", C_MUTED, "queued for next turn");
                            }
                        }
                    }
                }
                poll_running(&mut app, &mut idle_agent, trusted);
            }
        }
    }

    if let Some(run) = app.running.take() {
        let _ = run.cancel_tx.send(true);
    }
    stop_reader.store(true, Ordering::Relaxed);
    let _ = reader_thread.join();
    drop(guard);
    Ok(())
}

fn start_turn(app: &mut App, idle_agent: &mut Option<Agent>, prompt: String, trusted: bool) {
    let Some(mut ag) = idle_agent.take() else {
        return;
    };
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = oneshot::channel();
    let initial_label = format!("thinking · {}", ag.cfg.model);

    tokio::spawn(async move {
        let mut on_event = |ev: AgentEvent| {
            let _ = ev_tx.send(ev);
        };
        let res = ag
            .submit(&prompt, trusted, &[], &mut on_event, &mut cancel_rx)
            .await;
        let _ = done_tx.send((ag, res));
    });

    app.running = Some(RunningState {
        started: Instant::now(),
        label: initial_label,
        tool_arg_bytes: 0,
        reasoning_buf: String::new(),
        current_tool_desc: String::new(),
        current_tool_cmd: String::new(),
        active_subagents: 0,
        cancel_tx,
        events_rx: ev_rx,
        done_rx,
    });
}

fn poll_running(app: &mut App, idle_agent: &mut Option<Agent>, trusted: bool) -> bool {
    let mut drained = Vec::new();
    let mut finished = None;
    if let Some(run) = app.running.as_mut() {
        while let Ok(ev) = run.events_rx.try_recv() {
            drained.push(ev);
        }
        if let Ok(done) = run.done_rx.try_recv() {
            finished = Some((done, run.started.elapsed().as_secs_f64()));
        }
    }
    let changed = !drained.is_empty() || finished.is_some();
    for ev in drained {
        app.handle_agent_event(ev);
    }
    if let Some(((ag, res), elapsed)) = finished {
        // Drain any last events sent right before done_tx.
        if let Some(mut run) = app.running.take() {
            while let Ok(ev) = run.events_rx.try_recv() {
                app.handle_agent_event(ev);
            }
        }
        app.last_turn_s = Some(elapsed);
        app.header = HeaderSnapshot::from_agent(&ag, trusted);
        app.refresh_slash_candidates(&ag, trusted);
        *idle_agent = Some(ag);
        match res {
            Ok(turn) => {
                if turn.status != "done" {
                    app.push_note("!", C_AMBER, format!("{}: {}", turn.status, turn.reply));
                }
            }
            Err(NeoError::Cancelled) => {
                app.push_note("!", C_AMBER, "interrupted");
            }
            Err(err) => {
                app.push_note("✗", C_CORAL, err.to_string());
            }
        }
    }
    changed
}

fn cancel_running_turn(app: &mut App) {
    if let Some(run) = app.running.as_ref() {
        let _ = run.cancel_tx.send(true);
    }
    let dropped = app.pending_prompts.len();
    app.pending_prompts.clear();
    if dropped > 0 {
        app.push_note("·", C_MUTED, format!("cleared {dropped} queued prompt(s)"));
    }
}

fn handle_key(app: &mut App, key: KeyEvent, term_height: u16) -> Option<String> {
    let page = (term_height.saturating_sub(6) / 2).max(4) as usize;
    match (key.code, key.modifiers) {
        (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
            if app.running.is_some() {
                cancel_running_turn(app);
                return None;
            }
            if !app.input.is_empty() {
                app.input.clear();
                app.cursor = 0;
                app.last_ctrl_c = None;
                return None;
            }
            if app
                .last_ctrl_c
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            {
                app.should_quit = true;
            } else {
                app.last_ctrl_c = Some(Instant::now());
                app.push_note("·", C_MUTED, "press Ctrl-C again or Ctrl-D to exit");
            }
        }
        (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
            if app.input.is_empty() && app.running.is_none() {
                app.should_quit = true;
            } else {
                app.delete_char();
            }
        }
        (KeyCode::Esc, _) => {
            if app.running.is_some() {
                cancel_running_turn(app);
            } else if app.scroll_from_bottom > 0 {
                app.scroll_from_bottom = 0;
            }
        }
        (KeyCode::PageUp, _) => {
            app.scroll_up(page);
        }
        (KeyCode::PageDown, _) => {
            app.scroll_down(page);
        }
        (KeyCode::Up, m)
            if m.contains(KeyModifiers::SHIFT)
                || m.contains(KeyModifiers::ALT)
                || m.contains(KeyModifiers::CONTROL) =>
        {
            app.scroll_up(3);
        }
        (KeyCode::Down, m)
            if m.contains(KeyModifiers::SHIFT)
                || m.contains(KeyModifiers::ALT)
                || m.contains(KeyModifiers::CONTROL) =>
        {
            app.scroll_down(3);
        }
        (KeyCode::Home, m) if m.contains(KeyModifiers::CONTROL) => {
            app.scroll_from_bottom = app.last_max_scroll;
        }
        (KeyCode::End, m) if m.contains(KeyModifiers::CONTROL) => {
            app.scroll_from_bottom = 0;
        }
        (KeyCode::Tab, _) => {
            if let Some(completed) = complete_slash_input(&app.input, &app.slash_candidates) {
                app.input = completed;
                app.cursor = app.input.len();
            }
        }
        (KeyCode::Enter, m) if m.contains(KeyModifiers::SHIFT) || m.contains(KeyModifiers::ALT) => {
            app.insert_char('\n');
        }
        (KeyCode::Enter, _) => {
            let trimmed = app.input.trim().to_string();
            app.input.clear();
            app.cursor = 0;
            app.history_idx = None;
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        (KeyCode::Backspace, _) => app.backspace(),
        (KeyCode::Delete, _) => app.delete_char(),
        (KeyCode::Left, _) => {
            if app.cursor > 0 {
                app.cursor = prev_char_boundary(&app.input, app.cursor);
            }
        }
        (KeyCode::Right, _) => {
            if app.cursor < app.input.len() {
                app.cursor = next_char_boundary(&app.input, app.cursor);
            }
        }
        (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
            app.cursor = 0;
        }
        (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
            app.cursor = app.input.len();
        }
        (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
            app.input.clear();
            app.cursor = 0;
        }
        (KeyCode::Char('w'), KeyModifiers::CONTROL) => app.delete_word_back(),
        (KeyCode::Up, _) => app.history_up(),
        (KeyCode::Down, _) => app.history_down(),
        (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            app.last_ctrl_c = None;
            app.insert_char(c);
        }
        _ => {}
    }
    None
}

fn draw_ui(frame: &mut Frame<'_>, app: &mut App) {
    let area = frame.area();
    let input_rows = (app.input.lines().count().max(1) + usize::from(app.input.ends_with('\n')))
        .clamp(1, 5) as u16;
    let composer_h = input_rows + 2; // rule + input lines + telemetry footer
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),          // Header + top rule
            Constraint::Min(3),             // Scrollable conversation canvas
            Constraint::Length(composer_h), // Bottom rule + composer + telemetry footer
        ])
        .split(area);

    draw_header(frame, chunks[0], app);
    draw_canvas(frame, chunks[1], app);
    draw_composer(frame, chunks[2], app, input_rows as usize);
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let h = &app.header;
    let w = area.width as usize;
    let branch = h
        .branch
        .as_deref()
        .map(|b| format!(" ({b})"))
        .unwrap_or_default();
    let left_plain = format!("  λ neo   {} · {} · {}{branch}", h.model, h.effort, h.dir);
    let plugin_tag = if h.active_plugins > 0 {
        format!(" · {}p", h.active_plugins)
    } else {
        String::new()
    };
    let right_plain = if h.sandbox {
        format!("{} · sandbox{plugin_tag}  ", h.auth_label)
    } else {
        format!("{} · {}{plugin_tag}  ", h.auth_label, h.tools)
    };
    let gap = w.saturating_sub(left_plain.chars().count() + right_plain.chars().count());

    let mut top_spans = vec![
        Span::raw("  "),
        Span::styled("λ", Style::default().fg(C_ACCENT)),
        Span::raw(" "),
        Span::styled(
            "neo",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
        Span::styled(
            h.model.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" · {} · {}{branch}", h.effort, h.dir),
            Style::default().fg(C_MUTED),
        ),
    ];
    if gap >= 2 {
        top_spans.push(Span::raw(" ".repeat(gap)));
        top_spans.push(Span::styled(
            h.auth_label.clone(),
            Style::default().fg(C_MUTED),
        ));
        top_spans.push(Span::styled(" · ", Style::default().fg(C_FAINT)));
        if h.sandbox {
            top_spans.push(Span::styled("sandbox", Style::default().fg(C_SAGE)));
        } else {
            top_spans.push(Span::styled(h.tools.clone(), Style::default().fg(C_MUTED)));
        }
        if !plugin_tag.is_empty() {
            top_spans.push(Span::styled(plugin_tag, Style::default().fg(C_ACCENT)));
        }
        top_spans.push(Span::raw("  "));
    }

    let rule_w = w.saturating_sub(4);
    let rule = Line::from(vec![
        Span::raw("  "),
        Span::styled("─".repeat(rule_w), Style::default().fg(C_FAINT)),
    ]);

    let para = Paragraph::new(vec![Line::from(top_spans), rule]);
    frame.render_widget(para, area);
}

fn draw_canvas(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let width = area.width.max(20) as usize;

    if app.blocks.is_empty() && app.running.is_none() {
        let mut status_parts = vec![
            format!("v{VERSION}"),
            app.header.auth_label.clone(),
            app.header.tools.clone(),
        ];
        if app.header.active_plugins > 0 {
            status_parts.push(format!("{} plugin(s)", app.header.active_plugins));
        }
        if app.header.custom_prompt {
            status_parts.push("custom prompt".to_string());
        }
        status_parts.push(if app.header.sandbox {
            "sandbox on".to_string()
        } else {
            "sandbox off".to_string()
        });
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(status_parts.join(" · "), Style::default().fg(C_MUTED)),
        ]));
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "type a task, or /model · /prompt · /tools · /plugins · /skills · /help",
                Style::default().fg(C_FAINT),
            ),
        ]));
        if app.header.auth_label == "not signed in" {
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("!", Style::default().fg(C_AMBER)),
                Span::styled(
                    " not signed in: run /login for ChatGPT or set your API key",
                    Style::default().fg(C_MUTED),
                ),
            ]));
        }
    } else {
        let mut prev_was_tool = false;
        for block in &app.blocks {
            match block {
                Block::User(text) => {
                    lines.push(Line::default());
                    let style = Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD);
                    let mut segs = text.split('\n');
                    let first = segs.next().unwrap_or("");
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled("λ ", Style::default().fg(C_ACCENT)),
                        Span::styled(first.to_string(), style),
                    ]));
                    for cont in segs {
                        lines.push(Line::from(vec![
                            Span::raw("    "),
                            Span::styled(cont.to_string(), style),
                        ]));
                    }
                    prev_was_tool = false;
                }
                Block::Assistant { lines: cached, .. } => {
                    lines.push(Line::default());
                    lines.extend(cached.iter().cloned());
                    prev_was_tool = false;
                }
                Block::Tool {
                    description,
                    command,
                    exit_code,
                    killed,
                    duration_s,
                    preview,
                } => {
                    if !prev_was_tool {
                        lines.push(Line::default());
                    }
                    prev_was_tool = true;
                    if app.verbose && !command.is_empty() {
                        lines.push(Line::from(vec![
                            Span::raw("  "),
                            Span::styled(
                                format!("$ {}", one_line(command, width.saturating_sub(6))),
                                Style::default().fg(C_MUTED),
                            ),
                        ]));
                    }
                    let dur = fmt_duration(*duration_s);
                    let (glyph, color, meta) = if *killed {
                        ("✗", C_AMBER, format!("timeout · {dur}"))
                    } else if *exit_code != 0 {
                        ("✗", C_CORAL, format!("exit {exit_code} · {dur}"))
                    } else {
                        ("✓", C_SAGE, dur)
                    };
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(glyph, Style::default().fg(color)),
                        Span::raw(format!(" {description}  ")),
                        Span::styled(meta, Style::default().fg(C_MUTED)),
                    ]));
                    if *exit_code != 0 || app.verbose {
                        let max_l = if *exit_code != 0 { 4 } else { 3 };
                        for p in preview.lines().filter(|l| !l.trim().is_empty()).take(max_l) {
                            lines.push(Line::from(vec![
                                Span::raw("    "),
                                Span::styled("│ ", Style::default().fg(C_FAINT)),
                                Span::styled(
                                    one_line(p, width.saturating_sub(8)),
                                    Style::default().fg(C_MUTED),
                                ),
                            ]));
                        }
                    }
                }
                Block::Subagent {
                    description,
                    turns,
                    bash_calls,
                    duration_s,
                    cost_usd,
                    ok,
                } => {
                    if !prev_was_tool {
                        lines.push(Line::default());
                    }
                    prev_was_tool = true;
                    let (glyph, color) = if *ok {
                        ("✓", C_SAGE)
                    } else {
                        ("✗", C_CORAL)
                    };
                    let dur = fmt_duration(*duration_s);
                    let meta = if *cost_usd >= 0.005 {
                        format!("{turns} turns · {bash_calls} bash · {dur} · ${cost_usd:.2}")
                    } else {
                        format!("{turns} turns · {bash_calls} bash · {dur}")
                    };
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(glyph, Style::default().fg(color)),
                        Span::styled(" subagent ", Style::default().fg(C_MUTED)),
                        Span::raw(format!("{description}  ")),
                        Span::styled(meta, Style::default().fg(C_MUTED)),
                    ]));
                }
                Block::Note { glyph, color, text } => {
                    lines.push(Line::default());
                    let mut segs = text.split('\n');
                    let first = segs.next().unwrap_or("");
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(*glyph, Style::default().fg(*color)),
                        Span::styled(format!(" {first}"), Style::default().fg(C_MUTED)),
                    ]));
                    for cont in segs {
                        lines.push(Line::from(vec![
                            Span::raw("    "),
                            Span::styled(cont.to_string(), Style::default().fg(C_MUTED)),
                        ]));
                    }
                    prev_was_tool = false;
                }
                Block::Plain(custom) => {
                    lines.push(Line::default());
                    lines.extend(custom.clone());
                    prev_was_tool = false;
                }
            }
        }
    }

    if let Some(run) = app.running.as_ref() {
        let elapsed = fmt_duration(run.started.elapsed().as_secs_f64());
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                SPINNER_GLYPH,
                Style::default().fg(spinner_color(app.spinner_tick)),
            ),
            Span::raw(" "),
            Span::styled(run.label.clone(), Style::default().fg(C_MUTED)),
            Span::raw("  "),
            Span::styled(elapsed, Style::default().fg(C_FAINT)),
        ]));
    }
    lines.push(Line::default());

    let wrap_w = area.width.max(1) as usize;
    let total_visual: usize = lines.iter().map(|l| wrapped_line_rows(l, wrap_w)).sum();
    let view_h = area.height as usize;
    let max_scroll = total_visual.saturating_sub(view_h);
    // Keep the user's visible top line pinned symmetrically across content growth/shrink
    // while avoiding bogus shifts when terminal width changes re-wrap earlier lines.
    if app.scroll_from_bottom > 0 && app.last_canvas_width == area.width {
        let prev_scroll_y = app.last_max_scroll.saturating_sub(app.scroll_from_bottom);
        app.scroll_from_bottom = max_scroll.saturating_sub(prev_scroll_y);
    }
    app.last_canvas_width = area.width;
    app.last_max_scroll = max_scroll;
    app.scroll_from_bottom = app.scroll_from_bottom.min(max_scroll);
    let scroll_y = max_scroll.saturating_sub(app.scroll_from_bottom);
    let scroll_u16 = u16::try_from(scroll_y).unwrap_or(u16::MAX);

    let para = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_u16, 0));
    frame.render_widget(para, area);
}

fn draw_composer(frame: &mut Frame<'_>, area: Rect, app: &App, input_rows: usize) {
    let w = area.width as usize;
    let scroll_badge = if app.scroll_from_bottom > 0 {
        let jump_hint = if app.running.is_some() {
            "Ctrl+End"
        } else {
            "Esc"
        };
        format!(
            " ↑ {}/{} ({jump_hint} to bottom) ",
            app.scroll_from_bottom,
            app.last_max_scroll.max(app.scroll_from_bottom)
        )
    } else {
        String::new()
    };
    let rule_w = w.saturating_sub(4 + scroll_badge.chars().count());
    let rule_line = if scroll_badge.is_empty() {
        Line::from(vec![
            Span::raw("  "),
            Span::styled("─".repeat(rule_w), Style::default().fg(C_FAINT)),
        ])
    } else {
        Line::from(vec![
            Span::raw("  "),
            Span::styled("─".repeat(rule_w), Style::default().fg(C_FAINT)),
            Span::styled(scroll_badge, Style::default().fg(C_ACCENT)),
        ])
    };

    let prompt_cols = 4usize; // "  λ " or "  │ "
    let avail = w.saturating_sub(prompt_cols + 2).max(8);

    // Split input into logical lines while preserving trailing newline line.
    let mut logical_lines: Vec<&str> = app.input.split('\n').collect();
    if logical_lines.is_empty() {
        logical_lines.push("");
    }
    let before_cursor = &app.input[..app.cursor];
    let cursor_line_idx = before_cursor.matches('\n').count();
    let cursor_col_in_line = before_cursor
        .rsplit('\n')
        .next()
        .map(|s| s.chars().count())
        .unwrap_or(0);

    let visible_start_line = cursor_line_idx.saturating_sub(input_rows.saturating_sub(1));
    let ghost = if logical_lines.len() == 1 && app.cursor == app.input.len() {
        slash_ghost_suffix(&app.input, &app.slash_candidates)
    } else {
        None
    };

    let mut composer_lines: Vec<Line<'static>> = Vec::with_capacity(input_rows + 2);
    composer_lines.push(rule_line);

    let mut cursor_x = prompt_cols;
    let mut cursor_y_offset = 1u16;

    for row in 0..input_rows {
        let idx = visible_start_line + row;
        let line_text = logical_lines.get(idx).copied().unwrap_or("");
        let start_char = if idx == cursor_line_idx {
            cursor_col_in_line.saturating_sub(avail.saturating_sub(1))
        } else {
            0
        };
        let visible_text: String = line_text.chars().skip(start_char).take(avail).collect();
        if idx == cursor_line_idx {
            let visible_before: String = line_text
                .chars()
                .skip(start_char)
                .take(cursor_col_in_line.saturating_sub(start_char))
                .collect();
            let display_col = Span::raw(visible_before).width();
            cursor_x = (prompt_cols + display_col).min(w.saturating_sub(1));
            cursor_y_offset = 1 + row as u16;
        }
        let mut spans = vec![
            Span::raw("  "),
            if idx == 0 {
                Span::styled("λ ", Style::default().fg(C_ACCENT))
            } else {
                Span::styled("│ ", Style::default().fg(C_FAINT))
            },
            Span::raw(visible_text),
        ];
        if idx == 0
            && let Some(suffix) = ghost.as_ref()
        {
            spans.push(Span::styled(suffix.clone(), Style::default().fg(C_FAINT)));
            spans.push(Span::styled("  [Tab]", Style::default().fg(C_FAINT)));
        }
        composer_lines.push(Line::from(spans));
    }

    // Bottom quiet telemetry bar.
    let h = &app.header;
    let mut left_spans: Vec<Span<'static>> = vec![Span::raw("  ")];
    let left_len: usize;
    if app.running.is_some() {
        let s = "esc interrupt · pgup/pgdn scroll";
        left_len = 2 + s.len();
        left_spans.push(Span::styled(s, Style::default().fg(C_MUTED)));
    } else if h.turn > 0 {
        let (ctx_label, ctx_color) = context_meter_display(h.last_context_tokens, h.context_window);
        let mut plain = format!("  turn {} · {ctx_label}", h.turn);
        left_spans.push(Span::styled(
            format!("turn {}", h.turn),
            Style::default().fg(C_MUTED),
        ));
        left_spans.push(Span::styled(" · ", Style::default().fg(C_FAINT)));
        left_spans.push(Span::styled(ctx_label, Style::default().fg(ctx_color)));
        if let Some(p) = (h.cached_tokens * 100).checked_div(h.input_tokens) {
            let lbl = format!("{p}% cached");
            plain.push_str(&format!(" · {lbl}"));
            left_spans.push(Span::styled(" · ", Style::default().fg(C_FAINT)));
            left_spans.push(Span::styled(
                lbl,
                Style::default().fg(if p >= 50 { C_SAGE } else { C_MUTED }),
            ));
        }
        if h.cost_known && h.cost_usd >= 0.005 {
            let c = format!("${:.2}", h.cost_usd);
            plain.push_str(&format!(" · {c}"));
            left_spans.push(Span::styled(" · ", Style::default().fg(C_FAINT)));
            left_spans.push(Span::styled(c, Style::default().fg(C_MUTED)));
        }
        if let Some(t) = app.last_turn_s {
            let d = fmt_duration(t);
            plain.push_str(&format!(" · {d}"));
            left_spans.push(Span::styled(" · ", Style::default().fg(C_FAINT)));
            left_spans.push(Span::styled(d, Style::default().fg(C_MUTED)));
        }
        left_len = plain.chars().count();
    } else {
        let s = "ready · shift+enter newline · tab complete";
        left_len = 2 + s.len();
        left_spans.push(Span::styled(s, Style::default().fg(C_FAINT)));
    }

    let right_hint = "/model  /prompt  /plugins  /help  ";
    let gap = w.saturating_sub(left_len + right_hint.len());
    if gap >= 2 {
        left_spans.push(Span::raw(" ".repeat(gap)));
        left_spans.push(Span::styled(right_hint, Style::default().fg(C_FAINT)));
    }
    composer_lines.push(Line::from(left_spans));

    let para = Paragraph::new(composer_lines);
    frame.render_widget(para, area);

    frame.set_cursor_position((area.x + cursor_x as u16, area.y + cursor_y_offset));
}

fn wrapped_line_rows(line: &Line<'_>, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let total_w = line.width();
    if total_w <= width {
        return 1;
    }
    let mut full = String::with_capacity(line.spans.iter().map(|s| s.content.len()).sum());
    for s in &line.spans {
        full.push_str(&s.content);
    }
    let mut rows = 1usize;
    let mut col = 0usize;
    let mut idx = 0usize;
    let bytes = full.as_bytes();
    while idx < bytes.len() {
        let ch = full[idx..].chars().next().unwrap_or(' ');
        let is_ws = ch.is_whitespace();
        let start = idx;
        for c in full[idx..].chars() {
            if c.is_whitespace() != is_ws {
                break;
            }
            idx += c.len_utf8();
        }
        let token = &full[start..idx];
        let tok_w = Span::raw(token).width();
        if tok_w == 0 {
            continue;
        }
        if is_ws {
            if col + tok_w <= width {
                col += tok_w;
            } else {
                rows += 1;
                col = 0;
            }
        } else if col + tok_w <= width {
            col += tok_w;
        } else if tok_w <= width {
            rows += 1;
            col = tok_w;
        } else {
            let mut rem = tok_w;
            if col > 0 {
                rows += 1;
            }
            while rem > width {
                rows += 1;
                rem -= width;
            }
            col = rem;
        }
    }
    rows
}

pub fn render_markdown_lines(md: &str) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut in_code = false;
    let mut last_blank = true;

    for raw in md.lines() {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_code {
                in_code = true;
                let lang = rest.trim();
                if !lang.is_empty() {
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled("┌ ", Style::default().fg(C_FAINT)),
                        Span::styled(lang.to_string(), Style::default().fg(C_MUTED)),
                    ]));
                    last_blank = false;
                }
            } else {
                in_code = false;
            }
            continue;
        }
        if in_code {
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("│ ", Style::default().fg(C_FAINT)),
                Span::styled(raw.to_string(), Style::default().fg(C_CODE)),
            ]));
            last_blank = false;
            continue;
        }
        if trimmed.is_empty() {
            out.push(Line::default());
            last_blank = true;
            continue;
        }
        if trimmed == "---" || trimmed == "***" {
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    "────────────────────────────────────────",
                    Style::default().fg(C_FAINT),
                ),
            ]));
            last_blank = false;
            continue;
        }
        if let Some((level, heading)) = strip_heading(trimmed) {
            if !last_blank && level <= 2 {
                out.push(Line::default());
            }
            let hstyle = if level <= 2 {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::BOLD)
            };
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(heading.to_string(), hstyle),
            ]));
            last_blank = false;
            continue;
        }
        let leading = raw.len() - raw.trim_start_matches(' ').len();
        let rest = &raw[leading..];
        if let Some(item) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")) {
            let mut spans = vec![
                Span::raw(format!("  {}", " ".repeat(leading))),
                Span::styled("• ", Style::default().fg(C_ACCENT)),
            ];
            spans.extend(parse_inline_spans(item));
            out.push(Line::from(spans));
            last_blank = false;
            continue;
        }
        if let Some((num, body)) = split_numbered_item(rest) {
            let mut spans = vec![
                Span::raw(format!("  {}", " ".repeat(leading))),
                Span::styled(format!("{num} "), Style::default().fg(C_MUTED)),
            ];
            spans.extend(parse_inline_spans(body));
            out.push(Line::from(spans));
            last_blank = false;
            continue;
        }
        let mut spans = vec![Span::raw("  ")];
        spans.extend(parse_inline_spans(raw));
        out.push(Line::from(spans));
        last_blank = false;
    }
    out
}

fn parse_inline_spans(input: &str) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        let next_tick = rest.find('`');
        let next_bold = rest.find("**");
        let next_ital = find_single_star(rest);

        let earliest = [
            next_tick.map(|i| (i, 0u8)),
            next_bold.map(|i| (i, 1u8)),
            next_ital.map(|i| (i, 2u8)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(i, kind)| (*i, *kind));

        match earliest {
            Some((t, 0)) => {
                if t > 0 {
                    out.push(Span::raw(rest[..t].to_string()));
                }
                let after = &rest[t + 1..];
                if let Some(end) = after.find('`') {
                    out.push(Span::styled(
                        after[..end].to_string(),
                        Style::default().fg(C_ACCENT),
                    ));
                    rest = &after[end + 1..];
                } else {
                    out.push(Span::raw("`"));
                    rest = after;
                }
            }
            Some((b, 1)) => {
                if b > 0 {
                    out.push(Span::raw(rest[..b].to_string()));
                }
                let after = &rest[b + 2..];
                if let Some(end) = after.find("**")
                    && end > 0
                {
                    out.push(Span::styled(
                        after[..end].to_string(),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ));
                    rest = &after[end + 2..];
                } else {
                    out.push(Span::raw("**"));
                    rest = after;
                }
            }
            Some((i, 2)) => {
                if i > 0 {
                    out.push(Span::raw(rest[..i].to_string()));
                }
                let after = &rest[i + 1..];
                if let Some(end) = find_single_star(after)
                    && end > 0
                {
                    out.push(Span::styled(
                        after[..end].to_string(),
                        Style::default().add_modifier(Modifier::ITALIC),
                    ));
                    rest = &after[end + 1..];
                } else {
                    out.push(Span::raw("*"));
                    rest = after;
                }
            }
            _ => {
                out.push(Span::raw(rest.to_string()));
                break;
            }
        }
    }
    out
}

enum SlashOutcome {
    Handled,
    NewSession,
    Login,
    Exit,
    RunPrompt(String),
}

async fn handle_slash(
    cmd: &str,
    agent: &mut Agent,
    trusted: bool,
    app: &mut App,
) -> Result<SlashOutcome> {
    let args: Vec<&str> = cmd.split_whitespace().collect();
    let head = args.first().copied().unwrap_or("");
    match head {
        "/exit" | "/quit" => return Ok(SlashOutcome::Exit),
        "/clear" => {
            app.blocks.clear();
            app.scroll_from_bottom = 0;
        }
        "/help" => {
            let rows: Vec<Line<'static>> = [
                (
                    "/model [num|name]",
                    "switch model or provider live (--save)",
                ),
                (
                    "/prompt [set|append|file|reset]",
                    "inspect or customize system prompt (--save)",
                ),
                (
                    "/tools [enable|disable <tool>]",
                    "list or toggle optional tools (--save)",
                ),
                (
                    "/plugins [enable|disable|info]",
                    "list or toggle modular plugins (--save)",
                ),
                ("/skills", "list skills (run any with /<skill> [args])"),
                ("/effort [low|medium|high]", "set reasoning effort (--save)"),
                ("/sandbox [--save]", "toggle OS write sandbox"),
                ("/verbose", "toggle bash command and output previews"),
                ("/sessions", "list recent sessions in this directory"),
                (
                    "/context",
                    "show transcript.json path, context size, and instruction files",
                ),
                ("/stats", "show full session meter"),
                ("/login", "sign in with ChatGPT"),
                ("/new", "start a fresh session"),
                ("/clear", "clear the viewport"),
                ("/exit", "quit Neo"),
            ]
            .into_iter()
            .map(|(c, d)| {
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("{c:<32}"),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(d, Style::default().fg(C_MUTED)),
                ])
            })
            .collect();
            app.blocks.push(Block::Plain(rows));
            app.scroll_from_bottom = 0;
        }
        "/skills" => {
            let skills = effective_skills(&agent.home, &agent.cfg.workdir, trusted, &agent.cfg);
            if skills.is_empty() {
                app.push_note(
                    "·",
                    C_MUTED,
                    "no skills found (~/.neo/skills/*/SKILL.md, .neo/skills, or enabled plugins)",
                );
            } else {
                let rows: Vec<Line<'static>> = skills
                    .into_iter()
                    .map(|s| {
                        let desc = if s.description.is_empty() {
                            s.path.display().to_string()
                        } else {
                            s.description
                        };
                        Line::from(vec![
                            Span::raw("  "),
                            Span::styled(
                                format!("{:<18}", format!("/{}", s.name)),
                                Style::default().fg(C_ACCENT),
                            ),
                            Span::styled(one_line(&desc, 64), Style::default().fg(C_MUTED)),
                            Span::styled(format!("  {}", s.scope), Style::default().fg(C_FAINT)),
                        ])
                    })
                    .collect();
                app.blocks.push(Block::Plain(rows));
                app.scroll_from_bottom = 0;
            }
        }
        "/prompt" => handle_prompt_slash(cmd, agent, app)?,
        "/plugins" | "/plugin" => handle_plugins_slash(&args[1..], agent, trusted, app)?,
        "/sessions" => {
            let metas =
                collect_session_metas_for_workdir(&agent.home, Some(&agent.cfg.workdir), 10);
            if metas.is_empty() {
                app.push_note("·", C_MUTED, "no recorded sessions in this directory yet");
            } else {
                let rows: Vec<Line<'static>> = metas
                    .into_iter()
                    .map(|(name, m)| {
                        let cost = if m.cost_known && m.cost_usd >= 0.005 {
                            format!(" · ${:.2}", m.cost_usd)
                        } else {
                            String::new()
                        };
                        Line::from(vec![
                            Span::raw("  "),
                            Span::styled(
                                format!("{:<24}", name.chars().take(24).collect::<String>()),
                                Style::default().fg(C_ACCENT),
                            ),
                            Span::styled(
                                format!("{} · {} turns{cost}", m.model, m.turn),
                                Style::default().fg(C_MUTED),
                            ),
                        ])
                    })
                    .collect();
                app.blocks.push(Block::Plain(rows));
                app.scroll_from_bottom = 0;
            }
        }
        "/stats" => {
            app.push_note("·", C_MUTED, agent.status_line());
        }
        "/context" => {
            let files = active_instruction_files(
                &agent.home,
                &agent.cfg.workdir,
                trusted,
                &agent.cfg.agents_file,
            );
            let tp = agent.transcript_path();
            let file_size = fs::metadata(&tp)
                .map(|m| format!(" · {}", fmt_bytes(m.len())))
                .unwrap_or_default();
            app.push_note(
                "·",
                C_MUTED,
                format!(
                    "{} ({} items{file_size} · {} tokens · {} edits) · instructions: {}",
                    tp.display(),
                    agent.items.len(),
                    agent.meta.last_context_tokens,
                    agent.meta.transcript_edits,
                    instruction_files_label(&files)
                ),
            );
        }
        "/verbose" => {
            app.verbose = !app.verbose;
            app.push_note(
                "✓",
                C_SAGE,
                format!("verbose {}", if app.verbose { "on" } else { "off" }),
            );
        }
        "/sandbox" => {
            agent.cfg.sandbox = !agent.cfg.sandbox;
            agent.save_config()?;
            if args.contains(&"--save") {
                let mut global = Config::load_global(&agent.home)?;
                global.sandbox = agent.cfg.sandbox;
                global.save_global(&agent.home)?;
            }
            let saved = if args.contains(&"--save") {
                " · saved"
            } else {
                ""
            };
            let detail = if agent.cfg.sandbox {
                let roots = sandbox_write_roots(&agent.cfg.workdir, Some(&agent.session_dir))
                    .into_iter()
                    .map(|p| shorten_home(&p))
                    .collect::<Vec<_>>()
                    .join(", ");
                let env_note = if agent.cfg.allow_env.is_empty() {
                    String::new()
                } else {
                    format!(" · allow_env: {}", agent.cfg.allow_env.join(", "))
                };
                format!("sandbox on{saved} · writes: {roots} (reads unrestricted){env_note}")
            } else {
                format!("sandbox off{saved}")
            };
            app.push_note("✓", C_SAGE, detail);
        }
        "/login" => return Ok(SlashOutcome::Login),
        "/effort" => match args.get(1).copied() {
            None => {
                app.push_note(
                    "·",
                    C_MUTED,
                    format!(
                        "effort: {}",
                        agent.cfg.reasoning_effort.as_deref().unwrap_or("default")
                    ),
                );
            }
            Some(lvl @ ("low" | "medium" | "high")) => {
                agent.cfg.reasoning_effort = Some(lvl.to_string());
                agent.save_config()?;
                if args.contains(&"--save") {
                    let mut global = Config::load_global(&agent.home)?;
                    global.reasoning_effort = Some(lvl.to_string());
                    global.save_global(&agent.home)?;
                }
                app.push_note("✓", C_SAGE, format!("effort set to {lvl}"));
            }
            Some(other) => {
                app.push_note(
                    "!",
                    C_AMBER,
                    format!("invalid effort `{other}` (low | medium | high)"),
                );
            }
        },
        "/tools" => handle_tools_slash(&args[1..], agent, app)?,
        "/model" => handle_model_slash(&args[1..], agent, app).await?,
        "/new" => {
            let sdir = new_session_dir(&agent.home)?;
            let mut fresh = Agent::open(agent.home.clone(), sdir, agent.cfg.clone())?;
            fresh.set_trusted(trusted);
            *agent = fresh;
            app.blocks.clear();
            app.scroll_from_bottom = 0;
            app.last_turn_s = None;
            app.push_note("✓", C_SAGE, "new session");
            return Ok(SlashOutcome::NewSession);
        }
        _ => {
            let skill_name = head.trim_start_matches('/');
            let skills = effective_skills(&agent.home, &agent.cfg.workdir, trusted, &agent.cfg);
            if let Some(skill) = skills.iter().find(|s| s.name == skill_name) {
                let rest = cmd.strip_prefix(head).unwrap_or("").trim();
                let expanded = load_skill_prompt(skill, rest)?;
                app.blocks.push(Block::User(cmd.to_string()));
                app.scroll_from_bottom = 0;
                return Ok(SlashOutcome::RunPrompt(expanded));
            }
            app.push_note(
                "!",
                C_AMBER,
                format!("unknown command `{head}` (try /help or /skills)"),
            );
        }
    }
    Ok(SlashOutcome::Handled)
}

fn handle_tools_slash(args: &[&str], agent: &mut Agent, app: &mut App) -> Result<()> {
    let save = args.contains(&"--save") || args.contains(&"save");
    let pos: Vec<&str> = args.iter().copied().filter(|a| *a != "--save").collect();

    if pos.is_empty() {
        let effective = agent.effective_tools_for_session();
        let mut rows = vec![Line::from(vec![
            Span::raw("  "),
            Span::styled("on   ", Style::default().fg(C_SAGE)),
            Span::styled(
                format!("{:<12}", "bash"),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "Core execution tool (always enabled)",
                Style::default().fg(C_MUTED),
            ),
        ])];
        for (tool, desc) in OPTIONAL_TOOLS {
            let on = effective.iter().any(|t| t == tool);
            rows.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    if on { "on   " } else { "off  " },
                    Style::default().fg(if on { C_SAGE } else { C_FAINT }),
                ),
                Span::styled(
                    format!("{tool:<12}"),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(*desc, Style::default().fg(C_MUTED)),
            ]));
        }
        rows.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "toggle: /tools enable|disable <tool> [--save]",
                Style::default().fg(C_FAINT),
            ),
        ]));
        app.blocks.push(Block::Plain(rows));
        app.scroll_from_bottom = 0;
        return Ok(());
    }

    match pos.as_slice() {
        ["save"] => {
            let mut global = Config::load_global(&agent.home)?;
            global.tools = agent.cfg.tools.clone();
            global.save_global(&agent.home)?;
            app.push_note(
                "✓",
                C_SAGE,
                format!("saved default tools ({})", global.tools.join(", ")),
            );
        }
        ["enable", _] | ["+subagent"]
            if matches!(pos[0], "+subagent") || is_optional_tool(pos[1]) =>
        {
            let target = if pos[0] == "+subagent" {
                "subagent"
            } else {
                pos[1]
            };
            agent.cfg.enable_tool(target);
            agent.load_prompt();
            agent.save_config()?;
            if save {
                let mut global = Config::load_global(&agent.home)?;
                global.enable_tool(target);
                global.save_global(&agent.home)?;
            }
            app.push_note(
                "✓",
                C_SAGE,
                format!("enabled {target}{}", if save { " · saved" } else { "" }),
            );
        }
        ["subagent"] => {
            agent.cfg.enable_tool("subagent");
            agent.load_prompt();
            agent.save_config()?;
            if save {
                let mut global = Config::load_global(&agent.home)?;
                global.enable_tool("subagent");
                global.save_global(&agent.home)?;
            }
            app.push_note("✓", C_SAGE, "enabled subagent");
        }
        ["disable", _] | ["-subagent"]
            if matches!(pos[0], "-subagent") || is_optional_tool(pos[1]) =>
        {
            let target = if pos[0] == "-subagent" {
                "subagent"
            } else {
                pos[1]
            };
            agent.cfg.disable_tool(target);
            agent.load_prompt();
            agent.save_config()?;
            if save {
                let mut global = Config::load_global(&agent.home)?;
                global.disable_tool(target);
                global.save_global(&agent.home)?;
            }
            app.push_note(
                "✓",
                C_SAGE,
                format!("disabled {target}{}", if save { " · saved" } else { "" }),
            );
        }
        ["disable", "bash"] => {
            app.push_note(
                "!",
                C_AMBER,
                "bash is the core execution tool and cannot be disabled",
            );
        }
        _ => {
            app.push_note(
                "!",
                C_AMBER,
                "usage: /tools [enable|disable subagent | save] [--save]",
            );
        }
    }
    Ok(())
}

fn handle_plugins_slash(
    args: &[&str],
    agent: &mut Agent,
    trusted: bool,
    app: &mut App,
) -> Result<()> {
    let save = args.contains(&"--save");
    let pos: Vec<&str> = args.iter().copied().filter(|a| *a != "--save").collect();

    if pos.is_empty() || pos == ["list"] {
        let plugins = discover_plugins(&agent.home, &agent.cfg.workdir, trusted, &agent.cfg);
        if plugins.is_empty() {
            app.push_note(
                "·",
                C_MUTED,
                "no plugins found (create one with `neo plugins init <name>`)",
            );
            return Ok(());
        }
        let mut rows: Vec<Line<'static>> = plugins
            .into_iter()
            .map(|p| {
                let (state_lbl, state_col) = if p.load_error.is_some() {
                    ("err  ", C_CORAL)
                } else if p.enabled {
                    ("on   ", C_SAGE)
                } else {
                    ("off  ", C_FAINT)
                };
                let caps = p.capabilities_summary();
                let desc = p
                    .load_error
                    .as_deref()
                    .or(p.manifest.description.as_deref())
                    .unwrap_or("");
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(state_lbl, Style::default().fg(state_col)),
                    Span::styled(
                        format!("{:<18}", p.name),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("{:<8}", p.scope), Style::default().fg(C_FAINT)),
                    Span::styled(format!("({caps})  "), Style::default().fg(C_ACCENT)),
                    Span::styled(one_line(desc, 48), Style::default().fg(C_MUTED)),
                ])
            })
            .collect();
        rows.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "toggle: /plugins enable|disable <name> [--save]",
                Style::default().fg(C_FAINT),
            ),
        ]));
        app.blocks.push(Block::Plain(rows));
        app.scroll_from_bottom = 0;
        return Ok(());
    }

    match pos.as_slice() {
        ["enable", name] => {
            agent.cfg.enable_plugin(name);
            agent.load_prompt();
            agent.save_config()?;
            if save {
                let mut global = Config::load_global(&agent.home)?;
                global.enable_plugin(name);
                global.save_global(&agent.home)?;
            }
            app.push_note(
                "✓",
                C_SAGE,
                format!(
                    "enabled plugin `{name}`{}",
                    if save { " · saved" } else { "" }
                ),
            );
        }
        ["disable", name] => {
            agent.cfg.disable_plugin(name);
            agent.load_prompt();
            agent.save_config()?;
            if save {
                let mut global = Config::load_global(&agent.home)?;
                global.disable_plugin(name);
                global.save_global(&agent.home)?;
            }
            app.push_note(
                "✓",
                C_SAGE,
                format!(
                    "disabled plugin `{name}`{}",
                    if save { " · saved" } else { "" }
                ),
            );
        }
        ["info", name] => {
            let plugins = discover_plugins(&agent.home, &agent.cfg.workdir, trusted, &agent.cfg);
            if let Some(p) = plugins.into_iter().find(|p| p.name == *name) {
                let rows = vec![
                    Line::from(vec![
                        Span::raw("  "),
                        Span::styled(
                            p.name.clone(),
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(
                                " · {} · {} · {}",
                                if p.enabled { "enabled" } else { "disabled" },
                                p.scope,
                                p.capabilities_summary()
                            ),
                            Style::default().fg(C_MUTED),
                        ),
                    ]),
                    Line::from(vec![
                        Span::raw("  "),
                        Span::styled(p.dir.display().to_string(), Style::default().fg(C_FAINT)),
                    ]),
                ];
                app.blocks.push(Block::Plain(rows));
                app.scroll_from_bottom = 0;
            } else {
                app.push_note("!", C_AMBER, format!("plugin `{name}` not found"));
            }
        }
        _ => {
            app.push_note(
                "!",
                C_AMBER,
                "usage: /plugins [list | enable <name> | disable <name> | info <name>] [--save]",
            );
        }
    }
    Ok(())
}

fn handle_prompt_slash(cmd: &str, agent: &mut Agent, app: &mut App) -> Result<()> {
    let rest = cmd.strip_prefix("/prompt").unwrap_or("").trim();
    if rest.is_empty() || rest == "show" {
        let words = agent.prompt.split_whitespace().count();
        let chars = agent.prompt.chars().count();
        let mut rows = vec![Line::from(vec![
            Span::raw("  "),
            Span::styled("source ", Style::default().fg(C_FAINT)),
            Span::styled(
                agent.prompt_source.clone(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" · {words} words ({chars} chars)"),
                Style::default().fg(C_MUTED),
            ),
        ])];
        for line in agent.prompt.lines().take(12) {
            rows.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("│ ", Style::default().fg(C_FAINT)),
                Span::styled(line.to_string(), Style::default().fg(C_MUTED)),
            ]));
        }
        if agent.prompt.lines().count() > 12 {
            rows.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    "  ... (run `neo prompt` for full text)",
                    Style::default().fg(C_FAINT),
                ),
            ]));
        }
        rows.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "customize: /prompt set <text> | append <text> | file <path> | reset [--save]",
                Style::default().fg(C_FAINT),
            ),
        ]));
        app.blocks.push(Block::Plain(rows));
        app.scroll_from_bottom = 0;
        return Ok(());
    }

    let (save, cleaned) = if let Some(s) = rest.strip_suffix(" --save") {
        (true, s.trim())
    } else if let Some(s) = rest.strip_prefix("--save ") {
        (true, s.trim())
    } else {
        (false, rest)
    };

    if cleaned == "reset" {
        agent.cfg.system_prompt = None;
        agent.cfg.system_prompt_file = None;
        agent.cfg.system_prompt_append = None;
        agent.rewrite_session_prompt()?;
        agent.save_config()?;
        if save {
            let mut global = Config::load_global(&agent.home)?;
            global.system_prompt = None;
            global.system_prompt_file = None;
            global.system_prompt_append = None;
            global.save_global(&agent.home)?;
        }
        app.push_note(
            "✓",
            C_SAGE,
            format!(
                "system prompt reset ({}){}",
                agent.prompt_source,
                if save { " · saved" } else { "" }
            ),
        );
        return Ok(());
    }

    if let Some(text) = cleaned.strip_prefix("set ") {
        let text = text.trim();
        if text.is_empty() {
            app.push_note("!", C_AMBER, "usage: /prompt set <text> [--save]");
            return Ok(());
        }
        agent.cfg.system_prompt = Some(text.to_string());
        agent.cfg.system_prompt_file = None;
        agent.rewrite_session_prompt()?;
        agent.save_config()?;
        if save {
            let mut global = Config::load_global(&agent.home)?;
            global.system_prompt = Some(text.to_string());
            global.system_prompt_file = None;
            global.save_global(&agent.home)?;
        }
        app.push_note(
            "✓",
            C_SAGE,
            format!(
                "custom system prompt applied{}",
                if save { " · saved" } else { "" }
            ),
        );
        return Ok(());
    }

    if let Some(text) = cleaned.strip_prefix("append ") {
        let text = text.trim();
        if text.is_empty() {
            app.push_note("!", C_AMBER, "usage: /prompt append <text> [--save]");
            return Ok(());
        }
        agent.cfg.system_prompt_append = Some(text.to_string());
        agent.load_prompt();
        agent.save_config()?;
        if save {
            let mut global = Config::load_global(&agent.home)?;
            global.system_prompt_append = Some(text.to_string());
            global.save_global(&agent.home)?;
        }
        app.push_note(
            "✓",
            C_SAGE,
            format!(
                "appended to system prompt{}",
                if save { " · saved" } else { "" }
            ),
        );
        return Ok(());
    }

    if let Some(path) = cleaned.strip_prefix("file ") {
        let path = path.trim();
        if path.is_empty() {
            app.push_note("!", C_AMBER, "usage: /prompt file <path> [--save]");
            return Ok(());
        }
        let pb = std::path::PathBuf::from(path);
        let prev_file = agent.cfg.system_prompt_file.clone();
        let prev_inline = agent.cfg.system_prompt.clone();
        agent.cfg.system_prompt_file = Some(pb.clone());
        agent.cfg.system_prompt = None;
        if let Err(err) = agent.rewrite_session_prompt() {
            agent.cfg.system_prompt_file = prev_file;
            agent.cfg.system_prompt = prev_inline;
            app.push_note("✗", C_CORAL, err.to_string());
            return Ok(());
        }
        agent.save_config()?;
        if save {
            let mut global = Config::load_global(&agent.home)?;
            global.system_prompt_file = Some(pb);
            global.system_prompt = None;
            global.save_global(&agent.home)?;
        }
        app.push_note(
            "✓",
            C_SAGE,
            format!(
                "loaded system prompt from {path}{}",
                if save { " · saved" } else { "" }
            ),
        );
        return Ok(());
    }

    app.push_note(
        "!",
        C_AMBER,
        "usage: /prompt [show | set <text> | append <text> | file <path> | reset] [--save]",
    );
    Ok(())
}

fn slash_ghost_suffix(input: &str, candidates: &[String]) -> Option<String> {
    if !input.starts_with('/') || input.len() < 2 || input.contains(char::is_whitespace) {
        return None;
    }
    let m = candidates
        .iter()
        .find(|c| c.starts_with(input) && c.len() > input.len())?;
    Some(m[input.len()..].to_string())
}

fn complete_slash_input(input: &str, candidates: &[String]) -> Option<String> {
    if !input.starts_with('/') || input.contains(char::is_whitespace) {
        return None;
    }
    let matches: Vec<&String> = candidates.iter().filter(|c| c.starts_with(input)).collect();
    if matches.is_empty() {
        return None;
    }
    if matches.len() == 1 {
        return Some(matches[0].clone());
    }
    // Longest common prefix; if already at prefix, pick first match.
    let first = matches[0].as_bytes();
    let mut prefix_len = first.len();
    for m in &matches[1..] {
        let b = m.as_bytes();
        let common = first
            .iter()
            .zip(b.iter())
            .take_while(|(x, y)| x == y)
            .count();
        prefix_len = prefix_len.min(common);
    }
    let prefix = std::str::from_utf8(&first[..prefix_len]).unwrap_or(matches[0]);
    if prefix.len() > input.len() {
        Some(prefix.to_string())
    } else {
        Some(matches[0].clone())
    }
}

fn hydrate_blocks_from_items(items: &[serde_json::Value]) -> Vec<Block> {
    let mut blocks = Vec::new();
    for item in items {
        let role = item.get("role").and_then(|v| v.as_str());
        match role {
            Some("user") => {
                let raw = extract_item_text(item);
                let clean = strip_context_tag(&raw).trim().to_string();
                if !clean.is_empty() && !clean.starts_with("[harness]") {
                    blocks.push(Block::User(clean));
                }
            }
            Some("assistant") => {
                let raw = extract_item_text(item);
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    blocks.push(Block::assistant(trimmed.to_string()));
                }
            }
            _ => {}
        }
    }
    blocks
}

fn extract_item_text(item: &serde_json::Value) -> String {
    match item.get("content") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(arr)) => {
            let mut out = Vec::new();
            for part in arr {
                let kind = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if matches!(kind, "input_text" | "output_text" | "text")
                    && let Some(t) = part.get("text").and_then(|v| v.as_str())
                {
                    out.push(t);
                }
            }
            out.join("\n")
        }
        _ => String::new(),
    }
}

fn strip_context_tag(text: &str) -> &str {
    if let Some(rest) = text.strip_prefix("<context>")
        && let Some(end) = rest.find("</context>")
    {
        return rest[end + "</context>".len()..].trim_start();
    }
    text
}

async fn handle_model_slash(args: &[&str], agent: &mut Agent, app: &mut App) -> Result<()> {
    if args.is_empty() {
        let token = agent
            .store
            .credentials(
                &agent.client,
                &agent.cfg.provider,
                &agent.cfg.auth,
                &agent.cfg.api_base,
                &agent.cfg.api_key_env,
                None,
            )
            .await
            .ok()
            .and_then(|(t, _)| t);
        let fetched = fetch_remote_models(&agent.client, &agent.cfg, token.as_deref()).await;
        let list: Vec<(String, Option<String>)> = match fetched {
            Ok(v) if !v.is_empty() => v
                .into_iter()
                .take(12)
                .map(|(slug, _)| (slug, None))
                .collect(),
            _ => KNOWN_MODELS
                .iter()
                .map(|(m, p)| ((*m).to_string(), Some((*p).to_string())))
                .collect(),
        };
        app.last_models = list.clone();

        let mut rows = vec![Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "pick with /model <num|name> [--save]",
                Style::default().fg(C_MUTED),
            ),
        ])];
        for (i, (m, p)) in list.iter().enumerate() {
            let active = m == &agent.cfg.model;
            let mark = if active { "λ" } else { " " };
            let label = p.as_deref().unwrap_or(&agent.cfg.provider);
            rows.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(mark, Style::default().fg(C_ACCENT)),
                Span::styled(format!(" {:>2}  ", i + 1), Style::default().fg(C_FAINT)),
                Span::styled(
                    format!("{m:<22}"),
                    if active {
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
                Span::styled(label.to_string(), Style::default().fg(C_MUTED)),
            ]));
        }
        app.blocks.push(Block::Plain(rows));
        app.scroll_from_bottom = 0;
        return Ok(());
    }

    let save_default = args.contains(&"--save") || args.contains(&"--default");
    let pos: Vec<&str> = args
        .iter()
        .copied()
        .filter(|a| *a != "--save" && *a != "--default")
        .collect();
    let Some(first) = pos.first().copied() else {
        return Ok(());
    };

    let (chosen_model, chosen_provider) = if let Ok(idx) = first.parse::<usize>()
        && idx >= 1
        && idx <= app.last_models.len()
    {
        let (m, p) = &app.last_models[idx - 1];
        (
            m.clone(),
            pos.get(1).map(|s| (*s).to_string()).or_else(|| p.clone()),
        )
    } else {
        let inferred = pos.get(1).map(|s| (*s).to_string()).or_else(|| {
            KNOWN_MODELS
                .iter()
                .find(|(m, _)| *m == first)
                .map(|(_, p)| (*p).to_string())
        });
        (first.to_string(), inferred)
    };

    let converted = agent.switch_model(chosen_model, chosen_provider.as_deref())?;
    let conv_note = if converted {
        " · transcript converted"
    } else {
        ""
    };

    if save_default {
        let mut global = Config::load_global(&agent.home)?;
        global.provider = agent.cfg.provider.clone();
        global.model = agent.cfg.model.clone();
        global.api_base = agent.cfg.api_base.clone();
        global.api_key_env = agent.cfg.api_key_env.clone();
        global.auth = agent.cfg.auth.clone();
        global.save_global(&agent.home)?;
        app.push_note(
            "✓",
            C_SAGE,
            format!(
                "{} ({}){conv_note} · saved as default",
                agent.cfg.model, agent.cfg.provider
            ),
        );
    } else {
        app.push_note(
            "✓",
            C_SAGE,
            format!("{} ({}){conv_note}", agent.cfg.model, agent.cfg.provider),
        );
    }
    Ok(())
}

fn strip_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        trimmed[hashes..].strip_prefix(' ').map(|h| (hashes, h))
    } else {
        None
    }
}

fn split_numbered_item(rest: &str) -> Option<(&str, &str)> {
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let after_dot = rest[digits..].strip_prefix(". ")?;
    Some((&rest[..=digits], after_dot))
}

fn find_single_star(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'*' {
            let prev_star = i > 0 && bytes[i - 1] == b'*';
            let next_star = i + 1 < bytes.len() && bytes[i + 1] == b'*';
            if !prev_star && !next_star {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1);
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

fn load_history(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| {
            s.lines()
                .filter_map(|raw| {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    if trimmed.starts_with('"')
                        && let Ok(decoded) = serde_json::from_str::<String>(trimmed)
                    {
                        return (!decoded.trim().is_empty()).then_some(decoded);
                    }
                    Some(trimmed.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn append_history(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path)
        && let Ok(encoded) = serde_json::to_string(line)
    {
        let _ = writeln!(f, "{encoded}");
    }
}

fn one_line(s: &str, max_chars: usize) -> String {
    let clean: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max_chars {
        clean
    } else {
        let cut: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

fn context_meter_display(used: u64, window: Option<u64>) -> (String, Color) {
    let ctx = fmt_k(used);
    let Some(cw) = window.filter(|&w| w > 0) else {
        return (ctx, C_ACCENT);
    };
    let pct = (used.saturating_mul(100)) / cw;
    let base = format!("{ctx} / {}", fmt_k(cw));
    if pct >= 95 {
        (format!("{base} ({pct}%!)"), C_CORAL)
    } else if pct >= 80 {
        (format!("{base} ({pct}%)"), C_AMBER)
    } else {
        (base, C_ACCENT)
    }
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn fmt_k(n: u64) -> String {
    if n >= 100_000 {
        format!("{}k", n / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn fmt_duration(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total = secs.round() as u64;
        format!("{}m {:02}s", total / 60, total % 60)
    }
}

fn shorten_home(path: &Path) -> String {
    let full = path.display().to_string();
    if let Ok(home) = std::env::var("HOME")
        && let Some(rest) = full.strip_prefix(&home)
    {
        return format!("~{rest}");
    }
    full
}

/// `/context` label for the instruction files active in this session, or `none`.
fn instruction_files_label(files: &[(PathBuf, String)]) -> String {
    if files.is_empty() {
        return "none".to_string();
    }
    let names: Vec<String> = files.iter().map(|(p, _)| shorten_home(p)).collect();
    names.join(", ")
}

fn git_branch(dir: &Path) -> Option<String> {
    Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn auth_status_label(agent: &Agent) -> String {
    if agent.store.plan_signs(
        &agent.cfg.provider,
        &agent.cfg.auth,
        &agent.cfg.api_base,
        &agent.cfg.api_key_env,
    ) {
        return "chatgpt".to_string();
    }
    if agent
        .store
        .resolve_api_key(&agent.cfg.api_key_env)
        .is_some()
    {
        return format!("${}", agent.cfg.api_key_env);
    }
    if agent.cfg.auth == "none" {
        return "no auth".to_string();
    }
    "not signed in".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_files_label_lists_paths_or_none() {
        assert_eq!(instruction_files_label(&[]), "none");
        let files = vec![
            (PathBuf::from("/x/neo-home/AGENTS.md"), String::new()),
            (PathBuf::from("/x/repo/AGENTS.md"), String::new()),
        ];
        assert_eq!(
            instruction_files_label(&files),
            "/x/neo-home/AGENTS.md, /x/repo/AGENTS.md"
        );
    }

    #[test]
    fn spinner_color_breathes_through_palette_and_wraps() {
        let n = SPINNER_COLORS.len();
        assert_eq!(SPINNER_GLYPH, "λ");
        for tick in 0..n * 4 {
            // Each palette step is held for two ticks, then the cycle repeats.
            assert_eq!(spinner_color(tick), SPINNER_COLORS[(tick / 2) % n]);
            assert_eq!(spinner_color(tick), spinner_color(tick + n * 2));
        }
        assert_eq!(spinner_color(0), C_FAINT);
        assert_eq!(spinner_color(1), C_FAINT);
        assert_eq!(spinner_color(6), C_CODE);
        assert_eq!(spinner_color(n * 2 - 1), C_MUTED);
        assert_eq!(spinner_color(n * 2), C_FAINT);
        // Smooth: every step (including the wrap) moves to a different colour,
        // and the brightest step is flanked by the accent on both sides.
        for i in 0..n {
            assert_ne!(SPINNER_COLORS[i], SPINNER_COLORS[(i + 1) % n]);
        }
        assert_eq!(spinner_color(4), spinner_color(8));
        // Extreme ticks index safely.
        assert!(SPINNER_COLORS.contains(&spinner_color(usize::MAX)));
        assert!(SPINNER_COLORS.contains(&spinner_color(usize::MAX - 1)));
    }

    #[test]
    fn markdown_lines_render_headings_inline_lists_and_code() {
        let md = "## Findings\n- run `cargo test` for **safety** and *clarity*\n1. First step\n```rust\nlet x = **raw**;\n```";
        let lines = render_markdown_lines(md);
        let texts: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(texts.iter().any(|t| t.trim() == "Findings"));
        assert!(
            texts
                .iter()
                .any(|t| t.contains("• run cargo test for safety and clarity"))
        );
        assert!(texts.iter().any(|t| t.contains("1. First step")));
        assert!(texts.iter().any(|t| t.contains("│ let x = **raw**;")));
    }

    #[test]
    fn duration_and_k_formatting_work() {
        assert_eq!(fmt_duration(4.23), "4.2s");
        assert_eq!(fmt_duration(74.0), "1m 14s");
        assert_eq!(fmt_k(850), "850");
        assert_eq!(fmt_k(14_200), "14.2k");
        assert_eq!(fmt_k(400_000), "400k");
    }

    #[test]
    fn slash_completion_and_ghost_hint_work() {
        let candidates: Vec<String> = vec![
            "/model".into(),
            "/prompt".into(),
            "/plugins".into(),
            "/review".into(),
        ];
        assert_eq!(
            slash_ghost_suffix("/pl", &candidates).as_deref(),
            Some("ugins")
        );
        assert_eq!(
            complete_slash_input("/pl", &candidates).as_deref(),
            Some("/plugins")
        );
        assert_eq!(
            complete_slash_input("/pr", &candidates).as_deref(),
            Some("/prompt")
        );
        assert_eq!(slash_ghost_suffix("/plugins ", &candidates), None);
    }

    #[test]
    fn hydrate_resumed_blocks_strips_context_and_harness_notes() {
        let items = vec![
            serde_json::json!({
                "role": "user",
                "content": "<context>\n<environment>\ncwd: /tmp\n</environment>\n</context>\n\nfix the bug"
            }),
            serde_json::json!({
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Fixed in main.rs." }]
            }),
            serde_json::json!({
                "role": "user",
                "content": "[harness] turn 1 | context 100 tokens"
            }),
        ];
        let blocks = hydrate_blocks_from_items(&items);
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[0], Block::User(s) if s == "fix the bug"));
        assert!(matches!(&blocks[1], Block::Assistant { text, .. } if text == "Fixed in main.rs."));
    }

    fn dummy_app() -> App {
        App {
            blocks: Vec::new(),
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            scroll_from_bottom: 0,
            last_max_scroll: 0,
            last_canvas_width: 0,
            pending_prompts: VecDeque::new(),
            verbose: false,
            last_turn_s: None,
            last_models: Vec::new(),
            slash_candidates: Vec::new(),
            header: HeaderSnapshot {
                model: "gpt-6-astra".into(),
                effort: "medium".into(),
                dir: "~/repo".into(),
                branch: Some("main".into()),
                auth_label: "api key".into(),
                tools: "bash".into(),
                active_plugins: 0,
                custom_prompt: false,
                sandbox: false,
                turn: 0,
                last_context_tokens: 0,
                context_window: None,
                input_tokens: 0,
                cached_tokens: 0,
                cost_usd: 0.0,
                cost_known: true,
            },
            spinner_tick: 0,
            last_ctrl_c: None,
            running: None,
            should_quit: false,
        }
    }

    #[test]
    fn delete_word_back_handles_multibyte_unicode_whitespace() {
        let mut app = dummy_app();
        // U+00A0 (2-byte NBSP) and U+3000 (3-byte ideographic space) must never panic.
        app.input = "hello\u{00A0}world".into();
        app.cursor = app.input.len();
        app.delete_word_back();
        assert_eq!(app.input, "hello\u{00A0}");

        app.input = "alpha\u{3000}beta".into();
        app.cursor = app.input.len();
        app.delete_word_back();
        assert_eq!(app.input, "alpha\u{3000}");
    }

    #[test]
    fn history_roundtrips_multiline_prompts_and_loads_legacy_plain_lines() {
        let tmp = std::env::temp_dir().join(format!("neo-hist-test-{}.txt", std::process::id()));
        let _ = fs::remove_file(&tmp);
        fs::write(&tmp, "legacy plain entry\n").unwrap();
        append_history(&tmp, "line one\nline two\nline three");
        append_history(&tmp, "second \"quoted\" prompt");
        let loaded = load_history(&tmp);
        let _ = fs::remove_file(&tmp);
        assert_eq!(
            loaded,
            vec![
                "legacy plain entry",
                "line one\nline two\nline three",
                "second \"quoted\" prompt"
            ]
        );
    }

    #[test]
    fn tui_renders_multiline_user_exact_word_wrap_scroll_and_wide_char_cursor() {
        use ratatui::backend::TestBackend;

        let mut app = dummy_app();
        app.blocks
            .push(Block::User("first line\nsecond line".into()));
        // Long word-wrapped paragraph ending with a sentinel that must not be clipped at the bottom.
        let long_prose = format!("{} BOTTOM_SENTINEL", "wordwrappingtest ".repeat(30));
        app.blocks.push(Block::assistant(long_prose));

        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();

        let buf = terminal.backend().buffer();
        let screen: String = (0..12)
            .map(|y| (0..40).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("BOTTOM_SENTINEL"),
            "bottom sentinel was clipped by wrap undercount:\n{screen}"
        );
        assert!(app.last_max_scroll > 0);

        // Overscroll via PageUp must clamp to last_max_scroll (no dead-zone debt).
        for _ in 0..25 {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
                12,
            );
        }
        assert_eq!(app.scroll_from_bottom, app.last_max_scroll);

        // Scroll to top and confirm multi-line User prompt renders on two separate rows.
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        let top_buf = terminal.backend().buffer();
        let top_rows: Vec<String> = (0..12)
            .map(|y| {
                (0..40)
                    .map(|x| top_buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        let r1 = top_rows.iter().position(|r| r.contains("first line"));
        let r2 = top_rows.iter().position(|r| r.contains("second line"));
        assert!(
            r1.is_some() && r2.is_some() && r1 != r2,
            "multi-line user prompt was smashed: {top_rows:?}"
        );

        // Wide characters (2 cols each) in composer must place cursor at display width, not char count.
        app.input = "你好ab".into();
        app.cursor = app.input.len();
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        // prompt_cols (4: "  λ ") + width("你好") (4) + width("ab") (2) = 10
        assert_eq!(cursor.x, 10);

        // Cancelling a turn clears queued pending_prompts.
        app.pending_prompts.push_back("queued 1".into());
        app.pending_prompts.push_back("queued 2".into());
        cancel_running_turn(&mut app);
        assert!(app.pending_prompts.is_empty());
    }

    #[test]
    fn context_meter_display_warns_at_80_and_95_percent() {
        let (lbl_ok, col_ok) = context_meter_display(50_000, Some(200_000));
        assert_eq!(lbl_ok, "50.0k / 200k");
        assert_eq!(col_ok, C_ACCENT);

        let (lbl_warn, col_warn) = context_meter_display(165_000, Some(200_000));
        assert_eq!(lbl_warn, "165k / 200k (82%)");
        assert_eq!(col_warn, C_AMBER);

        let (lbl_crit, col_crit) = context_meter_display(192_000, Some(200_000));
        assert_eq!(lbl_crit, "192k / 200k (96%!)");
        assert_eq!(col_crit, C_CORAL);

        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2048), "2.0 KB");
        assert_eq!(fmt_bytes(2 * 1024 * 1024), "2.0 MB");
    }

    #[test]
    fn mouse_and_streaming_scroll_pin_user_viewport_and_preserve_on_notice() {
        use ratatui::backend::TestBackend;

        let mut app = dummy_app();
        app.blocks.push(Block::assistant(
            (0..30)
                .map(|i| format!("line-{i:02}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ));

        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        let initial_max = app.last_max_scroll;
        assert!(initial_max > 10);

        // Mouse wheel up moves viewport upward and clamps cleanly.
        app.scroll_up(6);
        assert_eq!(app.scroll_from_bottom, 6);
        let pinned_top = initial_max - app.scroll_from_bottom;

        // Streaming new assistant lines below must keep the visible top line pinned.
        app.push_assistant_delta("\nline-30\nline-31\nline-32\nline-33");
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        assert_eq!(app.last_max_scroll - app.scroll_from_bottom, pinned_top);

        // Grow/shrink of the composer (e.g. Shift+Enter then Backspace) must not ratchet upward.
        app.insert_char('\n');
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        assert_eq!(app.last_max_scroll - app.scroll_from_bottom, pinned_top);
        app.backspace();
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        assert_eq!(app.last_max_scroll - app.scroll_from_bottom, pinned_top);

        // Background notices must not yank the scrolled-up user back to the bottom.
        app.handle_agent_event(AgentEvent::Notice("retrying".into()));
        assert!(app.scroll_from_bottom > 0);

        // Ctrl+Home jumps to top, Ctrl+End jumps back to bottom, mouse scroll down moves down.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
            12,
        );
        assert_eq!(app.scroll_from_bottom, app.last_max_scroll);
        app.scroll_down(3);
        assert_eq!(app.scroll_from_bottom, app.last_max_scroll - 3);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
            12,
        );
        assert_eq!(app.scroll_from_bottom, 0);
    }
}
