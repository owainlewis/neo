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
    if images.is_empty() {
        return json!({ "role": "user", "content": text });
    }
    let mut parts = vec![json!({ "type": "text", "text": text })];
    for img in images {
        parts.push(json!({
            "type": "image_url",
            "image_url": { "url": format!("data:{};base64,{}", img.mime, img.data_b64) }
        }));
    }
    json!({ "role": "user", "content": parts })
}

pub fn note_message(text: &str) -> Value {
    json!({ "role": "user", "content": text })
}

pub fn append_tool_results(items: &mut Vec<Value>, results: &[(String, String)]) {
    for (id, out) in results {
        items.push(json!({
            "role": "tool",
            "tool_call_id": id,
            "content": out
        }));
    }
}

pub fn repair_tool_pairs(items: &mut Vec<Value>, error_text: &str) -> usize {
    let mut known_calls = BTreeSet::new();
    for item in items.iter() {
        if let Some(calls) = item.get("tool_calls").and_then(Value::as_array) {
            for c in calls {
                if let Some(id) = c.get("id").and_then(Value::as_str) {
                    known_calls.insert(id.to_string());
                }
            }
        }
    }

    let before = items.len();
    items.retain(|item| {
        if item.get("role").and_then(Value::as_str) == Some("tool") {
            item.get("tool_call_id")
                .and_then(Value::as_str)
                .is_some_and(|id| known_calls.contains(id))
        } else {
            true
        }
    });
    let mut fixed = before - items.len();

    let mut answered = BTreeSet::new();
    for item in items.iter() {
        if item.get("role").and_then(Value::as_str) == Some("tool")
            && let Some(id) = item.get("tool_call_id").and_then(Value::as_str)
        {
            answered.insert(id.to_string());
        }
    }

    let mut i = 0;
    while i < items.len() {
        let missing_ids: Vec<String> = items[i]
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|c| c.get("id").and_then(Value::as_str))
                    .filter(|id| !answered.contains(*id))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        if !missing_ids.is_empty() {
            let mut insert_at = i + 1;
            while insert_at < items.len()
                && items[insert_at].get("role").and_then(Value::as_str) == Some("tool")
            {
                insert_at += 1;
            }
            for id in missing_ids {
                answered.insert(id.clone());
                items.insert(
                    insert_at,
                    json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "content": error_text
                    }),
                );
                insert_at += 1;
                fixed += 1;
            }
            i = insert_at;
            continue;
        }
        i += 1;
    }
    fixed
}

pub fn strip_reasoning(items: &mut [Value]) -> usize {
    let mut removed = 0;
    for item in items.iter_mut() {
        if let Some(obj) = item.as_object_mut()
            && obj.remove("reasoning_content").is_some()
        {
            removed += 1;
        }
    }
    removed
}

