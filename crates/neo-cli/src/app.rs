//! Pure, unit-testable state machine for the Neo interactive workspace TUI.

use std::collections::HashMap;
use std::path::PathBuf;

use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use neo_protocol::{
    ClientCmd, DaemonMsg, HarnessSpec, ModelInfo, PermissionRequest, ThreadEvent, ThreadId,
    ThreadStatus, ThreadSummary, ToolCallStatus, TranscriptItem,
};

const FLASH_TTL_TICKS: u16 = 25; // ~5 seconds at 200ms per tick

/// Kind of cross-agent action initiated from the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossActionKind {
    Review,
    Handoff,
}

impl CrossActionKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Review => "Cross-Agent Code Review",
            Self::Handoff => "Cross-Agent Worktree Handoff",
        }
    }

    pub fn verb(self) -> &'static str {
        match self {
            Self::Review => "Review",
            Self::Handoff => "Hand off",
        }
    }
}

/// Active keyboard input mode or modal overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Compose,
    NewThreadModal,
    ModelPicker,
    CrossActionModal { kind: CrossActionKind },
    CommitModal,
    HelpOverlay,
}

/// Focus section inside `NewThreadModal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewThreadFocus {
    Options,
    Prompt,
}

/// Form state for creating a new thread inside the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThreadForm {
    pub harness_idx: usize,
    pub use_worktree: bool,
    pub prompt: String,
    pub focus: NewThreadFocus,
}

impl Default for NewThreadForm {
    fn default() -> Self {
        Self {
            harness_idx: 0,
            use_worktree: true,
            prompt: String::new(),
            focus: NewThreadFocus::Options,
        }
    }
}

/// Side effects requested by the pure state machine for the TUI event loop to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    SendCmd(ClientCmd),
    OpenShell(PathBuf),
    Quit,
}

/// Snapshot of a pending approval request for the global approval banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalApprovalItem {
    pub thread_id: ThreadId,
    pub thread_title: String,
    pub harness_id: String,
    pub is_active_thread: bool,
    pub request: PermissionRequest,
}

/// Pure TUI workspace state machine.
#[derive(Debug, Clone)]
pub struct App {
    pub harnesses: Vec<HarnessSpec>,
    pub threads: Vec<ThreadSummary>,
    pub selected_idx: usize,
    pub transcripts: HashMap<ThreadId, Vec<TranscriptItem>>,
    pub diffs: HashMap<ThreadId, String>,
    pub streaming_text: HashMap<ThreadId, String>,
    pub streaming_thinking: HashMap<ThreadId, String>,
    pub show_sidebar: bool,
    pub show_diff: bool,
    pub scroll_offset: u16,
    pub auto_scroll: bool,
    pub last_max_scroll: u16,
    pub input_mode: InputMode,
    pub composer: String,
    pub status_flash: Option<String>,
    pub flash_ttl: u16,

    pub cwd: PathBuf,
    pub default_worktree: bool,
    pub default_harness: Option<String>,
    pub initial_thread_id: Option<ThreadId>,
    pub daemon_version: Option<String>,
    pub connected: bool,
    pub tick: u64,

    pub new_thread: NewThreadForm,
    pub model_picker_idx: usize,
    pub cross_action_idx: usize,
    pub commit_message: String,
}

impl App {
    pub fn new(
        cwd: PathBuf,
        default_worktree: bool,
        default_harness: Option<String>,
        initial_thread_id: Option<ThreadId>,
    ) -> Self {
        Self {
            harnesses: Vec::new(),
            threads: Vec::new(),
            selected_idx: 0,
            transcripts: HashMap::new(),
            diffs: HashMap::new(),
            streaming_text: HashMap::new(),
            streaming_thinking: HashMap::new(),
            show_sidebar: true,
            show_diff: false,
            scroll_offset: 0,
            auto_scroll: true,
            last_max_scroll: 0,
            input_mode: InputMode::Normal,
            composer: String::new(),
            status_flash: None,
            flash_ttl: 0,
            cwd,
            default_worktree,
            default_harness,
            initial_thread_id,
            daemon_version: None,
            connected: false,
            tick: 0,
            new_thread: NewThreadForm {
                use_worktree: default_worktree,
                ..NewThreadForm::default()
            },
            model_picker_idx: 0,
            cross_action_idx: 0,
            commit_message: String::new(),
        }
    }

