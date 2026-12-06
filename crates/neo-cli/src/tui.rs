//! Ratatui + Crossterm workspace renderer, RAII terminal guard, and async event loop.

use std::io::{self, Stdout};
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle as StdJoinHandle;
use std::time::Duration;

use crossterm::event::{self, Event as TermEvent};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use neo_daemon::DaemonClient;
use neo_protocol::{
    ClientCmd, DiffStats, ThreadStatus, ThreadSummary, ToolCallStatus, TranscriptItem,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;

use crate::app::{App, CrossActionKind, InputMode, NewThreadFocus, UiAction};

const TICK_INTERVAL: Duration = Duration::from_millis(200);
const MAX_TOOL_OUTPUT_LINES: usize = 8;
const MAX_INLINE_DIFF_LINES: usize = 16;

/// RAII terminal guard that guarantees raw mode and the alternate screen are always restored.
pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    suspended: bool,
}

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let _ = disable_raw_mode();
                let mut out = io::stdout();
                let _ = execute!(out, LeaveAlternateScreen);
                return Err(err);
            }
        };
        terminal.clear()?;
        Ok(Self {
            terminal,
            suspended: false,
        })
    }

    pub fn draw(&mut self, app: &mut App) -> io::Result<()> {
        self.terminal.draw(|frame| render(app, frame))?;
        Ok(())
    }

    /// Temporarily leaves alternate screen and raw mode so an interactive shell can own the TTY.
    pub fn suspend(&mut self) -> io::Result<()> {
        if self.suspended {
            return Ok(());
        }
        disable_raw_mode()?;
        execute!(self.terminal.backend_mut(), LeaveAlternateScreen)?;
        self.terminal.show_cursor()?;
        self.suspended = true;
        Ok(())
    }

    /// Re-enters alternate screen and raw mode and schedules a full screen redraw.
    pub fn resume(&mut self) -> io::Result<()> {
        if !self.suspended {
            return Ok(());
        }
        enable_raw_mode()?;
        execute!(self.terminal.backend_mut(), EnterAlternateScreen)?;
        self.terminal.clear()?;
        self.suspended = false;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if !self.suspended {
            let _ = disable_raw_mode();
            let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
            let _ = self.terminal.show_cursor();
        }
    }
}

struct InputReader {
    stop: Arc<AtomicBool>,
    handle: Option<StdJoinHandle<()>>,
}

