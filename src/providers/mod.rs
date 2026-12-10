pub mod anthropic;
pub mod openai;
pub mod openai_chat;

use serde_json::Value;
use tokio::sync::watch;

use crate::auth::{CredentialKind, error_code};
use crate::bash::bash_tool_spec;
use crate::session::{Config, PendingImage};

pub fn subagent_tool_spec() -> Value {
    serde_json::json!({
        "type": "function",
        "name": "subagent",
        "description": "Run an isolated subagent with a fresh context window in the same workspace and return its final reply. Use for independent research, audits, or parallel subtasks.",
        "parameters": {
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Self-contained task prompt for the subagent."
                },
                "description": {
                    "type": "string",
                    "description": "Short active-voice label (5-10 words) shown to the user."
                }
            },
            "required": ["prompt", "description"],
            "additionalProperties": false
        }
    })
}

pub fn enabled_tool_specs(cfg: &Config) -> Vec<Value> {
    let mut specs = vec![bash_tool_spec()];
    if cfg.has_tool("subagent") {
        specs.push(subagent_tool_spec());
    }
    specs
}

pub const KNOWN_MODELS: &[(&str, &str)] = &[
    ("gpt-6-astra", "openai-responses"),
    ("gpt-6.2-astra", "openai-responses"),
    ("gpt-6-sol", "openai-responses"),
    ("gpt-6-luna", "openai-responses"),
    ("claude-opus-5-5", "anthropic"),
    ("claude-sonnet-5-5", "anthropic"),
    ("claude-haiku-5-5", "anthropic"),
    ("gemini-4-neon", "gemini"),
    ("gemini-4-carbon", "gemini"),
    ("deepseek-v4-pro", "openrouter"),
];

pub async fn fetch_remote_models(
    client: &reqwest::Client,
    cfg: &Config,
    token: Option<&str>,
) -> std::result::Result<Vec<(String, String)>, String> {
    if cfg.provider == "anthropic" {
        return Ok(KNOWN_MODELS
            .iter()
            .filter(|(_, p)| *p == "anthropic")
            .map(|(m, _)| ((*m).to_string(), (*m).to_string()))
            .collect());
    }
    let url = format!("{}/models", cfg.api_base.trim_end_matches('/'));
    let mut req = client
        .get(&url)
        .header("Accept", "application/json")
        .timeout(std::time::Duration::from_secs(10));
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let val: Value = resp.json().await.map_err(|e| e.to_string())?;
    if let Some(arr) = val.get("models").and_then(Value::as_array) {
        return Ok(arr
            .iter()
            .filter(|m| {
                m.get("visibility")
                    .and_then(Value::as_str)
                    .unwrap_or("list")
                    == "list"
            })
            .filter_map(|m| {
                let slug = m.get("slug").and_then(Value::as_str)?.to_string();
                let name = m
                    .get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or(&slug)
                    .to_string();
                Some((slug, name))
            })
            .collect());
    }
    if let Some(arr) = val.get("data").and_then(Value::as_array) {
        let mut models: Vec<(String, String)> = arr
            .iter()
            .filter_map(|m| {
                let id = m.get("id").and_then(Value::as_str)?.to_string();
                Some((id.clone(), id))
            })
            .collect();
        models.sort_by(|a, b| a.0.cmp(&b.0));
        return Ok(models);
    }
    Ok(Vec::new())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    OpenAiResponses,
    Anthropic,
    OpenAiChat,
}

