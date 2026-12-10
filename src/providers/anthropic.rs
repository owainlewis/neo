use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::providers::{
    ApiError, ModelResponse, SendRequest, SseParser, StreamDelta, ToolCall, Usage,
    enabled_tool_specs, parse_retry_after,
};
use crate::session::PendingImage;

pub fn user_message(text: &str, images: &[PendingImage]) -> Value {
    let mut content = vec![json!({ "type": "text", "text": text })];
    for img in images {
        content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": img.mime,
                "data": img.data_b64
            }
        }));
    }
    json!({ "role": "user", "content": content })
}

pub fn note_message(text: &str) -> Value {
    json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
}

pub fn append_tool_results(items: &mut Vec<Value>, results: &[(String, String)]) {
    if results.is_empty() {
        return;
    }
    let blocks: Vec<Value> = results
        .iter()
        .map(|(id, out)| {
            json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": out
            })
        })
        .collect();
    items.push(json!({ "role": "user", "content": blocks }));
}

pub fn repair_tool_pairs(items: &mut Vec<Value>, error_text: &str) -> usize {
    let mut known_calls = BTreeSet::new();
    for item in items.iter() {
        if let Some(arr) = item.get("content").and_then(Value::as_array) {
            for b in arr {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(id) = b.get("id").and_then(Value::as_str)
                {
                    known_calls.insert(id.to_string());
                }
            }
        }
    }

    let mut fixed = 0usize;
    let mut keep = Vec::with_capacity(items.len());
    for mut item in items.drain(..) {
        if let Some(arr) = item.get_mut("content").and_then(Value::as_array_mut) {
            let before = arr.len();
            arr.retain(|b| {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    b.get("tool_use_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| known_calls.contains(id))
                } else {
                    true
                }
            });
            fixed += before - arr.len();
            if arr.is_empty() && before > 0 {
                continue;
            }
        }
        keep.push(item);
    }
    *items = keep;

    let mut answered = BTreeSet::new();
    for item in items.iter() {
        if let Some(arr) = item.get("content").and_then(Value::as_array) {
            for b in arr {
                if b.get("type").and_then(Value::as_str) == Some("tool_result")
                    && let Some(id) = b.get("tool_use_id").and_then(Value::as_str)
                {
                    answered.insert(id.to_string());
                }
            }
        }
    }

    let mut i = 0;
    while i < items.len() {
        let missing_ids: Vec<String> = items[i]
            .get("content")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                    .filter_map(|b| b.get("id").and_then(Value::as_str))
                    .filter(|id| !answered.contains(*id))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        if !missing_ids.is_empty() {
            let mut synth_blocks = Vec::with_capacity(missing_ids.len());
            for id in missing_ids {
                answered.insert(id.clone());
                synth_blocks.push(json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": error_text
                }));
            }
            fixed += synth_blocks.len();

            // Anthropic requires tool_result blocks at the start of the immediately following user message.
            if let Some(next) = items.get_mut(i + 1)
                && next.get("role").and_then(Value::as_str) == Some("user")
                && let Some(arr) = next.get_mut("content").and_then(Value::as_array_mut)
            {
                let mut combined = synth_blocks;
                combined.append(arr);
                *arr = combined;
            } else {
                items.insert(i + 1, json!({ "role": "user", "content": synth_blocks }));
                i += 1;
            }
        }
        i += 1;
    }
    fixed
}

pub fn strip_reasoning(items: &mut [Value]) -> usize {
    let mut removed = 0;
    for item in items.iter_mut() {
        if let Some(arr) = item.get_mut("content").and_then(Value::as_array_mut) {
            let before = arr.len();
            arr.retain(|b| {
                !matches!(
                    b.get("type").and_then(Value::as_str),
                    Some("thinking" | "redacted_thinking")
                )
            });
            removed += before - arr.len();
        }
    }
    removed
}

