use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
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
use crate::providers::{KNOWN_MODELS, default_context_window, fetch_remote_models};
use crate::session::{Config, discover_skills, load_skill_prompt, new_session_dir};
use crate::{NeoError, Result, VERSION};

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// Restrained foreground-only palette (zero opaque fills so transparent terminals stay glass-clean).
const C_MUTED: Color = Color::Indexed(245);
const C_FAINT: Color = Color::Indexed(240);
const C_ACCENT: Color = Color::Indexed(109); // calm sage-teal
const C_CODE: Color = Color::Indexed(152); // cool mist
const C_SAGE: Color = Color::Indexed(114); // soft sage green
const C_AMBER: Color = Color::Indexed(221); // warm amber
const C_CORAL: Color = Color::Indexed(203); // soft coral

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl TerminalGuard {
    fn enter(workdir: &Path) -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let name = workdir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("neo");
        let _ = write!(stdout, "\x1b]0;λ neo · {name}\x07");
        let _ = stdout.flush();
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen, Show);
        let _ = self.terminal.show_cursor();
    }
}

enum InputMsg {
    Key(KeyEvent),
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
    fn from_agent(agent: &Agent) -> Self {
        Self {
            model: agent.cfg.model.clone(),
            effort: agent
                .cfg
                .reasoning_effort
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            dir: shorten_home(&agent.cfg.workdir),
            branch: git_branch(&agent.cfg.workdir),
            auth_label: auth_status_label(agent),
            tools: agent.cfg.tools.join(", "),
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
    Assistant(String),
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
    verbose: bool,
    last_turn_s: Option<f64>,
    last_models: Vec<(String, Option<String>)>,
    header: HeaderSnapshot,
    spinner_tick: usize,
    last_ctrl_c: Option<Instant>,
    running: Option<RunningState>,
    should_quit: bool,
}

impl App {
    fn new(agent: &Agent) -> Self {
        let history = load_history(&agent.home.join("history.txt"));
        Self {
            blocks: Vec::new(),
            input: String::new(),
            cursor: 0,
            history,
            history_idx: None,
            scroll_from_bottom: 0,
            verbose: false,
            last_turn_s: None,
            last_models: Vec::new(),
            header: HeaderSnapshot::from_agent(agent),
            spinner_tick: 0,
            last_ctrl_c: None,
            running: None,
            should_quit: false,
        }
    }

    fn push_note(&mut self, glyph: &'static str, color: Color, text: impl Into<String>) {
        self.blocks.push(Block::Note {
            glyph,
            color,
            text: text.into(),
        });
        self.scroll_from_bottom = 0;
    }

    fn push_assistant_delta(&mut self, delta: &str) {
        if let Some(Block::Assistant(buf)) = self.blocks.last_mut() {
            buf.push_str(delta);
        } else {
            self.blocks.push(Block::Assistant(delta.to_string()));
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
                self.push_note(
                    "↺",
                    C_MUTED,
                    format!("context pruned ({before} -> {after} items)"),
                );
            }
            AgentEvent::StatusLine(_) => {}
            AgentEvent::Notice(msg) => {
                self.push_note("!", C_AMBER, msg);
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
            .rfind(char::is_whitespace)
            .map(|i| i + 1)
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

pub async fn run_interactive(agent: Agent, trusted: bool) -> Result<()> {
    if !io::stdout().is_terminal() {
        return Err(NeoError::Message(
            "interactive mode requires a TTY; use `neo -p \"...\"` for non-interactive runs".into(),
        ));
    }

    let mut guard = TerminalGuard::enter(&agent.cfg.workdir)?;
    let mut app = App::new(&agent);
    let mut idle_agent: Option<Agent> = Some(agent);

    let stop_reader = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_reader);
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<InputMsg>();
    let reader_thread = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => {
                    if let Ok(ev) = event::read() {
                        match ev {
                            Event::Key(k) if k.kind == KeyEventKind::Press => {
                                if in_tx.send(InputMsg::Key(k)).is_err() {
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
    });

    let mut tick = tokio::time::interval(Duration::from_millis(85));
    let mut pending_prompt: Option<String> = None;

    while !app.should_quit {
        guard.terminal.draw(|f| draw_ui(f, &app))?;

        tokio::select! {
            _ = tick.tick() => {
                if app.running.is_some() {
                    app.spinner_tick = app.spinner_tick.wrapping_add(1);
                }
                poll_running(&mut app, &mut idle_agent);
                if idle_agent.is_some()
                    && let Some(queued) = pending_prompt.take()
                {
                    start_turn(&mut app, &mut idle_agent, queued, trusted);
                }
            }
            maybe_msg = in_rx.recv() => {
                let Some(msg) = maybe_msg else { break };
                match msg {
                    InputMsg::Resize => {}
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
                                    match handle_slash(&submitted, ag, trusted, &mut app).await? {
                                        SlashOutcome::Exit => app.should_quit = true,
                                        SlashOutcome::Handled => {
                                            app.header = HeaderSnapshot::from_agent(ag);
                                        }
                                        SlashOutcome::RunPrompt(expanded) => {
                                            app.header = HeaderSnapshot::from_agent(ag);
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
                                pending_prompt = Some(submitted.clone());
                                app.push_note("·", C_MUTED, "queued for next turn");
                            }
                        }
                    }
                }
                poll_running(&mut app, &mut idle_agent);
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

fn poll_running(app: &mut App, idle_agent: &mut Option<Agent>) {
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
        app.header = HeaderSnapshot::from_agent(&ag);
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
}

fn handle_key(app: &mut App, key: KeyEvent, term_height: u16) -> Option<String> {
    let page = (term_height.saturating_sub(6) / 2).max(4) as usize;
    match (key.code, key.modifiers) {
        (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
            if let Some(run) = app.running.as_ref() {
                let _ = run.cancel_tx.send(true);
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
            if let Some(run) = app.running.as_ref() {
                let _ = run.cancel_tx.send(true);
            } else if app.scroll_from_bottom > 0 {
                app.scroll_from_bottom = 0;
            }
        }
        (KeyCode::PageUp, _) => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(page);
        }
        (KeyCode::PageDown, _) => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(page);
        }
        (KeyCode::Up, m) if m.contains(KeyModifiers::SHIFT) || m.contains(KeyModifiers::ALT) => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(3);
        }
        (KeyCode::Down, m) if m.contains(KeyModifiers::SHIFT) || m.contains(KeyModifiers::ALT) => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(3);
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

fn draw_ui(frame: &mut Frame<'_>, app: &App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // Header + top rule
            Constraint::Min(3),    // Scrollable conversation canvas
            Constraint::Length(3), // Bottom rule + composer + telemetry footer
        ])
        .split(area);

    draw_header(frame, chunks[0], app);
    draw_canvas(frame, chunks[1], app);
    draw_composer(frame, chunks[2], app);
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
    let right_plain = if h.sandbox {
        format!("{} · sandbox  ", h.auth_label)
    } else {
        format!("{} · {}  ", h.auth_label, h.tools)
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
            top_spans.push(Span::styled("sandbox  ", Style::default().fg(C_SAGE)));
        } else {
            top_spans.push(Span::styled(
                format!("{}  ", h.tools),
                Style::default().fg(C_MUTED),
            ));
        }
    }

    let rule_w = w.saturating_sub(4);
    let rule = Line::from(vec![
        Span::raw("  "),
        Span::styled("─".repeat(rule_w), Style::default().fg(C_FAINT)),
    ]);

    let para = Paragraph::new(vec![Line::from(top_spans), rule]);
    frame.render_widget(para, area);
}

fn draw_canvas(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let width = area.width.max(20) as usize;

    if app.blocks.is_empty() && app.running.is_none() {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                format!(
                    "v{VERSION} · {} · {} · {}",
                    app.header.auth_label,
                    app.header.tools,
                    if app.header.sandbox {
                        "sandbox on"
                    } else {
                        "sandbox off"
                    }
                ),
                Style::default().fg(C_MUTED),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "type a task, or /model · /skills · /effort · /help",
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
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled("λ ", Style::default().fg(C_ACCENT)),
                        Span::styled(
                            text.clone(),
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    prev_was_tool = false;
                }
                Block::Assistant(md) => {
                    lines.push(Line::default());
                    lines.extend(render_markdown_lines(md));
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
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(*glyph, Style::default().fg(*color)),
                        Span::styled(format!(" {text}"), Style::default().fg(C_MUTED)),
                    ]));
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
        let frame_ch = SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()];
        let elapsed = fmt_duration(run.started.elapsed().as_secs_f64());
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(frame_ch, Style::default().fg(C_ACCENT)),
            Span::raw(" "),
            Span::styled(run.label.clone(), Style::default().fg(C_MUTED)),
            Span::raw("  "),
            Span::styled(elapsed, Style::default().fg(C_FAINT)),
        ]));
    }
    lines.push(Line::default());

    let total_visual: usize = lines.iter().map(|l| visual_line_rows(l, width)).sum();
    let view_h = area.height as usize;
    let max_scroll = total_visual.saturating_sub(view_h);
    let clamped_from_bottom = app.scroll_from_bottom.min(max_scroll);
    let scroll_y = max_scroll.saturating_sub(clamped_from_bottom);
    let scroll_u16 = u16::try_from(scroll_y).unwrap_or(u16::MAX);

    let para = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_u16, 0));
    frame.render_widget(para, area);
}

