use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use crate::auth::{AuthStore, CredentialKind, USAGE_URL, now_unix};
use crate::bash::{BashOptions, run_bash};
use crate::plugins::{
    active_plugins, effective_mcp_servers, effective_plugin_prompts, effective_pre_bash_hook,
    effective_tools,
};
use crate::providers::{
    ApiError, ModelResponse, ProviderKind, SendRequest, StreamDelta, convert_transcript,
    default_context_window, model_cost_usd,
};
use crate::session::{
    Config, PendingImage, SessionMeta, append_journal, build_context_block, default_neo_bin,
    ensure_session_layout, record_trace, render_system_prompt, resolve_base_system_prompt,
    sha256_hex, take_pending_images, trace_dir, write_atomic,
};
use crate::{DEFAULT_PROMPT, NeoError, Result};

const NO_RESULT_MSG: &str =
    "[harness] this tool call has no result: the process stopped before it returned";

#[derive(Debug, Clone)]
pub enum AgentEvent {
    ModelCallStart {
        turn: u64,
    },
    TextDelta(String),
    ReasoningDelta(String),
    ToolArgsDelta(usize),
    ToolStart {
        name: String,
        description: String,
        command: String,
    },
    ToolEnd {
        name: String,
        exit_code: i32,
        killed: bool,
        duration_s: f64,
        output_file: PathBuf,
        preview: String,
    },
    SubagentStart {
        id: String,
        description: String,
    },
    SubagentEnd {
        id: String,
        description: String,
        turns: u64,
        bash_calls: u64,
        duration_s: f64,
        cost_usd: f64,
        ok: bool,
    },
    TranscriptEdited {
        before: usize,
        after: usize,
    },
    StatusLine(String),
    Notice(String),
}

#[derive(Debug, Clone)]
pub struct TurnResult {
    pub status: String,
    pub reply: String,
}

pub struct Agent {
    pub home: PathBuf,
    pub session_dir: PathBuf,
    pub trace_root: PathBuf,
    pub cfg: Config,
    pub meta: SessionMeta,
    pub prompt: String,
    pub prompt_source: String,
    pub items: Vec<Value>,
    pub neo_bin: String,
    pub store: AuthStore,
    pub client: reqwest::Client,
    transcript_sha: String,
    saved_len: usize,
    edited_pending: bool,
    edit_prefix_len: usize,
    pending_notes: Vec<String>,
    trace_seq: u64,
    context_injected: bool,
    depth: u8,
    trusted_dir: bool,
}

impl Agent {
    pub fn open(home: PathBuf, session_dir: PathBuf, cfg: Config) -> Result<Self> {
        Self::open_with_depth(home, session_dir, cfg, 0)
    }

    pub fn open_with_depth(
        home: PathBuf,
        session_dir: PathBuf,
        cfg: Config,
        depth: u8,
    ) -> Result<Self> {
        let store = AuthStore::new(home.clone());
        Self::open_with_store_and_depth(home, session_dir, cfg, store, depth)
    }