impl ProviderKind {
    pub fn parse(name: &str) -> Self {
        match name {
            "anthropic" => Self::Anthropic,
            "openai-chat" | "gemini" | "openrouter" => Self::OpenAiChat,
            _ => Self::OpenAiResponses,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::OpenAiChat => "openai-chat",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub items: Vec<Value>,
    pub tool_calls: Vec<ToolCall>,
    pub reply_text: String,
    pub usage: Usage,
    pub incomplete: bool,
    pub refused: Option<String>,
    pub model: Option<String>,
    pub raw_summary: Value,
}

#[derive(Debug, Clone)]
pub enum StreamDelta {
    Text(String),
    ReasoningDelta(String),
    ToolArgsDelta(usize),
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub code: Option<String>,
    pub body: String,
    pub retry_after_s: Option<f64>,
    pub cancelled: bool,
}

impl ApiError {
    pub fn network(msg: impl Into<String>) -> Self {
        Self {
            status: 0,
            code: None,
            body: msg.into(),
            retry_after_s: None,
            cancelled: false,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            status: 0,
            code: Some("cancelled".into()),
            body: "cancelled".into(),
            retry_after_s: None,
            cancelled: true,
        }
    }

    pub fn http(status: u16, body: String, retry_after_s: Option<f64>) -> Self {
        let code = error_code(&body);
        Self {
            status,
            code,
            body,
            retry_after_s,
            cancelled: false,
        }
    }

    pub fn is_retryable(&self) -> bool {
        if self.cancelled {
            return false;
        }
        if matches!(
            self.code.as_deref(),
            Some(
                "subscription_sharing_usage_limit_exceeded"
                    | "insufficient_quota"
                    | "invalid_api_key"
                    | "authentication_error"
                    | "invalid_request_error"
                    | "context_length_exceeded"
                    | "model_not_found"
            )
        ) {
            return false;
        }
        if self.status == 200
            && matches!(
                self.code.as_deref(),
                Some(
                    "server_error"
                        | "overloaded_error"
                        | "rate_limit_error"
                        | "rate_limit_exceeded"
                        | "api_error"
                )
            )
        {
            return true;
        }
        self.status == 0 || self.status == 408 || self.status == 429 || self.status >= 500
    }

    pub fn rejects_transcript_edit(&self) -> bool {
        self.status == 400
            || self.status == 422
            || (self.status == 200
                && matches!(
                    self.code.as_deref(),
                    Some("validation_error" | "invalid_request_error")
                ))
    }

    pub fn is_unpaired_tool_error(&self) -> bool {
        let low = self.body.to_ascii_lowercase();
        low.contains("tool_use` ids were found without")
            || low.contains("no tool output found for function call")
            || low.contains("no tool call found for function call output")
            || low.contains("must be followed by tool messages")
    }

    pub fn is_reasoning_error(&self) -> bool {
        let low = self.body.to_ascii_lowercase();
        self.status == 400
            && (low.contains("reasoning")
                || low.contains("encrypted")
                || low.contains("thinking")
                || low.contains("signature"))
    }
}

pub struct SendRequest<'a> {
    pub cfg: &'a Config,
    pub session_id: &'a str,
    pub prompt: &'a str,
    pub items: &'a [Value],
    pub token: Option<&'a str>,
    pub cred_kind: &'a CredentialKind,
}

impl ProviderKind {
    pub fn user_message(self, text: &str, images: &[PendingImage]) -> Value {
        match self {
            Self::OpenAiResponses => openai::user_message(text, images),
            Self::Anthropic => anthropic::user_message(text, images),
            Self::OpenAiChat => openai_chat::user_message(text, images),
        }
    }

    pub fn note_message(self, text: &str) -> Value {
        match self {
            Self::OpenAiResponses => openai::note_message(text),
            Self::Anthropic => anthropic::note_message(text),
            Self::OpenAiChat => openai_chat::note_message(text),
        }
    }

    pub fn append_tool_results(self, items: &mut Vec<Value>, results: &[(String, String)]) {
        match self {
            Self::OpenAiResponses => openai::append_tool_results(items, results),
            Self::Anthropic => anthropic::append_tool_results(items, results),
            Self::OpenAiChat => openai_chat::append_tool_results(items, results),
        }
    }

    pub fn repair_tool_pairs(self, items: &mut Vec<Value>, error_text: &str) -> usize {
        match self {
            Self::OpenAiResponses => openai::repair_tool_pairs(items, error_text),
            Self::Anthropic => anthropic::repair_tool_pairs(items, error_text),
            Self::OpenAiChat => openai_chat::repair_tool_pairs(items, error_text),
        }
    }

    pub fn strip_reasoning(self, items: &mut Vec<Value>) -> usize {
        match self {
            Self::OpenAiResponses => openai::strip_reasoning(items),
            Self::Anthropic => anthropic::strip_reasoning(items),
            Self::OpenAiChat => openai_chat::strip_reasoning(items),
        }
    }