fn draw_composer(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let w = area.width as usize;
    let scroll_badge = if app.scroll_from_bottom > 0 {
        " ↑ scrolled (Esc to jump) "
    } else {
        ""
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

    // Visible slice of composer input if longer than terminal width.
    let prompt_cols = 4usize; // "  λ "
    let avail = w.saturating_sub(prompt_cols + 2).max(8);
    let cursor_chars = app.input[..app.cursor].chars().count();
    let start_char = cursor_chars.saturating_sub(avail.saturating_sub(1));
    let visible_text: String = app.input.chars().skip(start_char).take(avail).collect();
    let input_line = Line::from(vec![
        Span::raw("  "),
        Span::styled("λ ", Style::default().fg(C_ACCENT)),
        Span::raw(visible_text),
    ]);

    // Bottom quiet telemetry bar.
    let h = &app.header;
    let mut left_spans: Vec<Span<'static>> = vec![Span::raw("  ")];
    let left_len: usize;
    if app.running.is_some() {
        let s = "esc interrupt · pgup/pgdn scroll";
        left_len = 2 + s.len();
        left_spans.push(Span::styled(s, Style::default().fg(C_MUTED)));
    } else if h.turn > 0 {
        let ctx = fmt_k(h.last_context_tokens);
        let win = h
            .context_window
            .map(|cw| format!(" / {}", fmt_k(cw)))
            .unwrap_or_default();
        let mut plain = format!("  turn {} · {ctx}{win}", h.turn);
        left_spans.push(Span::styled(
            format!("turn {}", h.turn),
            Style::default().fg(C_MUTED),
        ));
        left_spans.push(Span::styled(" · ", Style::default().fg(C_FAINT)));
        left_spans.push(Span::styled(
            format!("{ctx}{win}"),
            Style::default().fg(C_ACCENT),
        ));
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
        let s = "ready · pgup/pgdn scroll";
        left_len = 2 + s.len();
        left_spans.push(Span::styled(s, Style::default().fg(C_FAINT)));
    }

    let right_hint = "/model  /skills  /help  ";
    let gap = w.saturating_sub(left_len + right_hint.len());
    if gap >= 2 {
        left_spans.push(Span::raw(" ".repeat(gap)));
        left_spans.push(Span::styled(right_hint, Style::default().fg(C_FAINT)));
    }

    let para = Paragraph::new(vec![rule_line, input_line, Line::from(left_spans)]);
    frame.render_widget(para, area);

    let cursor_col =
        (prompt_cols + cursor_chars.saturating_sub(start_char)).min(w.saturating_sub(1)) as u16;
    frame.set_cursor_position((area.x + cursor_col, area.y + 1));
}

fn visual_line_rows(line: &Line<'_>, width: usize) -> usize {
    let chars: usize = line.spans.iter().map(|s| s.content.chars().count()).sum();
    if chars == 0 || width == 0 {
        1
    } else {
        chars.div_ceil(width)
    }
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
                ("/effort [low|medium|high]", "set reasoning effort (--save)"),
                ("/skills", "list skills (run any with /<skill> [args])"),
                ("/tools [+|-subagent|save]", "toggle optional tools"),
                ("/sandbox", "toggle OS write sandbox"),
                ("/verbose", "toggle bash command and output previews"),
                ("/clear", "clear the viewport"),
                ("/login", "sign in with ChatGPT"),
                ("/context", "show transcript.json path and context size"),
                ("/stats", "show full session meter"),
                ("/new", "start a fresh session"),
                ("/exit", "quit Neo"),
            ]
            .into_iter()
            .map(|(c, d)| {
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("{c:<28}"),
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
            let skills = discover_skills(&agent.home, &agent.cfg.workdir, trusted);
            if skills.is_empty() {
                app.push_note(
                    "·",
                    C_MUTED,
                    "no skills found (~/.neo/skills/*/SKILL.md or .neo/skills/*/SKILL.md)",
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
        "/stats" => {
            app.push_note("·", C_MUTED, agent.status_line());
        }
        "/context" => {
            app.push_note(
                "·",
                C_MUTED,
                format!(
                    "{} ({} items · {} tokens · {} edits)",
                    agent.transcript_path().display(),
                    agent.items.len(),
                    agent.meta.last_context_tokens,
                    agent.meta.transcript_edits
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
            app.push_note(
                "✓",
                C_SAGE,
                format!("sandbox {}", if agent.cfg.sandbox { "on" } else { "off" }),
            );
        }
        "/login" => match agent.store.login_chatgpt(&agent.client, false, false).await {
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
            Err(err) => app.push_note("✗", C_CORAL, err.to_string()),
        },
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
        "/tools" => match args.get(1).copied() {
            None => {
                app.push_note(
                    "·",
                    C_MUTED,
                    format!(
                        "tools: {} (toggle: /tools +subagent | -subagent | save)",
                        agent.cfg.tools.join(", ")
                    ),
                );
            }
            Some("+subagent" | "subagent") => {
                agent.cfg.enable_tool("subagent");
                agent.load_prompt();
                agent.save_config()?;
                app.push_note("✓", C_SAGE, "enabled subagent");
            }
            Some("-subagent") => {
                agent.cfg.disable_tool("subagent");
                agent.load_prompt();
                agent.save_config()?;
                app.push_note("✓", C_SAGE, "disabled subagent (bash only)");
            }
            Some("save") => {
                let mut global = Config::load_global(&agent.home)?;
                global.tools = agent.cfg.tools.clone();
                global.save_global(&agent.home)?;
                app.push_note(
                    "✓",
                    C_SAGE,
                    format!("saved default tools ({})", global.tools.join(", ")),
                );
            }
            Some(other) => {
                app.push_note(
                    "!",
                    C_AMBER,
                    format!("unknown option `{other}` (+subagent | -subagent | save)"),
                );
            }
        },
        "/model" => handle_model_slash(&args[1..], agent, app).await?,
        "/new" => {
            let sdir = new_session_dir(&agent.home)?;
            let fresh = Agent::open(agent.home.clone(), sdir, agent.cfg.clone())?;
            *agent = fresh;
            app.blocks.clear();
            app.scroll_from_bottom = 0;
            app.last_turn_s = None;
            app.push_note("✓", C_SAGE, "new session");
        }
        _ => {
            let skill_name = head.trim_start_matches('/');
            let skills = discover_skills(&agent.home, &agent.cfg.workdir, trusted);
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
                false,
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
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn append_history(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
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
}