fn prepare_messages(items: &[Value]) -> Vec<Value> {
    // Merge consecutive same-role messages and place an ephemeral cache breakpoint on the last user/tool block.
    let mut merged: Vec<Value> = Vec::new();
    for item in items {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
        let blocks = match item.get("content") {
            Some(Value::Array(arr)) => arr.clone(),
            Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
            _ => continue,
        };
        if blocks.is_empty() {
            continue;
        }
        let same_prev = merged
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some(role);
        if same_prev
            && let Some(last) = merged.last_mut()
            && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
        {
            arr.extend(blocks);
        } else {
            merged.push(json!({ "role": role, "content": blocks }));
        }
    }
    if let Some(last) = merged.last_mut()
        && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
        && let Some(block) = arr.last_mut()
        && let Some(obj) = block.as_object_mut()
    {
        obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
    }
    merged
}

pub async fn send(
    client: &reqwest::Client,
    req: &SendRequest<'_>,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    cancel: &mut watch::Receiver<bool>,
) -> std::result::Result<(Value, ModelResponse), ApiError> {
    let specs = enabled_tool_specs(req.cfg);
    let last_idx = specs.len().saturating_sub(1);
    let tools: Vec<Value> = specs
        .into_iter()
        .enumerate()
        .map(|(i, spec)| {
            let mut t = json!({
                "name": spec["name"],
                "description": spec["description"],
                "input_schema": spec["parameters"]
            });
            if i == last_idx
                && let Some(obj) = t.as_object_mut()
            {
                obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
            }
            t
        })
        .collect();
    let max_tokens = req.cfg.max_output_tokens.unwrap_or(16_384);
    let body = json!({
        "model": req.cfg.model,
        "max_tokens": max_tokens,
        "system": [{ "type": "text", "text": req.prompt, "cache_control": { "type": "ephemeral" } }],
        "tools": tools,
        "messages": prepare_messages(req.items),
        "stream": true
    });

    let url = format!("{}/v1/messages", req.cfg.api_base.trim_end_matches('/'));
    let mut builder = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .timeout(Duration::from_secs(300))
        .json(&body);
    if let Some(tok) = req.token {
        builder = builder.header("x-api-key", tok);
    }

    let resp = tokio::select! {
        res = builder.send() => res.map_err(|e| ApiError::network(e.to_string()))?,
        _ = wait_cancel(cancel) => return Err(ApiError::cancelled()),
    };

    let status = resp.status();
    let retry_after = parse_retry_after(resp.headers());
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(ApiError::http(status.as_u16(), text, retry_after));
    }

    let mut parser = SseParser::new();
    let mut acc = AnthropicAcc::default();
    let mut stream = resp.bytes_stream();

    loop {
        let chunk = tokio::select! {
            next = stream.next() => next,
            _ = wait_cancel(cancel) => return Err(ApiError::cancelled()),
        };
        let Some(chunk) = chunk else { break };
        let bytes = chunk.map_err(|e| ApiError::network(format!("stream interrupted: {e}")))?;
        for (ev, data) in parser.push(&bytes) {
            acc.handle(ev.as_deref(), &data, on_delta)?;
        }
    }
    for (ev, data) in parser.finish() {
        acc.handle(ev.as_deref(), &data, on_delta)?;
    }
    if !acc.message_stopped && acc.stop_reason.is_none() {
        return Err(ApiError::network(
            "stream interrupted before message_stop event",
        ));
    }

    Ok((body, acc.into_response()))
}

#[derive(Default)]
struct AnthropicAcc {
    model: Option<String>,
    stop_reason: Option<String>,
    message_stopped: bool,
    usage: Usage,
    blocks: BTreeMap<u64, BlockState>,
}

struct BlockState {
    kind: String,
    text: String,
    thinking: String,
    signature: String,
    tool_id: String,
    tool_name: String,
    tool_json: String,
}