impl InputReader {
    fn spawn(tx: mpsc::UnboundedSender<TermEvent>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match event::poll(Duration::from_millis(50)) {
                    Ok(true) => match event::read() {
                        Ok(ev) => {
                            if tx.send(ev).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for InputReader {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Runs the interactive TUI workspace event loop until the user detaches or the daemon closes.
pub async fn run_tui(client: DaemonClient, mut app: App) -> Result<(), String> {
    let (mut reader, mut writer) = client.into_split();
    writer
        .send(&ClientCmd::Hello)
        .await
        .map_err(|err| format!("failed to send Hello to daemon: {err}"))?;

    let mut guard =
        TerminalGuard::enter().map_err(|err| format!("failed to initialize terminal: {err}"))?;

    let (mut term_tx, mut term_rx) = mpsc::unbounded_channel::<TermEvent>();
    let mut input_reader = InputReader::spawn(term_tx.clone());
    let mut tick = tokio::time::interval(TICK_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    guard
        .draw(&mut app)
        .map_err(|err| format!("terminal render error: {err}"))?;

    loop {
        let mut actions = Vec::new();
        let mut should_redraw = false;

        tokio::select! {
            maybe_term = term_rx.recv() => {
                match maybe_term {
                    Some(TermEvent::Key(key)) => {
                        actions.extend(app.handle_key(key));
                        should_redraw = true;
                    }
                    Some(TermEvent::Resize(_, _)) => {
                        should_redraw = true;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            maybe_msg = reader.recv() => {
                match maybe_msg {
                    Some(msg) => {
                        actions.extend(app.handle_daemon_msg(msg));
                        should_redraw = true;
                    }
                    None => {
                        app.set_flash("Disconnected from neo daemon");
                        let _ = guard.draw(&mut app);
                        break;
                    }
                }
            }
            _ = tick.tick() => {
                app.on_tick();
                should_redraw = true;
            }
        }

        let mut should_quit = false;
        for action in actions {
            match action {
                UiAction::SendCmd(cmd) => {
                    if let Err(err) = writer.send(&cmd).await {
                        app.set_flash(format!("Daemon send failed: {err}"));
                    }
                }
                UiAction::OpenShell(cwd) => {
                    input_reader.stop_and_join();
                    if let Err(err) = guard.suspend() {
                        app.set_flash(format!("Failed to suspend TUI: {err}"));
                    } else {
                        let shell_res = run_interactive_shell(&cwd);
                        if let Err(err) = guard.resume() {
                            return Err(format!("failed to resume terminal after shell: {err}"));
                        }
                        if let Err(err) = shell_res {
                            app.set_flash(err);
                        } else {
                            app.set_flash(format!("Returned from shell ({})", cwd.display()));
                            if let Some(active) = app.active_thread() {
                                let _ = writer
                                    .send(&ClientCmd::GetDiff {
                                        thread_id: active.id.clone(),
                                    })
                                    .await;
                            }
                        }
                    }
                    let (new_tx, new_rx) = mpsc::unbounded_channel();
                    term_tx = new_tx;
                    term_rx = new_rx;
                    input_reader = InputReader::spawn(term_tx.clone());
                    should_redraw = true;
                }
                UiAction::Quit => {
                    should_quit = true;
                }
            }
        }

        if should_quit {
            break;
        }
        if should_redraw {
            guard
                .draw(&mut app)
                .map_err(|err| format!("terminal render error: {err}"))?;
        }
    }

    input_reader.stop_and_join();
    Ok(())
}

fn run_interactive_shell(cwd: &Path) -> Result<(), String> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string());
    let status = StdCommand::new(&shell)
        .current_dir(cwd)
        .status()
        .map_err(|err| format!("failed to spawn shell '{shell}': {err}"))?;
    if !status.success() {
        return Err(format!("shell exited with status {status}"));
    }
    Ok(())
}

/// Renders the entire Neo workspace frame cleanly into `frame`.
pub fn render(app: &mut App, frame: &mut Frame<'_>) {
    let area = frame.area();
    if area.width < 10 || area.height < 6 {
        return;
    }

    let pending_approval = app.global_pending_approval();
    let banner_height = if pending_approval.is_some() { 3 } else { 0 };
    let footer_height = match app.input_mode {
        InputMode::Compose => 3,
        _ => 2,
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(banner_height),
            Constraint::Length(footer_height),
        ])
        .split(area);

    render_header(app, frame, chunks[0]);
    render_body(app, frame, chunks[1]);
    if let Some(approval) = pending_approval {
        render_approval_banner(&approval, frame, chunks[2]);
    }
    render_footer(app, frame, chunks[3]);

    match app.input_mode {
        InputMode::NewThreadModal => render_new_thread_modal(app, frame, area),
        InputMode::ModelPicker => render_model_picker(app, frame, area),
        InputMode::CrossActionModal { kind } => render_cross_action_modal(app, frame, area, kind),
        InputMode::CommitModal => render_commit_modal(app, frame, area),
        InputMode::HelpOverlay => render_help_overlay(frame, area),
        InputMode::Normal | InputMode::Compose => {}
    }
}

fn render_header(app: &App, frame: &mut Frame<'_>, area: Rect) {
    let mut left_spans = vec![
        Span::styled(
            " neo ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];

    if let Some(thread) = app.active_thread() {
        left_spans.push(Span::styled(
            format!("[{}]", thread.harness_id),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        if let Some(model) = &thread.model {
            left_spans.push(Span::styled(
                format!(" {model}"),
                Style::default().fg(Color::Gray),
            ));
        }
        if let Some(branch) = &thread.branch {
            left_spans.push(Span::styled(
                format!("  ⎇ {branch}"),
                Style::default().fg(Color::Magenta),
            ));
        }
        append_diff_spans(&mut left_spans, thread.diff_stats);
    } else {
        let avail = app.available_harnesses().len();
        left_spans.push(Span::styled(
            format!("{avail} harness(es) ready"),
            Style::default().fg(Color::Gray),
        ));
    }

    let pending_total = app.total_pending_approvals();
    if pending_total > 0 {
        let label = if pending_total == 1 {
            " ! 1 approval needed ".to_string()
        } else {
            format!(" ! {pending_total} approvals needed ")
        };
        left_spans.push(Span::raw("  "));
        left_spans.push(Span::styled(
            label,
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let header = Paragraph::new(Line::from(left_spans))
        .style(Style::default().bg(Color::Rgb(24, 28, 36)).fg(Color::White));
    frame.render_widget(header, area);
}

fn render_body(app: &mut App, frame: &mut Frame<'_>, area: Rect) {
    let show_rail = app.show_sidebar && area.width >= 56;
    if show_rail {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(28), Constraint::Min(20)])
            .split(area);
        render_sidebar(app, frame, cols[0]);
        render_main_pane(app, frame, cols[1]);
    } else {
        render_main_pane(app, frame, area);
    }
}

fn render_sidebar(app: &App, frame: &mut Frame<'_>, area: Rect) {
    let block = Block::default()
        .title(format!(" Threads ({}) ", app.threads.len()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));

    if app.threads.is_empty() {
        let empty = Paragraph::new(vec![
            Line::raw(""),
            Line::styled("  No threads yet.", Style::default().fg(Color::DarkGray)),
            Line::styled("  Press 'n' to start.", Style::default().fg(Color::Cyan)),
        ])
        .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let spinner = app.spinner_char();
    let max_title_chars = area.width.saturating_sub(6) as usize;
    let items: Vec<ListItem<'_>> = app
        .threads
        .iter()
        .enumerate()
        .map(|(idx, thread)| {
            let (glyph, glyph_style) = status_glyph(thread.status, spinner);
            let selected = idx == app.selected_idx;
            let title_str = truncate_chars(&thread.title, max_title_chars);

            let line1 = Line::from(vec![
                Span::styled(format!("{glyph} "), glyph_style),
                Span::styled(
                    title_str,
                    if selected {
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Gray)
                    },
                ),
            ]);

            let mut meta_spans = vec![
                Span::raw("  "),
                Span::styled(
                    format!("[{}]", thread.harness_id),
                    Style::default().fg(Color::DarkGray),
                ),
            ];
            append_diff_spans(&mut meta_spans, thread.diff_stats);
            if !thread.pending_permissions.is_empty() {
                meta_spans.push(Span::styled(
                    " !",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            let line2 = Line::from(meta_spans);

            let item = ListItem::new(vec![line1, line2]);
            if selected {
                item.style(Style::default().bg(Color::Rgb(34, 42, 56)))
            } else {
                item
            }
        })
        .collect();

    let list = List::new(items).block(block);
    frame.render_widget(list, area);
}

fn render_main_pane(app: &mut App, frame: &mut Frame<'_>, area: Rect) {
    let Some(active) = app.active_thread().cloned() else {
        render_empty_workspace(app, frame, area);
        return;
    };

    if app.show_diff {
        render_diff_pane(app, &active, frame, area);
    } else {
        render_transcript_pane(app, &active, frame, area);
    }
}

fn render_empty_workspace(app: &App, frame: &mut Frame<'_>, area: Rect) {
    let block = Block::default()
        .title(" Workspace ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));

    let mut lines = vec![
        Line::raw(""),
        Line::styled(
            "  Neo — Terminal-First Multi-Agent Control Plane",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
        Line::styled(
            "  No active threads yet. Press 'n' to launch a new agent thread.",
            Style::default().fg(Color::Gray),
        ),
        Line::raw(""),
        Line::styled("  Discovered harnesses:", Style::default().fg(Color::White)),
    ];

    if app.harnesses.is_empty() {
        lines.push(Line::styled(
            "    (connecting to daemon...)",
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        for h in &app.harnesses {
            let (badge, color) = if h.available {
                ("✓", Color::Green)
            } else {
                ("·", Color::DarkGray)
            };
            lines.push(Line::from(vec![
                Span::raw("    "),
                Span::styled(badge, Style::default().fg(color)),
                Span::raw(" "),
                Span::styled(h.id.clone(), Style::default().fg(Color::White)),
                Span::styled(
                    format!("  {} [{}]", h.label, h.protocol),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "  Keys: [n] new thread  [?] help  [q] detach (daemon stays alive)",
        Style::default().fg(Color::DarkGray),
    ));

    let para = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false });
    frame.render_widget(para, area);
}

fn render_diff_pane(app: &mut App, thread: &ThreadSummary, frame: &mut Frame<'_>, area: Rect) {
    let branch_label = thread.branch.as_deref().unwrap_or("workspace");
    let title = format!(
        " Diff — {} (+{} -{}) [d: transcript] ",
        branch_label, thread.diff_stats.insertions, thread.diff_stats.deletions
    );
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let diff_text = app
        .diffs
        .get(&thread.id)
        .map(String::as_str)
        .unwrap_or_default();

    let lines: Vec<Line<'static>> = if diff_text.trim().is_empty() {
        vec![
            Line::raw(""),
            Line::styled(
                "  Working tree clean — no uncommitted changes.",
                Style::default().fg(Color::DarkGray),
            ),
        ]
    } else {
        diff_text.lines().map(style_diff_line).collect()
    };

    render_scrollable_lines(app, lines, block, frame, area);
}

fn render_transcript_pane(
    app: &mut App,
    thread: &ThreadSummary,
    frame: &mut Frame<'_>,
    area: Rect,
) {
    let (glyph, _) = status_glyph(thread.status, app.spinner_char());
    let title = format!(" {glyph} {} ", thread.title);
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(match thread.status {
            ThreadStatus::WaitingApproval => Color::Yellow,
            ThreadStatus::Error => Color::Red,
            ThreadStatus::Running => Color::Cyan,
            ThreadStatus::Idle => Color::DarkGray,
        }));

    let mut lines: Vec<Line<'static>> = Vec::new();
    let items = app
        .transcripts
        .get(&thread.id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if items.is_empty()
        && app
            .streaming_text
            .get(&thread.id)
            .is_none_or(String::is_empty)
        && app
            .streaming_thinking
            .get(&thread.id)
            .is_none_or(String::is_empty)
    {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "  Ready. Press 'i' or Enter to send a prompt.",
            Style::default().fg(Color::DarkGray),
        ));
    }

    for item in items {
        match item {
            TranscriptItem::User { text, .. } => {
                lines.push(Line::styled(
                    "You",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
                for l in text.lines() {
                    lines.push(Line::styled(
                        l.to_string(),
                        Style::default().fg(Color::White),
                    ));
                }
                lines.push(Line::raw(""));
            }
            TranscriptItem::Assistant { text, thinking, .. } => {
                if !thinking.trim().is_empty() {
                    lines.push(Line::styled(
                        "thinking",
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    ));
                    for l in thinking.lines() {
                        lines.push(Line::styled(
                            format!("  {l}"),
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        ));
                    }
                }
                if !text.is_empty() {
                    lines.push(Line::styled(
                        thread.harness_id.clone(),
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ));
                    for l in text.lines() {
                        lines.push(Line::raw(l.to_string()));
                    }
                }
                lines.push(Line::raw(""));
            }
            TranscriptItem::Tool {
                title,
                status,
                output,
                diff,
                ..
            } => {
                let (badge, badge_color) = match status {
                    ToolCallStatus::Running => ("running", Color::Cyan),
                    ToolCallStatus::Completed => ("done", Color::Green),
                    ToolCallStatus::Failed => ("failed", Color::Red),
                };
                lines.push(Line::from(vec![
                    Span::styled("▸ ", Style::default().fg(badge_color)),
                    Span::styled(
                        title.clone(),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" "),
                    Span::styled(format!("[{badge}]"), Style::default().fg(badge_color)),
                ]));
                if let Some(out) = output
                    && !out.trim().is_empty()
                {
                    let total_out_lines = out.lines().count();
                    for l in out.lines().take(MAX_TOOL_OUTPUT_LINES) {
                        lines.push(Line::styled(
                            format!("  {l}"),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                    if total_out_lines > MAX_TOOL_OUTPUT_LINES {
                        lines.push(Line::styled(
                            format!(
                                "  … ({} more lines)",
                                total_out_lines - MAX_TOOL_OUTPUT_LINES
                            ),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                }
                if let Some(d) = diff
                    && !d.trim().is_empty()
                {
                    let total_diff_lines = d.lines().count();
                    for l in d.lines().take(MAX_INLINE_DIFF_LINES) {
                        lines.push(style_diff_line(l));
                    }
                    if total_diff_lines > MAX_INLINE_DIFF_LINES {
                        lines.push(Line::styled(
                            format!(
                                "  … ({} more diff lines; press 'd' for full diff)",
                                total_diff_lines - MAX_INLINE_DIFF_LINES
                            ),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                }
                lines.push(Line::raw(""));
            }
            TranscriptItem::System { text, .. } => {
                let color = if text.starts_with("Error:") {
                    Color::Red
                } else {
                    Color::Yellow
                };
                lines.push(Line::styled(text.clone(), Style::default().fg(color)));
                lines.push(Line::raw(""));
            }
        }
    }

    // Live streaming assistant output.
    let live_thinking = app
        .streaming_thinking
        .get(&thread.id)
        .map(String::as_str)
        .unwrap_or_default();
    let live_text = app
        .streaming_text
        .get(&thread.id)
        .map(String::as_str)
        .unwrap_or_default();

    if !live_thinking.is_empty() {
        lines.push(Line::styled(
            format!("{} thinking…", app.spinner_char()),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        ));
        for l in live_thinking.lines() {
            lines.push(Line::styled(
                format!("  {l}"),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        }
    }
    if !live_text.is_empty() {
        lines.push(Line::styled(
            format!("{} {}", app.spinner_char(), thread.harness_id),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        for l in live_text.lines() {
            lines.push(Line::raw(l.to_string()));
        }
    } else if thread.status == ThreadStatus::Running {
        lines.push(Line::styled(
            format!("{} Working…", app.spinner_char()),
            Style::default().fg(Color::Cyan),
        ));
    }

    render_scrollable_lines(app, lines, block, frame, area);
}

fn render_scrollable_lines(
    app: &mut App,
    lines: Vec<Line<'_>>,
    block: Block<'_>,
    frame: &mut Frame<'_>,
    area: Rect,
) {
    let inner_height = area.height.saturating_sub(2) as usize;
    let inner_width = area.width.saturating_sub(2).max(1) as usize;

    // Estimate wrapped line count so auto-scroll lands cleanly at the bottom.
    let mut wrapped_lines: usize = 0;
    for line in &lines {
        let w = line.width();
        wrapped_lines += if w == 0 { 1 } else { w.div_ceil(inner_width) };
    }
    let max_scroll = wrapped_lines
        .saturating_sub(inner_height)
        .min(u16::MAX as usize) as u16;
    app.last_max_scroll = max_scroll;

    let scroll_y = if app.auto_scroll {
        app.scroll_offset = max_scroll;
        max_scroll
    } else {
        app.scroll_offset.min(max_scroll)
    };

    let para = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0));
    frame.render_widget(para, area);
}

fn render_approval_banner(
    approval: &crate::app::GlobalApprovalItem,
    frame: &mut Frame<'_>,
    area: Rect,
) {
    let scope = if approval.is_active_thread {
        String::new()
    } else {
        format!(" [background: {}]", approval.thread_title)
    };
    let block = Block::default()
        .title(format!(" ! Approval Required{scope} "))
        .borders(Borders::ALL)
        .border_style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );

    let detail_part = if approval.request.detail.trim().is_empty() {
        String::new()
    } else {
        let compact: String = approval
            .request
            .detail
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(48)
            .collect();
        format!(" — {compact}")
    };

    let line = Line::from(vec![
        Span::styled(
            format!(" {} ", approval.request.title),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(detail_part, Style::default().fg(Color::Gray)),
        Span::raw("   "),
        Span::styled(
            "[a] Allow",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            "[x] Deny",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            "[!] Jump",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ]);

    let banner = Paragraph::new(line).block(block);
    frame.render_widget(banner, area);
}

fn render_footer(app: &App, frame: &mut Frame<'_>, area: Rect) {
    if app.input_mode == InputMode::Compose {
        let block = Block::default()
            .title(" Prompt (Enter send · Shift+Enter newline · Esc cancel) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let display = format!("{}▌", app.composer);
        let input = Paragraph::new(display)
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(input, area);
        return;
    }

    let status_line = if let Some(flash) = &app.status_flash {
        Line::styled(format!(" {flash}"), Style::default().fg(Color::Yellow))
    } else if let Some(active) = app.active_thread() {
        let tokens = if active.usage.total_tokens > 0 {
            format!("  ·  {} tok", active.usage.total_tokens)
        } else {
            String::new()
        };
        Line::styled(
            format!(" {}{tokens}", active.cwd.display()),
            Style::default().fg(Color::DarkGray),
        )
    } else {
        Line::styled(
            format!(" {}", app.cwd.display()),
            Style::default().fg(Color::DarkGray),
        )
    };

    let hints = Line::from(vec![
        Span::styled(" n", Style::default().fg(Color::Cyan)),
        Span::styled(" new  ", Style::default().fg(Color::DarkGray)),
        Span::styled("i", Style::default().fg(Color::Cyan)),
        Span::styled(" prompt  ", Style::default().fg(Color::DarkGray)),
        Span::styled("d", Style::default().fg(Color::Cyan)),
        Span::styled(" diff  ", Style::default().fg(Color::DarkGray)),
        Span::styled("m", Style::default().fg(Color::Cyan)),
        Span::styled(" model  ", Style::default().fg(Color::DarkGray)),
        Span::styled("R", Style::default().fg(Color::Cyan)),
        Span::styled(" review  ", Style::default().fg(Color::DarkGray)),
        Span::styled("H", Style::default().fg(Color::Cyan)),
        Span::styled(" handoff  ", Style::default().fg(Color::DarkGray)),
        Span::styled("c", Style::default().fg(Color::Cyan)),
        Span::styled(" commit  ", Style::default().fg(Color::DarkGray)),
        Span::styled("M", Style::default().fg(Color::Cyan)),
        Span::styled(" merge  ", Style::default().fg(Color::DarkGray)),
        Span::styled("o", Style::default().fg(Color::Cyan)),
        Span::styled(" shell  ", Style::default().fg(Color::DarkGray)),
        Span::styled("?", Style::default().fg(Color::Cyan)),
        Span::styled(" help  ", Style::default().fg(Color::DarkGray)),
        Span::styled("q", Style::default().fg(Color::Cyan)),
        Span::styled(" detach", Style::default().fg(Color::DarkGray)),
    ]);

    let footer = Paragraph::new(vec![status_line, hints]);
    frame.render_widget(footer, area);
}

fn render_new_thread_modal(app: &App, frame: &mut Frame<'_>, area: Rect) {
    let popup = centered_rect(64, 14, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(" New Agent Thread ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let available = app.available_harnesses();
    let mut harness_spans = vec![Span::styled(
        "  Harness:  ",
        Style::default().fg(Color::Gray),
    )];
    if available.is_empty() {
        harness_spans.push(Span::styled(
            "(none available — run 'neo doctor')",
            Style::default().fg(Color::Red),
        ));
    } else {
        for (idx, spec) in available.iter().enumerate() {
            let selected = idx == app.new_thread.harness_idx;
            let style = if selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            harness_spans.push(Span::styled(format!(" {} ", spec.id), style));
            harness_spans.push(Span::raw(" "));
        }
    }

    let wt_label = if app.new_thread.use_worktree {
        "[x] Isolated git worktree (neo/<id>)"
    } else {
        "[ ] Shared current directory (no worktree)"
    };
    let wt_style = if app.new_thread.focus == NewThreadFocus::Options {
        Style::default().fg(Color::White)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let prompt_label_style = if app.new_thread.focus == NewThreadFocus::Prompt {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    let prompt_display = if app.new_thread.focus == NewThreadFocus::Prompt {
        format!("{}▌", app.new_thread.prompt)
    } else if app.new_thread.prompt.is_empty() {
        "(optional — press Tab to type initial prompt)".to_string()
    } else {
        app.new_thread.prompt.clone()
    };

    let lines = vec![
        Line::raw(""),
        Line::from(harness_spans),
        Line::raw(""),
        Line::from(vec![
            Span::styled("  Worktree: ", Style::default().fg(Color::Gray)),
            Span::styled(wt_label, wt_style),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled("  Prompt:   ", prompt_label_style),
            Span::styled(
                prompt_display,
                if app.new_thread.prompt.is_empty()
                    && app.new_thread.focus != NewThreadFocus::Prompt
                {
                    Style::default().fg(Color::DarkGray)
                } else {
                    Style::default().fg(Color::White)
                },
            ),
        ]),
        Line::raw(""),
        Line::styled(
            "  [←/→ or j/k] harness  [w] worktree  [Tab] prompt  [Enter] create  [Esc] cancel",
            Style::default().fg(Color::DarkGray),
        ),
    ];

    let para = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false });
    frame.render_widget(para, popup);
}

fn render_model_picker(app: &App, frame: &mut Frame<'_>, area: Rect) {
    let models = app
        .active_thread()
        .map(|t| t.available_models.as_slice())
        .unwrap_or(&[]);
    let height = (models.len() as u16 + 6).clamp(8, 18);
    let popup = centered_rect(56, height, area);
    frame.render_widget(Clear, popup);

    let active_model = app.active_thread().and_then(|t| t.model.as_deref());
    let block = Block::default()
        .title(" Select Model (Enter apply · Esc cancel) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let items: Vec<ListItem<'_>> = models
        .iter()
        .enumerate()
        .map(|(idx, model)| {
            let selected = idx == app.model_picker_idx;
            let current_mark = if active_model == Some(model.id.as_str()) {
                " (active)"
            } else {
                ""
            };
            let prefix = if selected { "▸ " } else { "  " };
            let text = format!("{prefix}{} [{}]{current_mark}", model.name, model.id);
            let style = if selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            ListItem::new(text).style(style)
        })
        .collect();

    let list = List::new(items).block(block);
    frame.render_widget(list, popup);
}

fn render_cross_action_modal(app: &App, frame: &mut Frame<'_>, area: Rect, kind: CrossActionKind) {
    let available = app.available_harnesses();
    let height = (available.len() as u16 + 7).clamp(9, 16);
    let popup = centered_rect(60, height, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(format!(" {} ", kind.title()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta));

    let active_harness = app
        .active_thread()
        .map(|t| t.harness_id.as_str())
        .unwrap_or("");
    let mut lines = vec![
        Line::styled(
            format!(
                "  Choose target harness to {} the active worktree:",
                kind.verb()
            ),
            Style::default().fg(Color::Gray),
        ),
        Line::raw(""),
    ];

    for (idx, spec) in available.iter().enumerate() {
        let selected = idx == app.cross_action_idx;
        let same = if spec.id == active_harness {
            " (current)"
        } else {
            ""
        };
        let prefix = if selected { "▸ " } else { "  " };
        let style = if selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Magenta)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::styled(
            format!("  {prefix}{} — {}{same}", spec.id, spec.label),
            style,
        ));
    }

    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "  [j/k] select  [Enter] start  [Esc] cancel",
        Style::default().fg(Color::DarkGray),
    ));

    let para = Paragraph::new(lines).block(block);
    frame.render_widget(para, popup);
}

fn render_commit_modal(app: &App, frame: &mut Frame<'_>, area: Rect) {
    let popup = centered_rect(62, 8, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(" Commit Worktree Changes ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Green));

    let lines = vec![
        Line::styled(
            "  Commit message (stages all changes with git add -A):",
            Style::default().fg(Color::Gray),
        ),
        Line::raw(""),
        Line::styled(
            format!("  {}▌", app.commit_message),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
        Line::styled(
            "  [Enter] commit  [Esc] cancel",
            Style::default().fg(Color::DarkGray),
        ),
    ];

    let para = Paragraph::new(lines).block(block);
    frame.render_widget(para, popup);
}

fn render_help_overlay(frame: &mut Frame<'_>, area: Rect) {
    let popup = centered_rect(66, 22, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(" Neo Keybindings (Esc / ? to close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let entries = [
        ("j / k, ↓ / ↑", "Switch selected thread"),
        ("i / Enter", "Compose prompt (or new thread if empty)"),
        ("n", "Open New Thread modal (harness + worktree)"),
        ("d", "Toggle colored unified diff view"),
        ("[ / Tab", "Toggle collapsible thread sidebar"),
        (
            "a / x",
            "Approve / Deny pending permission (active or background)",
        ),
        ("!", "Jump directly to next thread needing approval"),
        ("m", "Open dynamic Model Picker"),
        ("R", "Cross-Review active worktree with another harness"),
        ("H", "Handoff active worktree + context to another harness"),
        ("c / M", "Commit worktree changes / Merge branch into base"),
        ("o", "Open $SHELL inside active thread worktree"),
        ("X", "Close active thread (keeps worktree)"),
        ("Esc / Ctrl+C", "Cancel active running turn"),
        (
            "u / f, PgUp/Dn",
            "Scroll transcript / diff pane (g top, G bottom)",
        ),
        ("q", "Detach TUI (daemon & agents stay running)"),
    ];

    let mut lines = vec![Line::raw("")];
    for (keys, desc) in entries {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {keys:<16}"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(desc, Style::default().fg(Color::White)),
        ]));
    }

    let para = Paragraph::new(lines).block(block);
    frame.render_widget(para, popup);
}

fn status_glyph(status: ThreadStatus, spinner: char) -> (char, Style) {
    match status {
        ThreadStatus::Running => (
            spinner,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        ThreadStatus::WaitingApproval => (
            '!',
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        ThreadStatus::Idle => ('✓', Style::default().fg(Color::Green)),
        ThreadStatus::Error => (
            '✗',
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
    }
}

fn append_diff_spans(spans: &mut Vec<Span<'_>>, stats: DiffStats) {
    if stats.is_empty() {
        return;
    }
    spans.push(Span::raw(" "));
    if stats.insertions > 0 {
        spans.push(Span::styled(
            format!("+{}", stats.insertions),
            Style::default().fg(Color::Green),
        ));
    }
    if stats.deletions > 0 {
        if stats.insertions > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(
            format!("-{}", stats.deletions),
            Style::default().fg(Color::Red),
        ));
    }
}

fn style_diff_line(line: &str) -> Line<'static> {
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
        Line::styled(
            line.to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else if line.starts_with("@@") {
        Line::styled(line.to_string(), Style::default().fg(Color::Cyan))
    } else if line.starts_with('+') {
        Line::styled(line.to_string(), Style::default().fg(Color::Green))
    } else if line.starts_with('-') {
        Line::styled(line.to_string(), Style::default().fg(Color::Red))
    } else {
        Line::raw(line.to_string())
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else if max_chars == 1 {
        "…".to_string()
    } else {
        let mut out: String = text.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let w = width.min(area.width.saturating_sub(2)).max(10);
    let h = height.min(area.height.saturating_sub(2)).max(6);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Utc;
    use neo_protocol::{
        DaemonMsg, HarnessProtocol, HarnessSpec, ModelInfo, PermissionOption, PermissionRequest,
        ThreadEvent, UsageStats,
    };
    use ratatui::backend::TestBackend;

    use super::*;

    fn populated_app() -> App {
        let mut app = App::new(PathBuf::from("/tmp/repo"), true, Some("agy".into()), None);
        let now = Utc::now();
        let mut t1 = ThreadSummary {
            id: "t1".into(),
            title: "Implement auth middleware".into(),
            harness_id: "agy".into(),
            harness_label: "Antigravity (ACP)".into(),
            model: Some("claude-sonnet".into()),
            available_models: vec![
                ModelInfo {
                    id: "claude-sonnet".into(),
                    name: "Claude Sonnet".into(),
                },
                ModelInfo {
                    id: "gemini-2.5-pro".into(),
                    name: "Gemini 2.5 Pro".into(),
                },
            ],
            repo_root: PathBuf::from("/tmp/repo"),
            cwd: PathBuf::from("/tmp/repo/.neo/wt/t1"),
            worktree_path: Some(PathBuf::from("/tmp/repo/.neo/wt/t1")),
            branch: Some("neo/t1".into()),
            base_branch: Some("main".into()),
            remote_session_id: Some("s1".into()),
            status: ThreadStatus::WaitingApproval,
            diff_stats: DiffStats {
                files_changed: 1,
                insertions: 14,
                deletions: 2,
            },
            usage: UsageStats {
                input_tokens: 100,
                output_tokens: 50,
                total_tokens: 150,
                context_window: Some(200_000),
            },
            pending_permissions: vec![PermissionRequest {
                id: "p1".into(),
                thread_id: "t1".into(),
                title: "Run cargo test".into(),
                kind: "execute".into(),
                detail: "cargo test --workspace".into(),
                options: vec![PermissionOption {
                    id: "allow".into(),
                    label: "Allow".into(),
                    allow: true,
                }],
            }],
            created_at: now,
            updated_at: now,
            last_error: None,
        };
        t1.diff_stats.insertions = 14;

        app.handle_daemon_msg(DaemonMsg::Welcome {
            version: "2.0.0".into(),
            harnesses: vec![
                HarnessSpec {
                    id: "agy".into(),
                    label: "Antigravity (ACP)".into(),
                    protocol: HarnessProtocol::Acp,
                    command: vec!["agy".into(), "acp".into()],
                    available: true,
                },
                HarnessSpec {
                    id: "codex".into(),
                    label: "Codex (app-server)".into(),
                    protocol: HarnessProtocol::CodexAppServer,
                    command: vec!["codex".into(), "app-server".into()],
                    available: true,
                },
            ],
            threads: vec![t1],
        });
        app.handle_daemon_msg(DaemonMsg::ThreadDetail {
            summary: app.threads[0].clone(),
            items: vec![
                TranscriptItem::User {
                    text: "Fix login timeout".into(),
                    timestamp: now,
                },
                TranscriptItem::Tool {
                    call_id: "c1".into(),
                    title: "Edit src/auth.rs".into(),
                    status: ToolCallStatus::Completed,
                    output: Some("updated 1 file".into()),
                    diff: Some("@@ -1,2 +1,2 @@\n-old\n+new\n".into()),
                    timestamp: now,
                },
                TranscriptItem::Assistant {
                    text: "Updated timeout handling.".into(),
                    thinking: "Checking token expiry...".into(),
                    timestamp: now,
                },
            ],
            diff: "diff --git a/src/auth.rs b/src/auth.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n".into(),
        });
        app.handle_daemon_msg(DaemonMsg::Event {
            thread_id: "t1".into(),
            event: ThreadEvent::TextDelta {
                text: "Running verification...".into(),
            },
        });
        app
    }

    fn draw_all_modes(width: u16, height: u16) {
        let mut app = populated_app();
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();

        let modes = [
            (InputMode::Normal, false),
            (InputMode::Normal, true),
            (InputMode::Compose, false),
            (InputMode::NewThreadModal, false),
            (InputMode::ModelPicker, false),
            (
                InputMode::CrossActionModal {
                    kind: CrossActionKind::Review,
                },
                false,
            ),
            (InputMode::CommitModal, false),
            (InputMode::HelpOverlay, false),
        ];

        for (mode, show_diff) in modes {
            app.input_mode = mode;
            app.show_diff = show_diff;
            terminal.draw(|frame| render(&mut app, frame)).unwrap();
        }
    }

    #[test]
    fn renders_cleanly_at_120x40_and_80x24() {
        draw_all_modes(120, 40);
        draw_all_modes(80, 24);
    }

    #[test]
    fn renders_approval_banner_and_header_badges() {
        let mut app = populated_app();
        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();

        let buf = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..40 {
            for x in 0..120 {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("neo"));
        assert!(text.contains("1 approval needed"));
        assert!(text.contains("Approval Required"));
        assert!(text.contains("Run cargo test"));
        assert!(text.contains("Edit src/auth.rs"));
    }
}