    pub async fn send(
        self,
        client: &reqwest::Client,
        req: &SendRequest<'_>,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        cancel: &mut watch::Receiver<bool>,
    ) -> std::result::Result<(Value, ModelResponse), ApiError> {
        match self {
            Self::OpenAiResponses => openai::send(client, req, on_delta, cancel).await,
            Self::Anthropic => anthropic::send(client, req, on_delta, cancel).await,
            Self::OpenAiChat => openai_chat::send(client, req, on_delta, cancel).await,
        }
    }
}

pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            event: None,
            data: Vec::new(),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<(Option<String>, String)> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0usize;
        while let Some(rel) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let mut end = start + rel;
            if end > start && self.buf[end - 1] == b'\r' {
                end -= 1;
            }
            let raw = &self.buf[start..end];
            if let Ok(line) = std::str::from_utf8(raw) {
                Self::process_line(&mut self.event, &mut self.data, line, &mut out);
            } else {
                let lossy = String::from_utf8_lossy(raw);
                Self::process_line(&mut self.event, &mut self.data, &lossy, &mut out);
            }
            start += rel + 1;
        }
        if start == self.buf.len() {
            self.buf.clear();
        } else if start > 0 {
            self.buf.drain(..start);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<(Option<String>, String)> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let rem = String::from_utf8_lossy(&self.buf).into_owned();
            self.buf.clear();
            let line = rem.trim_end_matches(['\r', '\n']);
            Self::process_line(&mut self.event, &mut self.data, line, &mut out);
        }
        Self::flush_event(&mut self.event, &mut self.data, &mut out);
        out
    }

    fn flush_event(
        event: &mut Option<String>,
        data: &mut Vec<String>,
        out: &mut Vec<(Option<String>, String)>,
    ) {
        if data.is_empty() {
            *event = None;
            return;
        }
        let payload = if data.len() == 1 {
            data.pop().unwrap_or_default()
        } else {
            let joined = data.join("\n");
            data.clear();
            joined
        };
        out.push((event.take(), payload));
    }

    fn process_line(
        event: &mut Option<String>,
        data: &mut Vec<String>,
        line: &str,
        out: &mut Vec<(Option<String>, String)>,
    ) {
        if line.is_empty() {
            Self::flush_event(event, data, out);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, val) = line.split_once(':').unwrap_or((line, ""));
        let val = val.strip_prefix(' ').unwrap_or(val);
        match field {
            "event" => *event = Some(val.to_string()),
            "data" => data.push(val.to_string()),
            _ => {}
        }
    }
}

pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| *v >= 0.0)
}

#[derive(Debug, Clone, Copy)]
pub struct ModelPrice {
    pub input: f64,
    pub cached: f64,
    pub cache_write: f64,
    pub output: f64,
}

pub fn default_context_window(model: &str) -> Option<u64> {
    let low = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    if low.starts_with("gpt-6") || low.starts_with("gpt-5") {
        Some(400_000)
    } else if low.starts_with("claude-") {
        Some(200_000)
    } else if low.starts_with("gemini-") {
        Some(1_000_000)
    } else if low.starts_with("deepseek-") {
        Some(128_000)
    } else {
        None
    }
}

enum CanonicalItem {
    User(String),
    Note(String),
    Assistant {
        text: String,
        calls: Vec<(String, String, String)>,
    },
    ToolResult {
        id: String,
        output: String,
    },
}

/// Convert provider-native transcript items when switching providers mid-session.
/// Opaque provider reasoning blocks are dropped because they only verify on their origin model.
pub fn convert_transcript(items: &[Value], from: ProviderKind, to: ProviderKind) -> Vec<Value> {
    if from == to {
        return items.to_vec();
    }
    let canonical = to_canonical(items, from);
    from_canonical(&canonical, to)
}