impl AnthropicAcc {
    fn handle(
        &mut self,
        event: Option<&str>,
        data: &str,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> std::result::Result<(), ApiError> {
        let Ok(val) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        let kind = val
            .get("type")
            .and_then(Value::as_str)
            .or(event)
            .unwrap_or("");
        match kind {
            "message_start" => {
                if let Some(msg) = val.get("message") {
                    self.model = msg
                        .get("model")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    if let Some(u) = msg.get("usage") {
                        let base = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                        let read = u
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let write = u
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        self.usage.input_tokens = base + read + write;
                        self.usage.cached_tokens = read;
                        self.usage.cache_write_tokens = write;
                    }
                }
            }
            "content_block_start" => {
                let idx = val.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(b) = val.get("content_block") {
                    let btype = b.get("type").and_then(Value::as_str).unwrap_or("text");
                    self.blocks.insert(
                        idx,
                        BlockState {
                            kind: btype.to_string(),
                            text: b
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            thinking: b
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            signature: String::new(),
                            tool_id: b
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            tool_name: b
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            tool_json: String::new(),
                        },
                    );
                }
            }
            "content_block_delta" => {
                let idx = val.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(delta) = val.get("delta")
                    && let Some(st) = self.blocks.get_mut(&idx)
                {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                st.text.push_str(t);
                                on_delta(StreamDelta::Text(t.to_string()));
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(j) = delta.get("partial_json").and_then(Value::as_str) {
                                st.tool_json.push_str(j);
                                on_delta(StreamDelta::ToolArgsDelta(j.len()));
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                st.thinking.push_str(t);
                                on_delta(StreamDelta::ReasoningDelta(t.to_string()));
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(s) = delta.get("signature").and_then(Value::as_str) {
                                st.signature.push_str(s);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(r) = val
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(r.to_string());
                }
                if let Some(out) = val
                    .get("usage")
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                {
                    self.usage.output_tokens = out;
                }
            }
            "message_stop" => {
                self.message_stopped = true;
            }
            "error" => {
                let err = val.get("error").unwrap_or(&val);
                return Err(ApiError {
                    status: 200,
                    code: err
                        .get("type")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    body: serde_json::to_string(err).unwrap_or_else(|_| data.to_string()),
                    retry_after_s: None,
                    cancelled: false,
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn into_response(self) -> ModelResponse {
        let mut content = Vec::new();
        let mut tool_calls = Vec::new();
        let mut reply_parts = Vec::new();

        for st in self.blocks.into_values() {
            match st.kind.as_str() {
                "text" => {
                    if !st.text.is_empty() {
                        reply_parts.push(st.text.clone());
                        content.push(json!({ "type": "text", "text": st.text }));
                    }
                }
                "thinking" => {
                    content.push(json!({
                        "type": "thinking",
                        "thinking": st.thinking,
                        "signature": st.signature
                    }));
                }
                "tool_use" => {
                    let parsed_input: Value =
                        serde_json::from_str(&st.tool_json).unwrap_or_else(|_| json!({}));
                    content.push(json!({
                        "type": "tool_use",
                        "id": st.tool_id,
                        "name": st.tool_name,
                        "input": parsed_input
                    }));
                    tool_calls.push(ToolCall {
                        id: st.tool_id,
                        name: st.tool_name,
                        arguments: if st.tool_json.is_empty() {
                            "{}".to_string()
                        } else {
                            st.tool_json
                        },
                    });
                }
                _ => {}
            }
        }

        let items = if content.is_empty() {
            Vec::new()
        } else {
            vec![json!({ "role": "assistant", "content": content })]
        };
        let refused = (self.stop_reason.as_deref() == Some("refusal"))
            .then(|| "model refused turn".to_string());
        ModelResponse {
            items,
            tool_calls,
            reply_text: reply_parts.join("\n"),
            usage: self.usage,
            incomplete: self.stop_reason.as_deref() == Some("max_tokens"),
            refused,
            model: self.model,
            raw_summary: json!({ "stop_reason": self.stop_reason }),
        }
    }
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