    /// Advances periodic UI animations and expires transient flash notices.
    pub fn on_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        if self.flash_ttl > 0 {
            self.flash_ttl -= 1;
            if self.flash_ttl == 0 {
                self.status_flash = None;
            }
        }
    }

    /// Current spinner glyph for running threads.
    pub fn spinner_char(&self) -> char {
        const FRAMES: [char; 8] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧'];
        FRAMES[(self.tick as usize) % FRAMES.len()]
    }

    pub fn set_flash(&mut self, msg: impl Into<String>) {
        self.status_flash = Some(msg.into());
        self.flash_ttl = FLASH_TTL_TICKS;
    }

    /// Returns the currently selected thread summary, if any.
    pub fn active_thread(&self) -> Option<&ThreadSummary> {
        self.threads.get(self.selected_idx)
    }

    /// Returns all harnesses that are currently installed/available.
    pub fn available_harnesses(&self) -> Vec<&HarnessSpec> {
        self.harnesses.iter().filter(|h| h.available).collect()
    }

    /// Total count of pending permission requests across all managed threads.
    pub fn total_pending_approvals(&self) -> usize {
        self.threads
            .iter()
            .map(|t| t.pending_permissions.len())
            .sum()
    }

    /// Returns the highest-priority pending permission: active thread first,
    /// otherwise the first pending permission from any background thread.
    pub fn global_pending_approval(&self) -> Option<GlobalApprovalItem> {
        if let Some(active) = self.active_thread()
            && let Some(req) = active.pending_permissions.first()
        {
            return Some(GlobalApprovalItem {
                thread_id: active.id.clone(),
                thread_title: active.title.clone(),
                harness_id: active.harness_id.clone(),
                is_active_thread: true,
                request: req.clone(),
            });
        }
        for thread in &self.threads {
            if let Some(req) = thread.pending_permissions.first() {
                return Some(GlobalApprovalItem {
                    thread_id: thread.id.clone(),
                    thread_title: thread.title.clone(),
                    harness_id: thread.harness_id.clone(),
                    is_active_thread: false,
                    request: req.clone(),
                });
            }
        }
        None
    }

    /// Applies an incoming [`DaemonMsg`] and returns any follow-up actions.
    pub fn handle_daemon_msg(&mut self, msg: DaemonMsg) -> Vec<UiAction> {
        let mut actions = Vec::new();
        match msg {
            DaemonMsg::Welcome {
                version,
                harnesses,
                threads,
            } => {
                self.daemon_version = Some(version);
                self.harnesses = harnesses;
                self.threads = threads;
                self.connected = true;

                if let Some(wanted) = self.initial_thread_id.take()
                    && let Some(pos) = self.threads.iter().position(|t| t.id == wanted)
                {
                    self.selected_idx = pos;
                } else {
                    self.clamp_selection();
                }

                if let Some(active) = self.active_thread() {
                    actions.push(UiAction::SendCmd(ClientCmd::GetThread {
                        thread_id: active.id.clone(),
                    }));
                }
            }
            DaemonMsg::Pong => {}
            DaemonMsg::Threads { threads } => {
                let prev_id = self.active_thread().map(|t| t.id.clone());
                self.threads = threads;
                if let Some(id) = prev_id
                    && let Some(pos) = self.threads.iter().position(|t| t.id == id)
                {
                    self.selected_idx = pos;
                } else {
                    self.clamp_selection();
                }
            }
            DaemonMsg::ThreadDetail {
                summary,
                mut items,
                diff,
            } => {
                let tid = summary.id.clone();
                let is_running = summary.status == ThreadStatus::Running;
                self.upsert_thread_in_place(summary);

                // If the daemon snapshotted an in-flight assistant turn at the tail of `items`,
                // lift it back into the live streaming buffers so subsequent deltas append seamlessly.
                self.streaming_text.remove(&tid);
                self.streaming_thinking.remove(&tid);
                if is_running
                    && matches!(items.last(), Some(TranscriptItem::Assistant { .. }))
                    && let Some(TranscriptItem::Assistant { text, thinking, .. }) = items.pop()
                {
                    if !text.is_empty() {
                        self.streaming_text.insert(tid.clone(), text);
                    }
                    if !thinking.is_empty() {
                        self.streaming_thinking.insert(tid.clone(), thinking);
                    }
                }

                self.transcripts.insert(tid.clone(), items);
                self.diffs.insert(tid, diff);
            }
            DaemonMsg::Diff {
                thread_id,
                stats,
                unified,
            } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.diff_stats = stats;
                }
                self.diffs.insert(thread_id, unified);
            }
            DaemonMsg::ThreadCreated { summary } => {
                let tid = summary.id.clone();
                let title = summary.title.clone();
                let harness = summary.harness_id.clone();
                if let Some(pos) = self.threads.iter().position(|t| t.id == tid) {
                    self.threads[pos] = summary;
                    self.selected_idx = pos;
                } else {
                    self.threads.insert(0, summary);
                    self.selected_idx = 0;
                }
                self.show_diff = false;
                self.scroll_offset = 0;
                self.auto_scroll = true;
                self.set_flash(format!("Created [{harness}] {title}"));
                actions.push(UiAction::SendCmd(ClientCmd::GetThread { thread_id: tid }));
            }
            DaemonMsg::ThreadUpdated { summary } => {
                self.upsert_thread_in_place(summary);
            }
            DaemonMsg::ThreadRemoved { thread_id } => {
                let was_active = self.active_thread().is_some_and(|t| t.id == thread_id);
                let prev_id = self.active_thread().map(|t| t.id.clone());

                self.threads.retain(|t| t.id != thread_id);
                self.transcripts.remove(&thread_id);
                self.diffs.remove(&thread_id);
                self.streaming_text.remove(&thread_id);
                self.streaming_thinking.remove(&thread_id);

                if !was_active
                    && let Some(id) = prev_id
                    && let Some(pos) = self.threads.iter().position(|t| t.id == id)
                {
                    self.selected_idx = pos;
                } else {
                    self.clamp_selection();
                }

                if let Some(active) = self.active_thread()
                    && !self.transcripts.contains_key(&active.id)
                {
                    actions.push(UiAction::SendCmd(ClientCmd::GetThread {
                        thread_id: active.id.clone(),
                    }));
                }
                self.set_flash(format!("Closed thread {thread_id}"));
            }
            DaemonMsg::Event { thread_id, event } => {
                self.apply_thread_event(thread_id, event, &mut actions);
            }
            DaemonMsg::ActionResult { ok, message } => {
                if ok {
                    self.set_flash(message);
                    if self.show_diff
                        && let Some(active) = self.active_thread()
                    {
                        actions.push(UiAction::SendCmd(ClientCmd::GetDiff {
                            thread_id: active.id.clone(),
                        }));
                    }
                } else {
                    self.set_flash(format!("Failed: {message}"));
                }
            }
            DaemonMsg::Error { message } => {
                self.set_flash(format!("Error: {message}"));
            }
        }
        actions
    }

    fn apply_thread_event(
        &mut self,
        thread_id: ThreadId,
        event: ThreadEvent,
        actions: &mut Vec<UiAction>,
    ) {
        let now = Utc::now();
        match event {
            ThreadEvent::TurnStarted => {
                self.streaming_text.remove(&thread_id);
                self.streaming_thinking.remove(&thread_id);
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.status = ThreadStatus::Running;
                    t.last_error = None;
                    t.updated_at = now;
                }
            }
            ThreadEvent::TextDelta { text } => {
                self.streaming_text
                    .entry(thread_id)
                    .or_default()
                    .push_str(&text);
            }
            ThreadEvent::ThinkingDelta { text } => {
                self.streaming_thinking
                    .entry(thread_id)
                    .or_default()
                    .push_str(&text);
            }
            ThreadEvent::ToolStart { call_id, title } => {
                self.flush_streaming_assistant(&thread_id);
                self.transcripts
                    .entry(thread_id)
                    .or_default()
                    .push(TranscriptItem::Tool {
                        call_id,
                        title,
                        status: ToolCallStatus::Running,
                        output: None,
                        diff: None,
                        timestamp: now,
                    });
            }
            ThreadEvent::ToolUpdate {
                call_id,
                title,
                status,
                output,
                diff,
            } => {
                let items = self.transcripts.entry(thread_id.clone()).or_default();
                let existing = items.iter_mut().rev().find(|item| {
                    matches!(item, TranscriptItem::Tool { call_id: id, .. } if id == &call_id)
                });
                if let Some(TranscriptItem::Tool {
                    title: item_title,
                    status: item_status,
                    output: item_output,
                    diff: item_diff,
                    ..
                }) = existing
                {
                    if let Some(new_title) = title {
                        *item_title = new_title;
                    }
                    *item_status = status;
                    if let Some(new_out) = output {
                        if status == ToolCallStatus::Running {
                            match item_output {
                                Some(buf) => buf.push_str(&new_out),
                                None => *item_output = Some(new_out),
                            }
                        } else if !new_out.is_empty() {
                            *item_output = Some(new_out);
                        }
                    }
                    if let Some(new_diff) = diff {
                        *item_diff = Some(new_diff);
                    }
                } else {
                    self.flush_streaming_assistant(&thread_id);
                    self.transcripts
                        .entry(thread_id)
                        .or_default()
                        .push(TranscriptItem::Tool {
                            call_id: call_id.clone(),
                            title: title.unwrap_or(call_id),
                            status,
                            output,
                            diff,
                            timestamp: now,
                        });
                }
            }
            ThreadEvent::PermissionRequested { request } => {
                let is_active = self.active_thread().is_some_and(|t| t.id == thread_id);
                let title = request.title.clone();
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    if !t.pending_permissions.iter().any(|p| p.id == request.id) {
                        t.pending_permissions.push(request);
                    }
                    t.status = ThreadStatus::WaitingApproval;
                    t.updated_at = now;
                }
                if !is_active {
                    self.set_flash(format!(
                        "Approval needed in background thread: {title} ([a] allow / [!] jump)"
                    ));
                }
            }
            ThreadEvent::PermissionResolved { permission_id, .. } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.pending_permissions.retain(|p| p.id != permission_id);
                    if t.pending_permissions.is_empty() && t.status == ThreadStatus::WaitingApproval
                    {
                        t.status = ThreadStatus::Running;
                    }
                    t.updated_at = now;
                }
            }
            ThreadEvent::TitleUpdated { title } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.title = title;
                    t.updated_at = now;
                }
            }
            ThreadEvent::UsageUpdated { usage } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.usage = usage;
                }
            }
            ThreadEvent::ModelsUpdated { active, models } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    if active.is_some() {
                        t.model = active;
                    }
                    if !models.is_empty() {
                        t.available_models = models;
                    }
                }
            }
            ThreadEvent::DiffUpdated { stats } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.diff_stats = stats;
                }
                if self.show_diff && self.active_thread().is_some_and(|t| t.id == thread_id) {
                    actions.push(UiAction::SendCmd(ClientCmd::GetDiff { thread_id }));
                }
            }
            ThreadEvent::StatusChanged { status } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.status = status;
                    t.updated_at = now;
                }
            }
            ThreadEvent::TurnDone { .. } => {
                self.flush_streaming_assistant(&thread_id);
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.status = ThreadStatus::Idle;
                    t.updated_at = now;
                }
            }
            ThreadEvent::Error { message } => {
                self.flush_streaming_assistant(&thread_id);
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.status = ThreadStatus::Error;
                    t.last_error = Some(message.clone());
                    t.updated_at = now;
                }
                self.transcripts
                    .entry(thread_id)
                    .or_default()
                    .push(TranscriptItem::System {
                        text: format!("Error: {message}"),
                        timestamp: now,
                    });
                self.set_flash(format!("Error: {message}"));
            }
        }
    }

    fn flush_streaming_assistant(&mut self, thread_id: &str) {
        let text = self.streaming_text.remove(thread_id).unwrap_or_default();
        let thinking = self
            .streaming_thinking
            .remove(thread_id)
            .unwrap_or_default();
        if text.is_empty() && thinking.is_empty() {
            return;
        }
        self.transcripts
            .entry(thread_id.to_string())
            .or_default()
            .push(TranscriptItem::Assistant {
                text,
                thinking,
                timestamp: Utc::now(),
            });
    }

    fn upsert_thread_in_place(&mut self, summary: ThreadSummary) {
        if let Some(existing) = self.threads.iter_mut().find(|t| t.id == summary.id) {
            *existing = summary;
        } else {
            self.threads.push(summary);
            self.clamp_selection();
        }
    }

    fn clamp_selection(&mut self) {
        if self.threads.is_empty() {
            self.selected_idx = 0;
        } else if self.selected_idx >= self.threads.len() {
            self.selected_idx = self.threads.len() - 1;
        }
    }

    /// Processes one terminal [`KeyEvent`] and returns any resulting [`UiAction`]s.
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<UiAction> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }

        match self.input_mode {
            InputMode::Normal => self.handle_key_normal(key),
            InputMode::Compose => self.handle_key_compose(key),
            InputMode::NewThreadModal => self.handle_key_new_thread_modal(key),
            InputMode::ModelPicker => self.handle_key_model_picker(key),
            InputMode::CrossActionModal { kind } => self.handle_key_cross_action(key, kind),
            InputMode::CommitModal => self.handle_key_commit_modal(key),
            InputMode::HelpOverlay => self.handle_key_help_overlay(key),
        }
    }

    fn handle_key_normal(&mut self, key: KeyEvent) -> Vec<UiAction> {
        let mut actions = Vec::new();

        // Ctrl+C cancels active turn if running.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.cancel_active_turn(&mut actions);
            return actions;
        }

        match key.code {
            KeyCode::Char('q') => {
                actions.push(UiAction::Quit);
            }
            KeyCode::Char('?') => {
                self.input_mode = InputMode::HelpOverlay;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.select_delta(1, &mut actions);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.select_delta(-1, &mut actions);
            }
            KeyCode::Char('i') | KeyCode::Enter => {
                if self.threads.is_empty() {
                    self.open_new_thread_modal();
                } else {
                    self.input_mode = InputMode::Compose;
                }
            }
            KeyCode::Char('n') => {
                self.open_new_thread_modal();
            }
            KeyCode::Char('d') => {
                self.show_diff = !self.show_diff;
                self.scroll_offset = 0;
                self.auto_scroll = !self.show_diff;
                if self.show_diff
                    && let Some(active) = self.active_thread()
                {
                    actions.push(UiAction::SendCmd(ClientCmd::GetDiff {
                        thread_id: active.id.clone(),
                    }));
                }
            }
            KeyCode::Char('[') | KeyCode::Tab => {
                self.show_sidebar = !self.show_sidebar;
            }
            KeyCode::Char('a') => {
                self.resolve_global_approval(true, &mut actions);
            }
            KeyCode::Char('x') => {
                self.resolve_global_approval(false, &mut actions);
            }
            KeyCode::Char('!') => {
                self.jump_to_next_approval(&mut actions);
            }
            KeyCode::Char('m') => {
                self.open_model_picker();
            }
            KeyCode::Char('R') => {
                self.open_cross_action_modal(CrossActionKind::Review);
            }
            KeyCode::Char('H') => {
                self.open_cross_action_modal(CrossActionKind::Handoff);
            }
            KeyCode::Char('c') => {
                if self.active_thread().is_some() {
                    self.commit_message.clear();
                    self.input_mode = InputMode::CommitModal;
                } else {
                    self.set_flash("No active thread to commit");
                }
            }
            KeyCode::Char('M') => {
                if let Some(active) = self.active_thread() {
                    let thread_id = active.id.clone();
                    self.set_flash("Merging worktree branch into base...");
                    actions.push(UiAction::SendCmd(ClientCmd::WorktreeMerge { thread_id }));
                } else {
                    self.set_flash("No active thread to merge");
                }
            }
            KeyCode::Char('o') => {
                let target_cwd = self
                    .active_thread()
                    .map(|t| t.cwd.clone())
                    .unwrap_or_else(|| self.cwd.clone());
                actions.push(UiAction::OpenShell(target_cwd));
            }
            KeyCode::Char('X') => {
                if let Some(active) = self.active_thread() {
                    actions.push(UiAction::SendCmd(ClientCmd::CloseThread {
                        thread_id: active.id.clone(),
                        remove_worktree: false,
                    }));
                }
            }
            KeyCode::Esc => {
                self.cancel_active_turn(&mut actions);
            }
            KeyCode::PageUp | KeyCode::Char('u') => {
                if self.auto_scroll {
                    self.scroll_offset = self.last_max_scroll;
                    self.auto_scroll = false;
                }
                self.scroll_offset = self.scroll_offset.saturating_sub(10);
            }
            KeyCode::PageDown | KeyCode::Char('f') => {
                self.scroll_offset = self.scroll_offset.saturating_add(10);
                if self.scroll_offset >= self.last_max_scroll {
                    self.scroll_offset = self.last_max_scroll;
                    self.auto_scroll = true;
                }
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.auto_scroll = false;
                self.scroll_offset = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.auto_scroll = true;
                self.scroll_offset = self.last_max_scroll;
            }
            _ => {}
        }

        actions
    }

    fn handle_key_compose(&mut self, key: KeyEvent) -> Vec<UiAction> {
        let mut actions = Vec::new();
        match key.code {
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.composer.clear();
            }
            KeyCode::Enter
                if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.composer.push('\n');
            }
            KeyCode::Enter => {
                let prompt = self.composer.trim().to_string();
                self.composer.clear();
                self.input_mode = InputMode::Normal;
                if prompt.is_empty() {
                    return actions;
                }
                if let Some(active) = self.active_thread() {
                    let thread_id = active.id.clone();
                    self.transcripts.entry(thread_id.clone()).or_default().push(
                        TranscriptItem::User {
                            text: prompt.clone(),
                            timestamp: Utc::now(),
                        },
                    );
                    self.show_diff = false;
                    self.auto_scroll = true;
                    actions.push(UiAction::SendCmd(ClientCmd::SendPrompt {
                        thread_id,
                        prompt,
                    }));
                } else if let Some(harness_id) = self.pick_default_available_harness_id() {
                    actions.push(UiAction::SendCmd(ClientCmd::CreateThread {
                        harness_id,
                        cwd: self.cwd.clone(),
                        use_worktree: self.default_worktree,
                        title: None,
                        model: None,
                        initial_prompt: Some(prompt),
                    }));
                } else {
                    self.set_flash("No available agent harness found. Run 'neo doctor'.");
                }
            }
            KeyCode::Backspace => {
                self.composer.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.composer.push(c);
            }
            _ => {}
        }
        actions
    }

    fn handle_key_new_thread_modal(&mut self, key: KeyEvent) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let avail_len = self.available_harnesses().len();

        match key.code {
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
                return actions;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.new_thread.focus = match self.new_thread.focus {
                    NewThreadFocus::Options => NewThreadFocus::Prompt,
                    NewThreadFocus::Prompt => NewThreadFocus::Options,
                };
                return actions;
            }
            KeyCode::Enter => {
                let available = self.available_harnesses();
                let Some(spec) = available
                    .get(self.new_thread.harness_idx)
                    .or_else(|| available.first())
                else {
                    self.set_flash("No available harnesses installed. Run 'neo doctor'.");
                    self.input_mode = InputMode::Normal;
                    return actions;
                };
                let harness_id = spec.id.clone();
                let prompt = self.new_thread.prompt.trim().to_string();
                let initial_prompt = if prompt.is_empty() {
                    None
                } else {
                    Some(prompt)
                };
                let use_worktree = self.new_thread.use_worktree;
                self.input_mode = InputMode::Normal;
                actions.push(UiAction::SendCmd(ClientCmd::CreateThread {
                    harness_id,
                    cwd: self.cwd.clone(),
                    use_worktree,
                    title: None,
                    model: None,
                    initial_prompt,
                }));
                return actions;
            }
            _ => {}
        }

        match self.new_thread.focus {
            NewThreadFocus::Options => match key.code {
                KeyCode::Left | KeyCode::Up | KeyCode::Char('k') => {
                    if avail_len > 0 {
                        self.new_thread.harness_idx = if self.new_thread.harness_idx == 0 {
                            avail_len - 1
                        } else {
                            self.new_thread.harness_idx - 1
                        };
                    }
                }
                KeyCode::Right | KeyCode::Down | KeyCode::Char('j') => {
                    if avail_len > 0 {
                        self.new_thread.harness_idx = (self.new_thread.harness_idx + 1) % avail_len;
                    }
                }
                KeyCode::Char('w') | KeyCode::Char(' ') => {
                    self.new_thread.use_worktree = !self.new_thread.use_worktree;
                }
                KeyCode::Char('i') => {
                    self.new_thread.focus = NewThreadFocus::Prompt;
                }
                _ => {}
            },
            NewThreadFocus::Prompt => match key.code {
                KeyCode::Backspace => {
                    self.new_thread.prompt.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.new_thread.prompt.push(c);
                }
                _ => {}
            },
        }
        actions
    }

    fn handle_key_model_picker(&mut self, key: KeyEvent) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let models: Vec<ModelInfo> = self
            .active_thread()
            .map(|t| t.available_models.clone())
            .unwrap_or_default();

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !models.is_empty() {
                    self.model_picker_idx = (self.model_picker_idx + 1) % models.len();
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if !models.is_empty() {
                    self.model_picker_idx = if self.model_picker_idx == 0 {
                        models.len() - 1
                    } else {
                        self.model_picker_idx - 1
                    };
                }
            }
            KeyCode::Enter => {
                if let (Some(active), Some(model)) =
                    (self.active_thread(), models.get(self.model_picker_idx))
                {
                    let thread_id = active.id.clone();
                    let model_id = model.id.clone();
                    let label = model.name.clone();
                    self.set_flash(format!("Switching model to {label}..."));
                    actions.push(UiAction::SendCmd(ClientCmd::SetModel {
                        thread_id,
                        model_id,
                    }));
                }
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
        actions
    }

    fn handle_key_cross_action(&mut self, key: KeyEvent, kind: CrossActionKind) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let available: Vec<String> = self
            .available_harnesses()
            .into_iter()
            .map(|h| h.id.clone())
            .collect();

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Right => {
                if !available.is_empty() {
                    self.cross_action_idx = (self.cross_action_idx + 1) % available.len();
                }
            }
            KeyCode::Char('k') | KeyCode::Up | KeyCode::Left => {
                if !available.is_empty() {
                    self.cross_action_idx = if self.cross_action_idx == 0 {
                        available.len() - 1
                    } else {
                        self.cross_action_idx - 1
                    };
                }
            }
            KeyCode::Enter => {
                if let (Some(active), Some(target_id)) = (
                    self.active_thread(),
                    available
                        .get(self.cross_action_idx)
                        .or_else(|| available.first()),
                ) {
                    let source_thread_id = active.id.clone();
                    let target = target_id.clone();
                    match kind {
                        CrossActionKind::Review => {
                            self.set_flash(format!("Starting cross-review with {target}..."));
                            actions.push(UiAction::SendCmd(ClientCmd::CrossReview {
                                source_thread_id,
                                reviewer_harness_id: target,
                            }));
                        }
                        CrossActionKind::Handoff => {
                            self.set_flash(format!("Handing off worktree to {target}..."));
                            actions.push(UiAction::SendCmd(ClientCmd::Handoff {
                                source_thread_id,
                                target_harness_id: target,
                            }));
                        }
                    }
                }
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
        actions
    }

    fn handle_key_commit_modal(&mut self, key: KeyEvent) -> Vec<UiAction> {
        let mut actions = Vec::new();
        match key.code {
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Backspace => {
                self.commit_message.pop();
            }
            KeyCode::Enter => {
                let message = self.commit_message.trim().to_string();
                self.input_mode = InputMode::Normal;
                if message.is_empty() {
                    self.set_flash("Commit cancelled (empty message)");
                    return actions;
                }
                if let Some(active) = self.active_thread() {
                    let thread_id = active.id.clone();
                    self.set_flash("Committing worktree changes...");
                    actions.push(UiAction::SendCmd(ClientCmd::WorktreeCommit {
                        thread_id,
                        message,
                    }));
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.commit_message.push(c);
            }
            _ => {}
        }
        actions
    }

    fn handle_key_help_overlay(&mut self, key: KeyEvent) -> Vec<UiAction> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter => {
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
        Vec::new()
    }

    fn select_delta(&mut self, delta: isize, actions: &mut Vec<UiAction>) {
        if self.threads.is_empty() {
            return;
        }
        let max_idx = self.threads.len().saturating_sub(1);
        let next = if delta < 0 {
            self.selected_idx.saturating_sub(delta.unsigned_abs())
        } else {
            (self.selected_idx + delta as usize).min(max_idx)
        };
        if next != self.selected_idx {
            self.selected_idx = next;
            self.scroll_offset = 0;
            self.auto_scroll = !self.show_diff;
            if let Some(active) = self.active_thread() {
                let tid = active.id.clone();
                actions.push(UiAction::SendCmd(ClientCmd::GetThread {
                    thread_id: tid.clone(),
                }));
                if self.show_diff {
                    actions.push(UiAction::SendCmd(ClientCmd::GetDiff { thread_id: tid }));
                }
            }
        }
    }

    fn open_new_thread_modal(&mut self) {
        let available = self.available_harnesses();
        let default_idx = self
            .default_harness
            .as_deref()
            .and_then(|def| available.iter().position(|h| h.id == def))
            .unwrap_or(0);
        self.new_thread = NewThreadForm {
            harness_idx: default_idx,
            use_worktree: self.default_worktree,
            prompt: String::new(),
            focus: NewThreadFocus::Options,
        };
        self.input_mode = InputMode::NewThreadModal;
    }

    fn open_model_picker(&mut self) {
        let Some(active) = self.active_thread() else {
            self.set_flash("No active thread");
            return;
        };
        if active.available_models.is_empty() {
            self.set_flash("No selectable models advertised by this harness");
            return;
        }
        self.model_picker_idx = active
            .model
            .as_deref()
            .and_then(|cur| active.available_models.iter().position(|m| m.id == cur))
            .unwrap_or(0);
        self.input_mode = InputMode::ModelPicker;
    }

    fn open_cross_action_modal(&mut self, kind: CrossActionKind) {
        let Some(active) = self.active_thread() else {
            self.set_flash("No active thread");
            return;
        };
        let available = self.available_harnesses();
        if available.is_empty() {
            self.set_flash("No available harnesses installed");
            return;
        }
        let current_harness = active.harness_id.as_str();
        self.cross_action_idx = available
            .iter()
            .position(|h| h.id != current_harness)
            .unwrap_or(0);
        self.input_mode = InputMode::CrossActionModal { kind };
    }

    fn resolve_global_approval(&mut self, allow: bool, actions: &mut Vec<UiAction>) {
        let Some(item) = self.global_pending_approval() else {
            self.set_flash("No pending permission requests");
            return;
        };
        let option_id = item
            .request
            .options
            .iter()
            .find(|o| o.allow == allow)
            .map(|o| o.id.clone());
        let verb = if allow { "Approved" } else { "Denied" };
        self.set_flash(format!("{verb}: {}", item.request.title));
        actions.push(UiAction::SendCmd(ClientCmd::ResolvePermission {
            thread_id: item.thread_id,
            permission_id: item.request.id,
            allow,
            option_id,
        }));
    }

    fn jump_to_next_approval(&mut self, actions: &mut Vec<UiAction>) {
        if self.threads.is_empty() {
            return;
        }
        let len = self.threads.len();
        for offset in 1..=len {
            let idx = (self.selected_idx + offset) % len;
            if !self.threads[idx].pending_permissions.is_empty() {
                self.selected_idx = idx;
                self.show_diff = false;
                self.scroll_offset = 0;
                self.auto_scroll = true;
                let tid = self.threads[idx].id.clone();
                actions.push(UiAction::SendCmd(ClientCmd::GetThread { thread_id: tid }));
                return;
            }
        }
        self.set_flash("No threads waiting for approval");
    }

    fn cancel_active_turn(&mut self, actions: &mut Vec<UiAction>) {
        let Some(active) = self.active_thread() else {
            return;
        };
        if matches!(
            active.status,
            ThreadStatus::Running | ThreadStatus::WaitingApproval
        ) {
            let tid = active.id.clone();
            self.set_flash("Cancelling active turn...");
            actions.push(UiAction::SendCmd(ClientCmd::CancelTurn { thread_id: tid }));
        }
    }

    fn pick_default_available_harness_id(&self) -> Option<String> {
        let available = self.available_harnesses();
        if let Some(def) = self.default_harness.as_deref()
            && let Some(spec) = available.iter().find(|h| h.id == def)
        {
            return Some(spec.id.clone());
        }
        available.first().map(|h| h.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_protocol::{DiffStats, HarnessProtocol, PermissionOption, UsageStats};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn sample_harnesses() -> Vec<HarnessSpec> {
        vec![
            HarnessSpec {
                id: "agy".to_string(),
                label: "Antigravity (ACP)".to_string(),
                protocol: HarnessProtocol::Acp,
                command: vec!["agy".to_string(), "acp".to_string()],
                available: true,
            },
            HarnessSpec {
                id: "codex".to_string(),
                label: "Codex (app-server)".to_string(),
                protocol: HarnessProtocol::CodexAppServer,
                command: vec!["codex".to_string(), "app-server".to_string()],
                available: true,
            },
            HarnessSpec {
                id: "offline".to_string(),
                label: "Offline".to_string(),
                protocol: HarnessProtocol::Acp,
                command: vec!["nope".to_string()],
                available: false,
            },
        ]
    }

    fn sample_thread(id: &str, harness_id: &str, title: &str) -> ThreadSummary {
        let now = Utc::now();
        ThreadSummary {
            id: id.to_string(),
            title: title.to_string(),
            harness_id: harness_id.to_string(),
            harness_label: harness_id.to_string(),
            model: Some("claude-sonnet".to_string()),
            available_models: vec![
                ModelInfo {
                    id: "claude-sonnet".to_string(),
                    name: "Claude Sonnet".to_string(),
                },
                ModelInfo {
                    id: "gemini-2.5-pro".to_string(),
                    name: "Gemini 2.5 Pro".to_string(),
                },
            ],
            repo_root: PathBuf::from("/tmp/repo"),
            cwd: PathBuf::from("/tmp/repo/wt"),
            worktree_path: Some(PathBuf::from("/tmp/repo/wt")),
            branch: Some(format!("neo/{id}")),
            base_branch: Some("main".to_string()),
            remote_session_id: Some("sess-1".to_string()),
            status: ThreadStatus::Idle,
            diff_stats: DiffStats {
                files_changed: 2,
                insertions: 12,
                deletions: 3,
            },
            usage: UsageStats::default(),
            pending_permissions: Vec::new(),
            created_at: now,
            updated_at: now,
            last_error: None,
        }
    }

    #[test]
    fn welcome_selects_first_thread_and_fetches_detail() {
        let mut app = App::new(PathBuf::from("/tmp/repo"), true, None, None);
        let actions = app.handle_daemon_msg(DaemonMsg::Welcome {
            version: "2.0.0".to_string(),
            harnesses: sample_harnesses(),
            threads: vec![
                sample_thread("t1", "agy", "Fix auth"),
                sample_thread("t2", "codex", "Add tests"),
            ],
        });
        assert!(app.connected);
        assert_eq!(app.selected_idx, 0);
        assert_eq!(
            actions,
            vec![UiAction::SendCmd(ClientCmd::GetThread {
                thread_id: "t1".to_string(),
            })]
        );
    }

    #[test]
    fn new_thread_modal_creates_thread_with_selected_harness_and_worktree() {
        let mut app = App::new(PathBuf::from("/tmp/repo"), true, Some("agy".into()), None);
        app.handle_daemon_msg(DaemonMsg::Welcome {
            version: "2.0.0".to_string(),
            harnesses: sample_harnesses(),
            threads: vec![],
        });

        // Open modal via 'n', pick next harness ('codex'), toggle worktree off ('w'),
        // Tab into prompt, type prompt, press Enter.
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.input_mode, InputMode::NewThreadModal);

        app.handle_key(key(KeyCode::Right));
        app.handle_key(key(KeyCode::Char('w')));
        app.handle_key(key(KeyCode::Tab));
        for ch in "audit auth".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        let actions = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(
            actions,
            vec![UiAction::SendCmd(ClientCmd::CreateThread {
                harness_id: "codex".to_string(),
                cwd: PathBuf::from("/tmp/repo"),
                use_worktree: false,
                title: None,
                model: None,
                initial_prompt: Some("audit auth".to_string()),
            })]
        );
    }

    #[test]
    fn streaming_deltas_tools_and_turn_done_fold_into_transcript() {
        let mut app = App::new(PathBuf::from("/tmp/repo"), true, None, None);
        app.handle_daemon_msg(DaemonMsg::Welcome {
            version: "2.0.0".to_string(),
            harnesses: sample_harnesses(),
            threads: vec![sample_thread("t1", "agy", "Stream test")],
        });

        app.handle_daemon_msg(DaemonMsg::Event {
            thread_id: "t1".into(),
            event: ThreadEvent::TurnStarted,
        });
        app.handle_daemon_msg(DaemonMsg::Event {
            thread_id: "t1".into(),
            event: ThreadEvent::ThinkingDelta {
                text: "Checking...".into(),
            },
        });
        app.handle_daemon_msg(DaemonMsg::Event {
            thread_id: "t1".into(),
            event: ThreadEvent::TextDelta {
                text: "Part 1 ".into(),
            },
        });
        assert_eq!(
            app.streaming_text.get("t1").map(String::as_str),
            Some("Part 1 ")
        );
        assert_eq!(
            app.streaming_thinking.get("t1").map(String::as_str),
            Some("Checking...")
        );

        // ToolStart flushes pre-tool assistant text and appends a running Tool item.
        app.handle_daemon_msg(DaemonMsg::Event {
            thread_id: "t1".into(),
            event: ThreadEvent::ToolStart {
                call_id: "c1".into(),
                title: "cargo test".into(),
            },
        });
        app.handle_daemon_msg(DaemonMsg::Event {
            thread_id: "t1".into(),
            event: ThreadEvent::ToolUpdate {
                call_id: "c1".into(),
                title: None,
                status: ToolCallStatus::Completed,
                output: Some("ok".into()),
                diff: Some("+line".into()),
            },
        });
        app.handle_daemon_msg(DaemonMsg::Event {
            thread_id: "t1".into(),
            event: ThreadEvent::TextDelta {
                text: "All tests pass.".into(),
            },
        });
        app.handle_daemon_msg(DaemonMsg::Event {
            thread_id: "t1".into(),
            event: ThreadEvent::TurnDone {
                stop_reason: "end_turn".into(),
            },
        });

        assert!(!app.streaming_text.contains_key("t1"));
        let items = app.transcripts.get("t1").unwrap();
        assert_eq!(items.len(), 3);
        assert!(matches!(
            &items[0],
            TranscriptItem::Assistant { text, thinking, .. }
                if text == "Part 1 " && thinking == "Checking..."
        ));
        assert!(matches!(
            &items[1],
            TranscriptItem::Tool { call_id, status: ToolCallStatus::Completed, output: Some(o), diff: Some(d), .. }
                if call_id == "c1" && o == "ok" && d == "+line"
        ));
        assert!(matches!(
            &items[2],
            TranscriptItem::Assistant { text, .. } if text == "All tests pass."
        ));
        assert_eq!(app.active_thread().unwrap().status, ThreadStatus::Idle);
    }

    #[test]
    fn global_approval_inbox_resolves_background_thread_and_jumps() {
        let mut app = App::new(PathBuf::from("/tmp/repo"), true, None, None);
        let t1 = sample_thread("t1", "agy", "Active thread");
        let mut t2 = sample_thread("t2", "codex", "Background thread");
        t2.status = ThreadStatus::WaitingApproval;
        t2.pending_permissions.push(PermissionRequest {
            id: "perm-9".into(),
            thread_id: "t2".into(),
            title: "Run cargo test".into(),
            kind: "execute".into(),
            detail: "cargo test".into(),
            options: vec![
                PermissionOption {
                    id: "opt-allow".into(),
                    label: "Allow".into(),
                    allow: true,
                },
                PermissionOption {
                    id: "opt-deny".into(),
                    label: "Deny".into(),
                    allow: false,
                },
            ],
        });

        app.handle_daemon_msg(DaemonMsg::Welcome {
            version: "2.0.0".into(),
            harnesses: sample_harnesses(),
            threads: vec![t1, t2],
        });

        // Active thread is t1, but pressing 'a' approves t2's pending permission!
        let approve_actions = app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(
            approve_actions,
            vec![UiAction::SendCmd(ClientCmd::ResolvePermission {
                thread_id: "t2".into(),
                permission_id: "perm-9".into(),
                allow: true,
                option_id: Some("opt-allow".into()),
            })]
        );

        // Pressing 'x' denies with the deny option.
        let deny_actions = app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(
            deny_actions,
            vec![UiAction::SendCmd(ClientCmd::ResolvePermission {
                thread_id: "t2".into(),
                permission_id: "perm-9".into(),
                allow: false,
                option_id: Some("opt-deny".into()),
            })]
        );

        // Pressing '!' jumps straight to t2 and fetches its transcript.
        let jump_actions = app.handle_key(key(KeyCode::Char('!')));
        assert_eq!(app.selected_idx, 1);
        assert_eq!(
            jump_actions,
            vec![UiAction::SendCmd(ClientCmd::GetThread {
                thread_id: "t2".into(),
            })]
        );
    }

    #[test]
    fn diff_toggle_model_picker_and_cross_actions_dispatch_commands() {
        let mut app = App::new(PathBuf::from("/tmp/repo"), true, None, None);
        app.handle_daemon_msg(DaemonMsg::Welcome {
            version: "2.0.0".into(),
            harnesses: sample_harnesses(),
            threads: vec![sample_thread("t1", "agy", "Feature work")],
        });

        // Toggle diff ('d') requests GetDiff.
        let diff_actions = app.handle_key(key(KeyCode::Char('d')));
        assert!(app.show_diff);
        assert_eq!(
            diff_actions,
            vec![UiAction::SendCmd(ClientCmd::GetDiff {
                thread_id: "t1".into(),
            })]
        );

        // Model picker ('m') moves to second model and sends SetModel.
        app.handle_key(key(KeyCode::Char('m')));
        assert_eq!(app.input_mode, InputMode::ModelPicker);
        app.handle_key(key(KeyCode::Char('j')));
        let model_actions = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(
            model_actions,
            vec![UiAction::SendCmd(ClientCmd::SetModel {
                thread_id: "t1".into(),
                model_id: "gemini-2.5-pro".into(),
            })]
        );

        // Cross-review ('R') pre-selects a different harness ('codex') from 'agy'.
        app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(
            app.input_mode,
            InputMode::CrossActionModal {
                kind: CrossActionKind::Review,
            }
        );
        let review_actions = app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            review_actions,
            vec![UiAction::SendCmd(ClientCmd::CrossReview {
                source_thread_id: "t1".into(),
                reviewer_harness_id: "codex".into(),
            })]
        );

        // Handoff ('H') also pre-selects 'codex'.
        app.handle_key(key(KeyCode::Char('H')));
        assert_eq!(
            app.input_mode,
            InputMode::CrossActionModal {
                kind: CrossActionKind::Handoff,
            }
        );
        let handoff_actions = app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            handoff_actions,
            vec![UiAction::SendCmd(ClientCmd::Handoff {
                source_thread_id: "t1".into(),
                target_harness_id: "codex".into(),
            })]
        );
    }

    #[test]
    fn compose_newline_and_submit_and_escape_hatch() {
        let mut app = App::new(PathBuf::from("/tmp/repo"), true, None, None);
        app.handle_daemon_msg(DaemonMsg::Welcome {
            version: "2.0.0".into(),
            harnesses: sample_harnesses(),
            threads: vec![sample_thread("t1", "agy", "Chat")],
        });

        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(app.input_mode, InputMode::Compose);
        for c in "line1".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key_mod(KeyCode::Enter, KeyModifiers::SHIFT));
        for c in "line2".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let send_actions = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(
            send_actions,
            vec![UiAction::SendCmd(ClientCmd::SendPrompt {
                thread_id: "t1".into(),
                prompt: "line1\nline2".into(),
            })]
        );

        // 'o' triggers OpenShell in active thread's cwd.
        let shell_actions = app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(
            shell_actions,
            vec![UiAction::OpenShell(PathBuf::from("/tmp/repo/wt"))]
        );
    }
}