fn to_canonical(items: &[Value], from: ProviderKind) -> Vec<CanonicalItem> {
    let mut out = Vec::new();
    match from {
        ProviderKind::OpenAiResponses => {
            let mut pending_text = String::new();
            let mut pending_calls: Vec<(String, String, String)> = Vec::new();
            let flush_asst = |text: &mut String,
                              calls: &mut Vec<(String, String, String)>,
                              out: &mut Vec<CanonicalItem>| {
                if !text.is_empty() || !calls.is_empty() {
                    out.push(CanonicalItem::Assistant {
                        text: std::mem::take(text),
                        calls: std::mem::take(calls),
                    });
                }
            };
            for it in items {
                let kind = it.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "function_call" => {
                        let id = it
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = it
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("bash")
                            .to_string();
                        let args = it
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}")
                            .to_string();
                        pending_calls.push((id, name, args));
                    }
                    "function_call_output" => {
                        flush_asst(&mut pending_text, &mut pending_calls, &mut out);
                        let id = it
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let output = it
                            .get("output")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        out.push(CanonicalItem::ToolResult { id, output });
                    }
                    "message" => {
                        let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
                        let text = extract_text_blocks(it.get("content"));
                        if role == "assistant" {
                            if !pending_text.is_empty() && !text.is_empty() {
                                pending_text.push('\n');
                            }
                            pending_text.push_str(&text);
                        } else {
                            flush_asst(&mut pending_text, &mut pending_calls, &mut out);
                            if !text.is_empty() {
                                if role == "developer" {
                                    out.push(CanonicalItem::Note(text));
                                } else {
                                    out.push(CanonicalItem::User(text));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            flush_asst(&mut pending_text, &mut pending_calls, &mut out);
        }
        ProviderKind::Anthropic => {
            for it in items {
                let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
                if role == "assistant" {
                    let mut text = Vec::new();
                    let mut calls = Vec::new();
                    if let Some(arr) = it.get("content").and_then(Value::as_array) {
                        for b in arr {
                            match b.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                                        text.push(t.to_string());
                                    }
                                }
                                Some("tool_use") => {
                                    let id = b
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    let name = b
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("bash")
                                        .to_string();
                                    let args = b
                                        .get("input")
                                        .and_then(|v| serde_json::to_string(v).ok())
                                        .unwrap_or_else(|| "{}".to_string());
                                    calls.push((id, name, args));
                                }
                                _ => {}
                            }
                        }
                    }
                    if !text.is_empty() || !calls.is_empty() {
                        out.push(CanonicalItem::Assistant {
                            text: text.join("\n"),
                            calls,
                        });
                    }
                } else if let Some(arr) = it.get("content").and_then(Value::as_array) {
                    let mut texts = Vec::new();
                    for b in arr {
                        match b.get("type").and_then(Value::as_str) {
                            Some("tool_result") => {
                                let id = b
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let output = b
                                    .get("content")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                out.push(CanonicalItem::ToolResult { id, output });
                            }
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    texts.push(t.to_string());
                                }
                            }
                            _ => {}
                        }
                    }
                    if !texts.is_empty() {
                        let joined = texts.join("\n");
                        if joined.starts_with("[harness]") {
                            out.push(CanonicalItem::Note(joined));
                        } else {
                            out.push(CanonicalItem::User(joined));
                        }
                    }
                }
            }
        }
        ProviderKind::OpenAiChat => {
            for it in items {
                let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
                match role {
                    "assistant" => {
                        let text = extract_text_blocks(it.get("content"));
                        let mut calls = Vec::new();
                        if let Some(tcs) = it.get("tool_calls").and_then(Value::as_array) {
                            for tc in tcs {
                                let id = tc
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let func = tc.get("function");
                                let name = func
                                    .and_then(|f| f.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("bash")
                                    .to_string();
                                let args = func
                                    .and_then(|f| f.get("arguments"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("{}")
                                    .to_string();
                                calls.push((id, name, args));
                            }
                        }
                        if !text.is_empty() || !calls.is_empty() {
                            out.push(CanonicalItem::Assistant { text, calls });
                        }
                    }
                    "tool" => {
                        let id = it
                            .get("tool_call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let output = extract_text_blocks(it.get("content"));
                        out.push(CanonicalItem::ToolResult { id, output });
                    }
                    _ => {
                        let text = extract_text_blocks(it.get("content"));
                        if !text.is_empty() {
                            if text.starts_with("[harness]") {
                                out.push(CanonicalItem::Note(text));
                            } else {
                                out.push(CanonicalItem::User(text));
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn from_canonical(items: &[CanonicalItem], to: ProviderKind) -> Vec<Value> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < items.len() {
        match &items[i] {
            CanonicalItem::User(t) => out.push(to.user_message(t, &[])),
            CanonicalItem::Note(t) => out.push(to.note_message(t)),
            CanonicalItem::Assistant { text, calls } => match to {
                ProviderKind::OpenAiResponses => {
                    if !text.is_empty() {
                        out.push(serde_json::json!({
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": text }]
                        }));
                    }
                    for (id, name, args) in calls {
                        out.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": id,
                            "name": name,
                            "arguments": args
                        }));
                    }
                }
                ProviderKind::Anthropic => {
                    let mut blocks = Vec::new();
                    if !text.is_empty() {
                        blocks.push(serde_json::json!({ "type": "text", "text": text }));
                    }
                    for (id, name, args) in calls {
                        let input: Value =
                            serde_json::from_str(args).unwrap_or_else(|_| serde_json::json!({}));
                        blocks.push(serde_json::json!({
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": input
                        }));
                    }
                    if !blocks.is_empty() {
                        out.push(serde_json::json!({ "role": "assistant", "content": blocks }));
                    }
                }
                ProviderKind::OpenAiChat => {
                    let mut msg = serde_json::Map::new();
                    msg.insert("role".into(), serde_json::json!("assistant"));
                    msg.insert(
                        "content".into(),
                        if text.is_empty() {
                            Value::Null
                        } else {
                            serde_json::json!(text)
                        },
                    );
                    if !calls.is_empty() {
                        let tc: Vec<Value> = calls
                            .iter()
                            .map(|(id, name, args)| {
                                serde_json::json!({
                                    "id": id,
                                    "type": "function",
                                    "function": { "name": name, "arguments": args }
                                })
                            })
                            .collect();
                        msg.insert("tool_calls".into(), Value::Array(tc));
                    }
                    out.push(Value::Object(msg));
                }
            },
            CanonicalItem::ToolResult { .. } => {
                let mut batch = Vec::new();
                while let Some(CanonicalItem::ToolResult { id, output }) = items.get(i) {
                    batch.push((id.clone(), output.clone()));
                    i += 1;
                }
                to.append_tool_results(&mut out, &batch);
                continue;
            }
        }
        i += 1;
    }
    out
}

fn extract_text_blocks(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub fn model_cost_usd(model: &str, usage: &Usage) -> Option<f64> {
    let price = lookup_price(model)?;
    let plain_in = usage
        .input_tokens
        .saturating_sub(usage.cached_tokens)
        .saturating_sub(usage.cache_write_tokens);
    let cost = (plain_in as f64 * price.input
        + usage.cached_tokens as f64 * price.cached
        + usage.cache_write_tokens as f64 * price.cache_write
        + usage.output_tokens as f64 * price.output)
        / 1_000_000.0;
    Some(cost)
}

fn lookup_price(model: &str) -> Option<ModelPrice> {
    let slug = model
        .split('@')
        .next()
        .unwrap_or(model)
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .split(':')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let p = |input, cached, cache_write, output| ModelPrice {
        input,
        cached,
        cache_write,
        output,
    };
    match slug.as_str() {
        "gpt-6.2-astra" => Some(p(8.0, 0.40, 10.0, 40.0)),
        "gpt-6-astra" => Some(p(10.0, 1.0, 12.5, 50.0)),
        "gpt-6.2-sol" | "gpt-6.1-sol" => Some(p(2.0, 0.10, 2.5, 10.0)),
        "gpt-6-sol" => Some(p(2.0, 0.20, 2.5, 10.0)),
        "gpt-6-luna" => Some(p(0.10, 0.01, 0.125, 0.50)),
        "claude-opus-5-5" => Some(p(4.0, 0.20, 5.0, 20.0)),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" => {
            Some(p(5.0, 0.50, 6.25, 25.0))
        }
        "claude-sonnet-5-5" | "claude-sonnet-5" => Some(p(2.0, 0.20, 2.5, 10.0)),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" => Some(p(3.0, 0.30, 3.75, 15.0)),
        "claude-haiku-5-5" => Some(p(0.10, 0.01, 0.125, 0.50)),
        "gemini-4-neon" => Some(p(3.0, 0.15, 3.0, 15.0)),
        "gemini-4-carbon" | "gemini-4-argon" => Some(p(2.0, 0.10, 2.0, 10.0)),
        "gemini-4-hydrogen" => Some(p(1.5, 0.075, 1.5, 7.5)),
        "deepseek-v4-pro" => Some(p(0.66, 0.022, 0.66, 1.98)),
        "deepseek-v4.1-flash" | "deepseek-v4-flash" => Some(p(0.15, 0.003, 0.15, 0.60)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::SseParser;

    #[test]
    fn sse_parser_handles_chunk_splits_crlf_multiline_utf8_and_volume() {
        let mut p = SseParser::new();
        // Split a multi-byte UTF-8 char (🚀 = F0 9F 9A 80) across chunks with CRLF and comments.
        let raw = b": keepalive\r\nevent: delta\r\ndata: hello \xf0\x9f\x9a\x80\r\ndata: line2\r\n\r\ndata: trailing";
        let mut events = Vec::new();
        events.extend(p.push(&raw[..34]));
        events.extend(p.push(&raw[34..]));
        events.extend(p.finish());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0.as_deref(), Some("delta"));
        assert_eq!(events[0].1, "hello 🚀\nline2");
        assert_eq!(events[1].0, None);
        assert_eq!(events[1].1, "trailing");

        // 10,000 events in a single chunk must parse in O(N) time without quadratic shifting.
        let mut bulk = String::with_capacity(300_000);
        for i in 0..10_000 {
            bulk.push_str(&format!("event: tick\ndata: {{\"i\":{i}}}\n\n"));
        }
        let mut p2 = SseParser::new();
        let started = std::time::Instant::now();
        let parsed = p2.push(bulk.as_bytes());
        assert_eq!(parsed.len(), 10_000);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "10k SSE events took {:?}",
            started.elapsed()
        );
    }
}