    pub fn open_with_store_and_depth(
        home: PathBuf,
        session_dir: PathBuf,
        cfg: Config,
        store: AuthStore,
        depth: u8,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(format!("neo/{}", crate::VERSION))
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(120))
            .build()?;
        Self::open_with_resources(home, session_dir, cfg, store, client, depth)
    }

    fn open_with_resources(
        home: PathBuf,
        session_dir: PathBuf,
        mut cfg: Config,
        store: AuthStore,
        client: reqwest::Client,
        depth: u8,
    ) -> Result<Self> {
        ensure_session_layout(&session_dir)?;
        if depth >= cfg.max_subagent_depth {
            cfg.disable_tool("subagent");
        }
        let trace_root = trace_dir(&home, &session_dir);
        let neo_bin = default_neo_bin();

        let mut agent = Self {
            home,
            session_dir,
            trace_root,
            cfg,
            meta: SessionMeta::new(&Config::default()),
            prompt: String::new(),
            prompt_source: "built-in default".to_string(),
            items: Vec::new(),
            neo_bin,
            store,
            client,
            transcript_sha: String::new(),
            saved_len: 0,
            edited_pending: false,
            edit_prefix_len: 0,
            pending_notes: Vec::new(),
            trace_seq: 0,
            context_injected: false,
            depth,
            trusted_dir: false,
        };

        let resumed = agent.load_state();
        if !resumed {
            agent.meta = SessionMeta::new(&agent.cfg);
            agent.save_config()?;
            agent.write_initial_prompt()?;
        } else {
            agent.context_injected = !agent.items.is_empty();
            agent.meta.model = agent.cfg.model.clone();
            agent.meta.provider = agent.cfg.provider.clone();
            if agent.cfg.system_prompt.is_some() || agent.cfg.system_prompt_file.is_some() {
                agent.rewrite_session_prompt()?;
            } else if let Ok((_, src)) = resolve_base_system_prompt(&agent.home, &agent.cfg) {
                agent.prompt_source = src;
            }
        }
        agent.load_prompt();
        if resumed && !agent.edited_pending {
            let fixed = agent
                .provider()
                .repair_tool_pairs(&mut agent.items, NO_RESULT_MSG);
            if fixed > 0 {
                agent.pending_notes.push(format!(
                    "[harness] repaired {fixed} unfinished tool call(s) from a previous interrupted run."
                ));
                agent.save_transcript(true)?;
            }
        }
        Ok(agent)
    }

    pub fn provider(&self) -> ProviderKind {
        ProviderKind::parse(&self.cfg.provider)
    }

    /// Switch model (and optionally provider) mid-session, converting transcript.json cleanly if the provider changes.
    pub fn switch_model(&mut self, model: String, provider: Option<&str>) -> Result<bool> {
        let old_kind = self.provider();
        let old_model = self.cfg.model.clone();
        let mut converted = false;

        if let Some(prov) = provider {
            let new_kind = ProviderKind::parse(prov);
            if new_kind != old_kind && !self.items.is_empty() {
                self.items = convert_transcript(&self.items, old_kind, new_kind);
                converted = true;
            }
            self.cfg.apply_provider_defaults(prov);
            self.meta.provider = self.cfg.provider.clone();
        }
        self.cfg.model = model;
        self.meta.model = self.cfg.model.clone();
        if converted {
            self.edited_pending = false;
            self.edit_prefix_len = 0;
            self.pending_notes.push(format!(
                "[harness] switched model from {old_model} to {} ({}); transcript converted to native format.",
                self.cfg.model, self.cfg.provider
            ));
            append_journal(
                &self.session_dir,
                self.meta.turn,
                "model_switch",
                json!({ "from": old_model, "to": self.cfg.model, "provider": self.cfg.provider, "converted": true }),
            );
            self.save_transcript(true)?;
        }
        self.save_config()?;
        self.save_meta()?;
        Ok(converted)
    }

    pub fn transcript_path(&self) -> PathBuf {
        self.session_dir.join("transcript.json")
    }

    fn last_good_path(&self) -> PathBuf {
        self.session_dir
            .join(".state")
            .join("transcript.last_good.json")
    }

    fn meta_path(&self) -> PathBuf {
        self.session_dir.join(".state").join("meta.json")
    }

    pub fn save_config(&self) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.cfg)?;
        write_atomic(&self.session_dir.join("config.json"), &bytes)
    }

    fn write_initial_prompt(&mut self) -> Result<()> {
        let p = self.session_dir.join("prompt.md");
        let (base, source) = resolve_base_system_prompt(&self.home, &self.cfg)?;
        self.prompt_source = source;
        if !p.exists() {
            write_atomic(&p, base.as_bytes())?;
        }
        Ok(())
    }

    pub fn rewrite_session_prompt(&mut self) -> Result<()> {
        let (base, source) = resolve_base_system_prompt(&self.home, &self.cfg)?;
        self.prompt_source = source;
        write_atomic(&self.session_dir.join("prompt.md"), base.as_bytes())?;
        self.load_prompt();
        Ok(())
    }

    pub fn effective_tools_for_session(&self) -> Vec<String> {
        let plugins = active_plugins(&self.home, &self.cfg.workdir, self.trusted_dir, &self.cfg);
        let mut tools = effective_tools(&self.cfg, &plugins);
        if self.depth >= self.cfg.max_subagent_depth {
            tools.retain(|t| t != "subagent");
        }
        tools
    }

    pub fn set_trusted(&mut self, trusted: bool) {
        self.trusted_dir = trusted;
        self.load_prompt();
    }

    pub fn load_prompt(&mut self) {
        let raw = fs::read_to_string(self.session_dir.join("prompt.md"))
            .unwrap_or_else(|_| DEFAULT_PROMPT.to_string());
        let plugins = active_plugins(&self.home, &self.cfg.workdir, self.trusted_dir, &self.cfg);
        let tools = self.effective_tools_for_session();
        let tools_line = if tools.iter().any(|t| t == "subagent") {
            "Tools: bash, subagent."
        } else {
            "Tool: bash."
        };
        let plugin_prompts = effective_plugin_prompts(&plugins);
        self.prompt = render_system_prompt(
            &raw,
            &self.cfg,
            &plugin_prompts,
            tools_line,
            &self.transcript_path(),
            &self.neo_bin,
        );
    }

    fn load_state(&mut self) -> bool {
        let Ok(meta_raw) = fs::read_to_string(self.meta_path()) else {
            return false;
        };
        let Ok(meta) = serde_json::from_str::<SessionMeta>(&meta_raw) else {
            return false;
        };
        self.meta = meta;
        self.edited_pending = self.meta.transcript_edit_pending;

        let tpath = self.transcript_path();
        if let Ok(raw) = fs::read(&tpath) {
            let disk_sha = sha256_hex(&raw);
            if let Ok(items) = parse_transcript_bytes(&raw) {
                if !self.meta.transcript_sha.is_empty() && disk_sha != self.meta.transcript_sha {
                    self.edited_pending = true;
                    self.edit_prefix_len = items.len();
                } else if self.edited_pending {
                    self.edit_prefix_len = items.len();
                }
                self.items = items;
                self.transcript_sha = disk_sha;
                self.saved_len = self.items.len();
            } else if let Ok(good_raw) = fs::read(self.last_good_path())
                && let Ok(items) = parse_transcript_bytes(&good_raw)
            {
                self.items = items;
                self.transcript_sha.clear();
                self.saved_len = self.items.len();
            }
        }
        true
    }

    pub fn save_transcript(&mut self, mark_good: bool) -> Result<()> {
        self.meta.transcript_edit_pending = self.edited_pending;
        let payload = json!({ "items": self.items });
        let mut raw = serde_json::to_vec_pretty(&payload)?;
        raw.push(b'\n');
        write_atomic(&self.transcript_path(), &raw)?;
        self.transcript_sha = sha256_hex(&raw);
        self.saved_len = self.items.len();
        self.meta.transcript_sha = self.transcript_sha.clone();
        if mark_good && !self.edited_pending {
            write_atomic(&self.last_good_path(), &raw)?;
        }
        Ok(())
    }

    pub fn save_meta(&mut self) -> Result<()> {
        self.meta.elapsed_s = ((now_unix() - self.meta.started_at) * 10.0).round() / 10.0;
        let mut raw = serde_json::to_vec_pretty(&self.meta)?;
        raw.push(b'\n');
        write_atomic(&self.meta_path(), &raw)
    }

    pub fn load_transcript_if_edited(
        &mut self,
        when: &str,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) {
        let Ok(raw) = fs::read(self.transcript_path()) else {
            return;
        };
        let disk_sha = sha256_hex(&raw);
        if disk_sha == self.transcript_sha {
            return;
        }
        let tail = if self.saved_len <= self.items.len() {
            self.items[self.saved_len..].to_vec()
        } else {
            Vec::new()
        };
        match parse_transcript_bytes(&raw) {
            Ok(edited) => {
                let before = self.saved_len;
                let after = edited.len();
                self.trace_seq += 1;
                record_trace(
                    &self.trace_root,
                    self.trace_seq,
                    "transcript-edit",
                    &json!({ "when": when, "before": before, "after": after }),
                );
                let mut combined = edited;
                combined.extend(tail);
                self.items = combined;
                self.transcript_sha = disk_sha;
                self.edited_pending = true;
                self.edit_prefix_len = after;
                self.meta.transcript_edits += 1;
                self.pending_notes.push(format!(
                    "[harness] loaded your edited transcript.json ({before} -> {after} items)."
                ));
                append_journal(
                    &self.session_dir,
                    self.meta.turn,
                    "transcript_edit",
                    json!({ "when": when, "before": before, "after": after }),
                );
                on_event(AgentEvent::TranscriptEdited { before, after });
            }
            Err(err) => {
                self.transcript_sha = disk_sha;
                self.pending_notes.push(format!(
                    "[harness] transcript.json was edited but could not be parsed ({err}); keeping previous transcript."
                ));
            }
        }
    }

    pub fn flush_notes(&mut self) {
        if self.pending_notes.is_empty() {
            return;
        }
        let joined = self.pending_notes.join("\n");
        self.pending_notes.clear();
        let note = self.provider().note_message(&joined);
        self.items.push(note);
    }

    pub fn status_line(&self) -> String {
        let m = &self.meta;
        let window = self
            .cfg
            .context_window
            .or_else(|| default_context_window(&self.cfg.model))
            .map(|w| format!(" / {}", fmt_num(w)))
            .unwrap_or_default();
        let cache_pct = (m.cached_tokens * 100)
            .checked_div(m.input_tokens)
            .map(|p| format!(", {p}%"))
            .unwrap_or_default();
        let cost = if m.cost_known {
            format!(" | ${:.2}", m.cost_usd)
        } else {
            String::new()
        };
        let mins = (now_unix() - m.started_at) / 60.0;
        format!(
            "[harness] turn {} | context {}{} tokens | total in {} (cached {}{}) out {}{} | {:.1} min elapsed",
            m.turn,
            fmt_num(m.last_context_tokens),
            window,
            fmt_num(m.input_tokens),
            fmt_num(m.cached_tokens),
            cache_pct,
            fmt_num(m.output_tokens),
            cost,
            mins.max(0.0)
        )
    }

    pub fn interrupted(&mut self) -> Result<()> {
        self.provider()
            .repair_tool_pairs(&mut self.items, "[interrupted by user before finishing]");
        self.pending_notes
            .push("[harness] the user interrupted your previous turn.".to_string());
        self.flush_notes();
        self.meta.status = "idle".to_string();
        append_journal(&self.session_dir, self.meta.turn, "interrupt", json!({}));
        self.save_transcript(true)?;
        self.save_meta()
    }

    pub async fn submit(
        &mut self,
        user_text: &str,
        trusted_dir: bool,
        images: &[PendingImage],
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<TurnResult> {
        self.trusted_dir = trusted_dir;
        self.load_prompt();
        self.load_transcript_if_edited("between turns", on_event);
        self.flush_notes();

        let full_text = if !self.context_injected {
            self.context_injected = true;
            let mcp_map =
                effective_mcp_servers(&self.home, &self.cfg.workdir, trusted_dir, &self.cfg);
            let mcp_names: Vec<String> = mcp_map.keys().cloned().collect();
            let ctx = build_context_block(
                &self.home,
                &self.cfg.workdir,
                trusted_dir,
                &self.cfg.agents_file,
                &mcp_names,
                &self.neo_bin,
            );
            format!("{ctx}{user_text}")
        } else {
            user_text.to_string()
        };

        let msg = self.provider().user_message(&full_text, images);
        self.items.push(msg);
        append_journal(
            &self.session_dir,
            self.meta.turn,
            "user",
            json!({ "text": user_text, "images": images.len() }),
        );
        self.meta.status = "running".to_string();
        self.save_transcript(true)?;
        self.save_meta()?;

        let res = self.run_loop(on_event, cancel).await;
        match res {
            Ok(turn_res) => {
                self.meta.status = if turn_res.status == "done" {
                    "idle".to_string()
                } else {
                    turn_res.status.clone()
                };
                self.save_transcript(true)?;
                self.save_meta()?;
                Ok(turn_res)
            }
            Err(NeoError::Cancelled) => {
                self.interrupted()?;
                Err(NeoError::Cancelled)
            }
            Err(err) => {
                self.provider()
                    .repair_tool_pairs(&mut self.items, &format!("[tool execution failed: {err}]"));
                self.meta.status = "error".to_string();
                let _ = self.save_transcript(false);
                let _ = self.save_meta();
                Err(err)
            }
        }
    }

    async fn run_loop(
        &mut self,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<TurnResult> {
        let start_turn = self.meta.turn;
        let mut empty_replies = 0usize;

        loop {
            if *cancel.borrow() {
                return Err(NeoError::Cancelled);
            }
            if (self.meta.turn - start_turn) as usize >= self.cfg.max_turns {
                return Ok(TurnResult {
                    status: "stopped_max_turns".into(),
                    reply: format!("max_turns={} reached", self.cfg.max_turns),
                });
            }
            if let Some(max_cost) = self.cfg.max_cost_usd
                && self.meta.cost_usd >= max_cost
            {
                return Ok(TurnResult {
                    status: "stopped_max_cost".into(),
                    reply: format!("max_cost_usd={max_cost:.2} reached"),
                });
            }

            self.load_transcript_if_edited("before call", on_event);
            self.ingest_pending_images();
            self.flush_notes();
            self.meta.turn += 1;
            on_event(AgentEvent::ModelCallStart {
                turn: self.meta.turn,
            });

            let resp = match self.call_model_with_recovery(on_event, cancel).await {
                Ok(r) => r,
                Err(ApiError {
                    cancelled: true, ..
                }) => return Err(NeoError::Cancelled),
                Err(err) => {
                    if self.edited_pending
                        && err.rejects_transcript_edit()
                        && let Ok(raw) = fs::read(self.last_good_path())
                        && let Ok(mut good_items) = parse_transcript_bytes(&raw)
                    {
                        // Preserve any user messages, completed tool calls/results, or attachments added after the edit.
                        let preserved_tail = if self.edit_prefix_len <= self.items.len() {
                            self.items[self.edit_prefix_len..].to_vec()
                        } else {
                            Vec::new()
                        };
                        good_items.extend(preserved_tail);
                        self.items = good_items;
                        self.edited_pending = false;
                        self.edit_prefix_len = 0;
                        let snippet: String = err.body.chars().take(1200).collect();
                        self.pending_notes.push(format!(
                            "[harness] API rejected your edited transcript (HTTP {}); restored last accepted transcript (preserving later commands). Error: {snippet}",
                            err.status
                        ));
                        append_journal(
                            &self.session_dir,
                            self.meta.turn,
                            "transcript_revert",
                            json!({ "status": err.status, "error": snippet }),
                        );
                        on_event(AgentEvent::Notice(
                            "reverted invalid transcript.json edit".into(),
                        ));
                        self.save_transcript(true)?;
                        continue;
                    }
                    if err.status == 400
                        && err.is_unpaired_tool_error()
                        && self
                            .provider()
                            .repair_tool_pairs(&mut self.items, NO_RESULT_MSG)
                            > 0
                    {
                        self.save_transcript(true)?;
                        continue;
                    }
                    if err.is_reasoning_error()
                        && self.provider().strip_reasoning(&mut self.items) > 0
                    {
                        self.pending_notes.push(
                            "[harness] API rejected earlier reasoning blocks; removed them from transcript.".into(),
                        );
                        self.save_transcript(true)?;
                        continue;
                    }
                    if err.code.as_deref() == Some("subscription_sharing_usage_limit_exceeded") {
                        return Ok(TurnResult {
                            status: "stopped_usage_limit".into(),
                            reply: format!(
                                "ChatGPT plan usage limit reached. Manage usage: {USAGE_URL}"
                            ),
                        });
                    }
                    return Err(NeoError::Message(format!(
                        "model call failed (HTTP {}): {}",
                        err.status,
                        err.body.chars().take(600).collect::<String>()
                    )));
                }
            };

            self.edited_pending = false;
            self.edit_prefix_len = 0;
            self.account(&resp);

            if let Some(reason) = resp.refused {
                append_journal(
                    &self.session_dir,
                    self.meta.turn,
                    "refusal",
                    json!({ "reason": reason }),
                );
                return Ok(TurnResult {
                    status: "stopped_refusal".into(),
                    reply: format!("model safety classifier declined turn: {reason}"),
                });
            }

            if resp.tool_calls.is_empty() && resp.reply_text.trim().is_empty() && !resp.incomplete {
                empty_replies += 1;
                if empty_replies >= 3 {
                    return Err(NeoError::Message(
                        "model returned 3 consecutive empty responses".into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                continue;
            }
            empty_replies = 0;

            self.items.extend(resp.items);
            if resp.incomplete {
                self.pending_notes.push(
                    "[harness] response was truncated at output token limit; continue.".into(),
                );
            }
            if !resp.reply_text.is_empty() {
                append_journal(
                    &self.session_dir,
                    self.meta.turn,
                    "assistant",
                    json!({ "text": resp.reply_text }),
                );
            }

            let results = self
                .execute_tool_calls(&resp.tool_calls, on_event, cancel)
                .await?;
            self.provider()
                .append_tool_results(&mut self.items, &results);

            self.load_transcript_if_edited("mid-turn", on_event);
            self.ingest_pending_images();
            self.flush_notes();
            if self.cfg.status_line {
                let line = self.status_line();
                let note = self.provider().note_message(&line);
                self.items.push(note);
                on_event(AgentEvent::StatusLine(line));
            }
            self.save_transcript(true)?;
            self.save_meta()?;

            if resp.tool_calls.is_empty() && !resp.incomplete {
                return Ok(TurnResult {
                    status: "done".into(),
                    reply: resp.reply_text,
                });
            }
        }
    }

    fn ingest_pending_images(&mut self) {
        let imgs = take_pending_images(&self.session_dir);
        if imgs.is_empty() {
            return;
        }
        let names: Vec<String> = imgs.iter().map(|i| i.path.clone()).collect();
        let msg = self.provider().user_message(
            &format!("[harness] attached image(s): {}", names.join(", ")),
            &imgs,
        );
        self.items.push(msg);
    }

    async fn execute_tool_calls(
        &mut self,
        calls: &[crate::providers::ToolCall],
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<Vec<(String, String)>> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        // Always run all subagent calls in a turn concurrently even when bash calls appear in the same turn.
        let mut results_by_idx: Vec<Option<(String, String)>> = vec![None; calls.len()];
        let sub_indices: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter_map(|(i, c)| (c.name == "subagent").then_some(i))
            .collect();

        if !sub_indices.is_empty() {
            let sub_calls: Vec<crate::providers::ToolCall> =
                sub_indices.iter().map(|&i| calls[i].clone()).collect();
            let sub_out = self
                .execute_subagents_parallel(&sub_calls, on_event, cancel)
                .await?;
            for (idx, res) in sub_indices.into_iter().zip(sub_out) {
                results_by_idx[idx] = Some(res);
            }
        }

        for (idx, call) in calls.iter().enumerate() {
            if call.name == "subagent" {
                continue;
            }
            if *cancel.borrow() {
                let completed: Vec<(String, String)> =
                    results_by_idx.into_iter().flatten().collect();
                if !completed.is_empty() {
                    self.provider()
                        .append_tool_results(&mut self.items, &completed);
                }
                return Err(NeoError::Cancelled);
            }
            match self
                .execute_tool(&call.name, &call.arguments, idx + 1, on_event, cancel)
                .await
            {
                Ok(text) => {
                    results_by_idx[idx] = Some((call.id.clone(), text));
                }
                Err(NeoError::Cancelled) => {
                    let completed: Vec<(String, String)> =
                        results_by_idx.into_iter().flatten().collect();
                    if !completed.is_empty() {
                        self.provider()
                            .append_tool_results(&mut self.items, &completed);
                    }
                    return Err(NeoError::Cancelled);
                }
                Err(err) => {
                    let completed: Vec<(String, String)> =
                        results_by_idx.into_iter().flatten().collect();
                    if !completed.is_empty() {
                        self.provider()
                            .append_tool_results(&mut self.items, &completed);
                    }
                    return Err(err);
                }
            }
        }
        Ok(results_by_idx.into_iter().flatten().collect())
    }

    async fn execute_subagents_parallel(
        &mut self,
        calls: &[crate::providers::ToolCall],
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<Vec<(String, String)>> {
        let effective = self.effective_tools_for_session();
        if !effective.iter().any(|t| t == "subagent") || self.depth >= self.cfg.max_subagent_depth {
            return Ok(calls
                .iter()
                .map(|c| {
                    (
                        c.id.clone(),
                        "subagent tool is disabled or max subagent depth reached".to_string(),
                    )
                })
                .collect());
        }

        let mut prepared = Vec::with_capacity(calls.len());
        for call in calls {
            let sub_id = Uuid::new_v4().simple().to_string()[..6].to_string();
            let parsed = serde_json::from_str::<Value>(&call.arguments);
            match parsed {
                Ok(v) => {
                    let prompt = v
                        .get("prompt")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    let description = v
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("Run subagent")
                        .to_string();
                    if let Some(p) = prompt {
                        on_event(AgentEvent::SubagentStart {
                            id: sub_id.clone(),
                            description: description.clone(),
                        });
                        append_journal(
                            &self.session_dir,
                            self.meta.turn,
                            "subagent_start",
                            json!({ "id": sub_id, "description": description }),
                        );
                        prepared.push((call.id.clone(), sub_id, description, Ok(p)));
                    } else {
                        prepared.push((
                            call.id.clone(),
                            sub_id,
                            description,
                            Err("subagent: missing required string argument `prompt`".to_string()),
                        ));
                    }
                }
                Err(e) => {
                    prepared.push((
                        call.id.clone(),
                        sub_id,
                        "Invalid arguments".to_string(),
                        Err(format!("subagent: invalid JSON arguments ({e})")),
                    ));
                }
            }
        }

        let home = self.home.clone();
        let parent_dir = self.session_dir.clone();
        let base_cfg = self.cfg.clone();
        let shared_store = self.store.clone();
        let shared_client = self.client.clone();
        let remaining_cost = self
            .cfg
            .max_cost_usd
            .map(|cap| (cap - self.meta.cost_usd).max(0.0));
        let next_depth = self.depth + 1;
        let trusted = self.trusted_dir;

        let futs = prepared
            .into_iter()
            .map(|(call_id, sub_id, desc, prompt_res)| {
                let home = home.clone();
                let parent_dir = parent_dir.clone();
                let mut child_cfg = base_cfg.clone();
                let store = shared_store.clone();
                let client = shared_client.clone();
                child_cfg.max_cost_usd = remaining_cost;
                let mut child_cancel = cancel.clone();

                async move {
                    let prompt = match prompt_res {
                        Ok(p) => p,
                        Err(msg) => return (call_id, sub_id, desc, msg, None, 0.0, false),
                    };
                    let start = Instant::now();
                    let child_dir = parent_dir.join("sub").join(&sub_id);
                    let mut child = match Agent::open_with_resources(
                        home, child_dir, child_cfg, store, client, next_depth,
                    ) {
                        Ok(a) => a,
                        Err(e) => {
                            return (
                                call_id,
                                sub_id,
                                desc,
                                format!("subagent init failed: {e}"),
                                None,
                                start.elapsed().as_secs_f64(),
                                false,
                            );
                        }
                    };
                    let mut noop = |_: AgentEvent| {};
                    let fut =
                        Box::pin(child.submit(&prompt, trusted, &[], &mut noop, &mut child_cancel));
                    let res = fut.await;
                    let dur = start.elapsed().as_secs_f64();
                    let child_meta = child.meta.clone();
                    match res {
                        Ok(turn) => {
                            let summary = format!(
                                "{}\n[subagent {} | {} turns, {} bash, {:.1}s]",
                                turn.reply, sub_id, child_meta.turn, child_meta.bash_calls, dur
                            );
                            (
                                call_id,
                                sub_id,
                                desc,
                                summary,
                                Some(child_meta),
                                dur,
                                turn.status == "done",
                            )
                        }
                        Err(NeoError::Cancelled) => (
                            call_id,
                            sub_id,
                            desc,
                            "[subagent cancelled]".to_string(),
                            Some(child_meta),
                            dur,
                            false,
                        ),
                        Err(e) => (
                            call_id,
                            sub_id,
                            desc,
                            format!("subagent failed: {e}"),
                            Some(child_meta),
                            dur,
                            false,
                        ),
                    }
                }
            });

        let outcomes = join_all(futs).await;
        let cancelled = *cancel.borrow();

        let mut results = Vec::with_capacity(outcomes.len());
        let mut completed_before_cancel = Vec::new();
        for (call_id, sub_id, desc, text, child_meta, dur, ok) in outcomes {
            let (turns, bash_calls, cost) = if let Some(cm) = child_meta {
                self.meta.model_calls += cm.model_calls;
                self.meta.bash_calls += cm.bash_calls;
                self.meta.input_tokens += cm.input_tokens;
                self.meta.cached_tokens += cm.cached_tokens;
                self.meta.cache_write_tokens += cm.cache_write_tokens;
                self.meta.output_tokens += cm.output_tokens;
                self.meta.reasoning_tokens += cm.reasoning_tokens;
                self.meta.cost_usd =
                    ((self.meta.cost_usd + cm.cost_usd) * 1_000_000.0).round() / 1_000_000.0;
                self.meta.cost_known &= cm.cost_known;
                (cm.turn, cm.bash_calls, cm.cost_usd)
            } else {
                (0, 0, 0.0)
            };
            append_journal(
                &self.session_dir,
                self.meta.turn,
                "subagent_end",
                json!({ "id": sub_id, "turns": turns, "bash_calls": bash_calls, "duration_s": dur, "cost_usd": cost, "ok": ok }),
            );
            on_event(AgentEvent::SubagentEnd {
                id: sub_id,
                description: desc,
                turns,
                bash_calls,
                duration_s: dur,
                cost_usd: cost,
                ok,
            });
            if ok {
                completed_before_cancel.push((call_id.clone(), text.clone()));
            }
            results.push((call_id, text));
        }
        if cancelled {
            if !completed_before_cancel.is_empty() {
                self.provider()
                    .append_tool_results(&mut self.items, &completed_before_cancel);
            }
            return Err(NeoError::Cancelled);
        }
        Ok(results)
    }

    async fn execute_tool(
        &mut self,
        name: &str,
        raw_args: &str,
        call_index: usize,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<String> {
        if name != "bash" {
            return Ok(format!(
                "unknown tool `{name}`; enabled tools: {}",
                self.cfg.tools.join(", ")
            ));
        }
        let parsed: Value = match serde_json::from_str(raw_args) {
            Ok(v) => v,
            Err(e) => return Ok(format!("bash: invalid JSON arguments ({e})")),
        };
        let Some(command) = parsed.get("command").and_then(Value::as_str) else {
            return Ok("bash: missing required string argument `command`".into());
        };
        let description = parsed
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("Run shell command")
            .to_string();
        let timeout_s = parsed.get("timeout_s").and_then(Value::as_u64);

        append_journal(
            &self.session_dir,
            self.meta.turn,
            "tool_call",
            json!({ "tool": "bash", "description": description, "command": command, "timeout_s": timeout_s }),
        );
        on_event(AgentEvent::ToolStart {
            name: "bash".into(),
            description,
            command: command.to_string(),
        });

        let plugins = active_plugins(&self.home, &self.cfg.workdir, self.trusted_dir, &self.cfg);
        let opts = BashOptions {
            workdir: self.cfg.workdir.clone(),
            session_dir: self.session_dir.clone(),
            neo_bin: self.neo_bin.clone(),
            default_timeout_s: self.cfg.bash_timeout_s,
            max_output_chars: self.cfg.tool_output_max_chars,
            sandbox: self.cfg.sandbox,
            allow_env: self.cfg.allow_env.clone(),
            pre_bash_hook: effective_pre_bash_hook(&self.cfg, &plugins),
        };

        let outcome = run_bash(
            &opts,
            command,
            timeout_s,
            self.meta.turn,
            call_index,
            cancel,
        )
        .await?;
        self.meta.bash_calls += 1;
        append_journal(
            &self.session_dir,
            self.meta.turn,
            "tool_result",
            json!({
                "tool": "bash",
                "exit_code": outcome.exit_code,
                "killed": outcome.killed,
                "duration_s": outcome.duration_s,
                "output_file": outcome.output_file
            }),
        );
        let preview: String = outcome.text.chars().take(400).collect();
        on_event(AgentEvent::ToolEnd {
            name: "bash".into(),
            exit_code: outcome.exit_code,
            killed: outcome.killed,
            duration_s: outcome.duration_s,
            output_file: outcome.output_file,
            preview,
        });
        Ok(outcome.text)
    }

    async fn call_model_with_recovery(
        &mut self,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
        cancel: &mut watch::Receiver<bool>,
    ) -> std::result::Result<ModelResponse, ApiError> {
        let mut stale_token: Option<String> = None;
        let mut refreshed = false;
        let max_retries = 4u32;

        for attempt in 0..=max_retries {
            if *cancel.borrow() {
                return Err(ApiError::cancelled());
            }
            let creds_res = tokio::select! {
                r = self.store.credentials(
                    &self.client,
                    &self.cfg.provider,
                    &self.cfg.auth,
                    &self.cfg.api_base,
                    &self.cfg.api_key_env,
                    stale_token.as_deref(),
                ) => r,
                _ = wait_cancel(cancel) => return Err(ApiError::cancelled()),
            };
            let (token, cred_kind) = match creds_res {
                Ok(v) => v,
                Err(e) => {
                    let api_err = match &e {
                        NeoError::Http(_) => ApiError::network(e.to_string()),
                        NeoError::Message(msg)
                            if msg.contains("HTTP 5")
                                || msg.contains("HTTP 429")
                                || msg.contains("timed out") =>
                        {
                            ApiError::network(msg.clone())
                        }
                        _ => ApiError::http(401, e.to_string(), None),
                    };
                    if !api_err.is_retryable() || attempt == max_retries {
                        return Err(api_err);
                    }
                    let wait = (0.5 * (1u64 << attempt) as f64).min(30.0);
                    on_event(AgentEvent::Notice(format!(
                        "retrying auth refresh in {wait:.1}s (attempt {}/{max_retries})",
                        attempt + 1
                    )));
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {}
                        _ = wait_cancel(cancel) => return Err(ApiError::cancelled()),
                    }
                    continue;
                }
            };
            stale_token = None;

            let mut req_cfg = self.cfg.clone();
            req_cfg.tools = self.effective_tools_for_session();
            let req = SendRequest {
                cfg: &req_cfg,
                session_id: &self.meta.session_id,
                prompt: &self.prompt,
                items: &self.items,
                token: token.as_deref(),
                cred_kind: &cred_kind,
            };

            let mut delta_cb = |d: StreamDelta| match d {
                StreamDelta::Text(t) => on_event(AgentEvent::TextDelta(t)),
                StreamDelta::ReasoningDelta(r) => on_event(AgentEvent::ReasoningDelta(r)),
                StreamDelta::ToolArgsDelta(n) => on_event(AgentEvent::ToolArgsDelta(n)),
            };

            let res = self
                .provider()
                .send(&self.client, &req, &mut delta_cb, cancel)
                .await;

            match res {
                Ok((sent_body, resp)) => {
                    self.trace_seq += 1;
                    record_trace(&self.trace_root, self.trace_seq, "request", &sent_body);
                    record_trace(
                        &self.trace_root,
                        self.trace_seq,
                        "response",
                        &resp.raw_summary,
                    );
                    return Ok(resp);
                }
                Err(err) => {
                    if err.cancelled {
                        return Err(err);
                    }
                    if err.status == 401 && cred_kind == CredentialKind::ChatGpt && !refreshed {
                        refreshed = true;
                        stale_token = token.clone();
                        continue;
                    }
                    if !err.is_retryable() || attempt == max_retries {
                        return Err(err);
                    }
                    let wait = err
                        .retry_after_s
                        .unwrap_or_else(|| 0.5 * (1u64 << attempt) as f64)
                        .min(30.0);
                    on_event(AgentEvent::Notice(format!(
                        "retrying in {wait:.1}s (HTTP {}, attempt {}/{max_retries})",
                        err.status,
                        attempt + 1
                    )));
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {}
                        _ = wait_cancel(cancel) => return Err(ApiError::cancelled()),
                    }
                }
            }
        }
        Err(ApiError::network("retries exhausted"))
    }

    fn account(&mut self, resp: &ModelResponse) {
        let u = &resp.usage;
        self.meta.model_calls += 1;
        self.meta.input_tokens += u.input_tokens;
        self.meta.cached_tokens += u.cached_tokens;
        self.meta.cache_write_tokens += u.cache_write_tokens;
        self.meta.output_tokens += u.output_tokens;
        self.meta.reasoning_tokens += u.reasoning_tokens;
        self.meta.last_context_tokens = u.input_tokens;
        let model_name = resp.model.as_deref().unwrap_or(&self.cfg.model);
        if let Some(cost) = model_cost_usd(model_name, u) {
            self.meta.cost_usd = ((self.meta.cost_usd + cost) * 1_000_000.0).round() / 1_000_000.0;
        } else {
            self.meta.cost_known = false;
        }
        append_journal(
            &self.session_dir,
            self.meta.turn,
            "model_call",
            json!({
                "model": model_name,
                "input_tokens": u.input_tokens,
                "cached_tokens": u.cached_tokens,
                "cache_write_tokens": u.cache_write_tokens,
                "output_tokens": u.output_tokens,
                "cost_usd": self.meta.cost_usd
            }),
        );
    }
}

pub fn parse_transcript_bytes(raw: &[u8]) -> Result<Vec<Value>> {
    let val: Value = serde_json::from_slice(raw)?;
    let arr = match val {
        Value::Object(mut m) => match m.remove("items") {
            Some(Value::Array(a)) => a,
            _ => return Err(NeoError::Message("expected {\"items\": [...]}".into())),
        },
        Value::Array(a) => a,
        _ => return Err(NeoError::Message("expected JSON object or array".into())),
    };
    if !arr.iter().all(Value::is_object) {
        return Err(NeoError::Message(
            "every transcript item must be a JSON object".into(),
        ));
    }
    Ok(arr)
}

fn fmt_num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

async fn wait_cancel(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}