pub async fn send(
    client: &reqwest::Client,
    req: &SendRequest<'_>,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    cancel: &mut watch::Receiver<bool>,
) -> std::result::Result<(Value, ModelResponse), ApiError> {
    let tools: Vec<Value> = enabled_tool_specs(req.cfg)
        .into_iter()
        .map(|spec| {
            json!({
                "type": "function",
                "function": {
                    "name": spec["name"],
                    "description": spec["description"],
                    "parameters": spec["parameters"]
                }
            })
        })
        .collect();

    let mut messages = Vec::with_capacity(req.items.len() + 1);
    messages.push(json!({ "role": "system", "content": req.prompt }));
    messages.extend(req.items.iter().cloned());

    let mut body = json!({
        "model": req.cfg.model,
        "messages": messages,
        "tools": tools,
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    if let Some(max_out) = req.cfg.max_output_tokens
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("max_completion_tokens".into(), json!(max_out));
    }

    let url = format!(
        "{}/chat/completions",
        req.cfg.api_base.trim_end_matches('/')
    );
    let mut builder = client
        .post(&url)
        .header("Content-Type", "application/json")
        .timeout(Duration::from_secs(300))
        .json(&body);
    if let Some(tok) = req.token {
        builder = builder.header("Authorization", format!("Bearer {tok}"));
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
    let mut acc = ChatAcc::default();
    let mut stream = resp.bytes_stream();

    loop {
        let chunk = tokio::select! {
            next = stream.next() => next,
            _ = wait_cancel(cancel) => return Err(ApiError::cancelled()),
        };
        let Some(chunk) = chunk else { break };
        let bytes = chunk.map_err(|e| ApiError::network(format!("stream interrupted: {e}")))?;
        for (_, data) in parser.push(&bytes) {
            acc.handle(&data, on_delta)?;
        }
    }
    for (_, data) in parser.finish() {
        acc.handle(&data, on_delta)?;
    }
    if !acc.saw_done && acc.finish_reason.is_none() {
        return Err(ApiError::network(
            "stream interrupted before completion marker",
        ));
    }

    Ok((body, acc.into_response()))
}

#[derive(Default)]
struct ChatAcc {
    model: Option<String>,
    content: String,
    finish_reason: Option<String>,
    saw_done: bool,
    refusal: Option<String>,
    usage: Usage,
    calls: BTreeMap<u64, (String, String, String)>,
}

impl ChatAcc {
    fn handle(
        &mut self,
        data: &str,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> std::result::Result<(), ApiError> {
        if data.trim() == "[DONE]" {
            self.saw_done = true;
            return Ok(());
        }
        let Ok(val) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        if let Some(err) = val.get("error") {
            return Err(ApiError {
                status: 200,
                code: err
                    .get("code")
                    .and_then(Value::as_str)
                    .or_else(|| err.get("type").and_then(Value::as_str))
                    .map(ToString::to_string),
                body: serde_json::to_string(err).unwrap_or_else(|_| data.to_string()),
                retry_after_s: None,
                cancelled: false,
            });
        }
        if self.model.is_none() {
            self.model = val
                .get("model")
                .and_then(Value::as_str)
                .map(ToString::to_string);
        }
        if let Some(u) = val.get("usage") {
            self.usage.input_tokens = u
                .get("prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(self.usage.input_tokens);
            self.usage.cached_tokens = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(self.usage.cached_tokens);
            self.usage.output_tokens = u
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(self.usage.output_tokens);
        }
        if let Some(choice) = val
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        {
            if let Some(r) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finish_reason = Some(r.to_string());
            }
            if let Some(delta) = choice.get("delta") {
                if let Some(text) = delta.get("content").and_then(Value::as_str) {
                    self.content.push_str(text);
                    on_delta(StreamDelta::Text(text.to_string()));
                }
                if let Some(refusal) = delta.get("refusal").and_then(Value::as_str) {
                    self.refusal
                        .get_or_insert_with(String::new)
                        .push_str(refusal);
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                        let entry = self.calls.entry(idx).or_default();
                        if let Some(id) = tc.get("id").and_then(Value::as_str) {
                            entry.0.push_str(id);
                        }
                        if let Some(func) = tc.get("function") {
                            if let Some(name) = func.get("name").and_then(Value::as_str) {
                                entry.1.push_str(name);
                            }
                            if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                                entry.2.push_str(args);
                                on_delta(StreamDelta::ToolArgsDelta(args.len()));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn into_response(self) -> ModelResponse {
        let mut tool_calls = Vec::new();
        let mut tc_json = Vec::new();
        for (id, name, args) in self.calls.into_values() {
            let arguments = if args.is_empty() {
                "{}".to_string()
            } else {
                args
            };
            tc_json.push(json!({
                "id": id,
                "type": "function",
                "function": { "name": name, "arguments": arguments }
            }));
            tool_calls.push(ToolCall {
                id,
                name,
                arguments,
            });
        }

        let mut msg = serde_json::Map::new();
        msg.insert("role".into(), json!("assistant"));
        if !self.content.is_empty() {
            msg.insert("content".into(), json!(self.content));
        } else {
            msg.insert("content".into(), Value::Null);
        }
        if !tc_json.is_empty() {
            msg.insert("tool_calls".into(), Value::Array(tc_json));
        }
        let items = if self.content.is_empty() && tool_calls.is_empty() {
            Vec::new()
        } else {
            vec![Value::Object(msg)]
        };

        ModelResponse {
            items,
            tool_calls,
            reply_text: self.content,
            usage: self.usage,
            incomplete: self.finish_reason.as_deref() == Some("length"),
            refused: self.refusal,
            model: self.model,
            raw_summary: json!({ "finish_reason": self.finish_reason }),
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
