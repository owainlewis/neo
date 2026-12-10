use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::auth::CredentialKind;
use crate::providers::{
    ApiError, ModelResponse, SendRequest, SseParser, StreamDelta, ToolCall, Usage,
    enabled_tool_specs, parse_retry_after,
};
use crate::session::PendingImage;

pub fn user_message(text: &str, images: &[PendingImage]) -> Value {
    let mut content = vec![json!({ "type": "input_text", "text": text })];
    for img in images {
        content.push(json!({
            "type": "input_image",
            "image_url": format!("data:{};base64,{}", img.mime, img.data_b64),
            "detail": "auto"
        }));
    }
    json!({ "type": "message", "role": "user", "content": content })
}

pub fn note_message(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "developer",
        "content": [{ "type": "input_text", "text": text }]
    })
}

pub fn append_tool_results(items: &mut Vec<Value>, results: &[(String, String)]) {
    for (call_id, output) in results {
        items.push(json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output
        }));
    }
}

pub fn repair_tool_pairs(items: &mut Vec<Value>, error_text: &str) -> usize {
    let mut known_calls = std::collections::BTreeSet::new();
    for item in items.iter() {
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && let Some(id) = item.get("call_id").and_then(Value::as_str)
        {
            known_calls.insert(id.to_string());
        }
    }

    let before = items.len();
    items.retain(|item| {
        if item.get("type").and_then(Value::as_str) == Some("function_call_output") {
            item.get("call_id")
                .and_then(Value::as_str)
                .is_some_and(|id| known_calls.contains(id))
        } else {
            true
        }
    });
    let mut fixed = before - items.len();

    let mut answered = std::collections::BTreeSet::new();
    for item in items.iter() {
        if item.get("type").and_then(Value::as_str) == Some("function_call_output")
            && let Some(id) = item.get("call_id").and_then(Value::as_str)
        {
            answered.insert(id.to_string());
        }
    }

    let mut i = 0;
    while i < items.len() {
        if items[i].get("type").and_then(Value::as_str) == Some("function_call")
            && let Some(id) = items[i]
                .get("call_id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
            && !answered.contains(&id)
        {
            answered.insert(id.clone());
            items.insert(
                i + 1,
                json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": error_text
                }),
            );
            fixed += 1;
            i += 2;
            continue;
        }
        i += 1;
    }
    fixed
}

pub fn strip_reasoning(items: &mut Vec<Value>) -> usize {
    let before = items.len();
    items.retain(|it| it.get("type").and_then(Value::as_str) != Some("reasoning"));
    before - items.len()
}

fn prepare_input_items(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "reasoning" && obj.get("encrypted_content").is_none() {
            continue;
        }
        if matches!(kind, "message" | "reasoning" | "function_call") && obj.contains_key("id") {
            let mut cloned = obj.clone();
            cloned.remove("id");
            out.push(Value::Object(cloned));
        } else {
            out.push(item.clone());
        }
    }
    out
}

pub async fn send(
    client: &reqwest::Client,
    req: &SendRequest<'_>,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    cancel: &mut watch::Receiver<bool>,
) -> std::result::Result<(Value, ModelResponse), ApiError> {
    let is_plan = *req.cred_kind == CredentialKind::ChatGpt;
    let mut body = json!({
        "model": req.cfg.model,
        "instructions": req.prompt,
        "input": prepare_input_items(req.items),
        "tools": enabled_tool_specs(req.cfg),
        "parallel_tool_calls": true,
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "stream": true,
        "prompt_cache_key": req.session_id
    });
    if let Some(effort) = &req.cfg.reasoning_effort
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert(
            "reasoning".into(),
            json!({ "effort": effort, "summary": "auto" }),
        );
    }
    if let Some(max_out) = req.cfg.max_output_tokens
        && !is_plan
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("max_output_tokens".into(), json!(max_out));
    }

    let url = format!("{}/responses", req.cfg.api_base.trim_end_matches('/'));
    let mut builder = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("session_id", req.session_id)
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
    let mut output_by_idx: BTreeMap<u64, Value> = BTreeMap::new();
    let mut final_resp: Option<Value> = None;
    let mut stream = resp.bytes_stream();

    loop {
        let chunk = tokio::select! {
            next = stream.next() => next,
            _ = wait_cancel(cancel) => return Err(ApiError::cancelled()),
        };
        let Some(chunk) = chunk else { break };
        let bytes = chunk.map_err(|e| ApiError::network(format!("stream interrupted: {e}")))?;
        for (ev, data) in parser.push(&bytes) {
            handle_event(
                ev.as_deref(),
                &data,
                &mut output_by_idx,
                &mut final_resp,
                on_delta,
            )?;
        }
    }
    for (ev, data) in parser.finish() {
        handle_event(
            ev.as_deref(),
            &data,
            &mut output_by_idx,
            &mut final_resp,
            on_delta,
        )?;
    }

    let mut final_obj = final_resp
        .ok_or_else(|| ApiError::network("stream ended before response.completed event"))?;
    if !output_by_idx.is_empty()
        && let Some(map) = final_obj.as_object_mut()
    {
        map.insert(
            "output".into(),
            Value::Array(output_by_idx.into_values().collect()),
        );
    }

    let parsed = digest_response(&final_obj);
    Ok((body, parsed))
}

fn handle_event(
    event: Option<&str>,
    data: &str,
    output_by_idx: &mut BTreeMap<u64, Value>,
    final_resp: &mut Option<Value>,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> std::result::Result<(), ApiError> {
    if data.trim() == "[DONE]" {
        return Ok(());
    }
    let Ok(val) = serde_json::from_str::<Value>(data) else {
        return Ok(());
    };
    let kind = val
        .get("type")
        .and_then(Value::as_str)
        .or(event)
        .unwrap_or("");
    match kind {
        "response.output_text.delta" => {
            if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                on_delta(StreamDelta::Text(delta.to_string()));
            }
        }
        "response.reasoning_summary_text.delta" => {
            if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                on_delta(StreamDelta::ReasoningDelta(delta.to_string()));
            }
        }
        "response.function_call_arguments.delta" => {
            if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                on_delta(StreamDelta::ToolArgsDelta(delta.len()));
            }
        }
        "response.output_item.done" => {
            if let Some(item) = val.get("item") {
                let idx = val
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(output_by_idx.len() as u64);
                output_by_idx.insert(idx, item.clone());
            }
        }
        "response.completed" | "response.incomplete" => {
            if let Some(r) = val.get("response") {
                *final_resp = Some(r.clone());
            }
        }
        "response.failed" | "error" => {
            let err_val = val
                .get("response")
                .and_then(|r| r.get("error"))
                .or_else(|| val.get("error"))
                .unwrap_or(&val);
            let body = serde_json::to_string(err_val).unwrap_or_else(|_| data.to_string());
            let code = err_val
                .get("code")
                .and_then(Value::as_str)
                .or_else(|| err_val.get("type").and_then(Value::as_str))
                .map(ToString::to_string);
            let status = if code.as_deref() == Some("subscription_sharing_usage_limit_exceeded") {
                429
            } else {
                200
            };
            return Err(ApiError {
                status,
                code,
                body,
                retry_after_s: None,
                cancelled: false,
            });
        }
        _ => {}
    }
    Ok(())
}

fn digest_response(resp: &Value) -> ModelResponse {
    let output = resp
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut items = Vec::new();
    let mut tool_calls = Vec::new();
    let mut reply_parts = Vec::new();
    let mut refused = None;

    for item in output {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "reasoning" => items.push(item),
            "function_call" => {
                let id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}")
                    .to_string();
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                });
                items.push(item);
            }
            "message" => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for p in parts {
                        match p.get("type").and_then(Value::as_str) {
                            Some("output_text") => {
                                if let Some(t) = p.get("text").and_then(Value::as_str) {
                                    reply_parts.push(t.to_string());
                                }
                            }
                            Some("refusal") => {
                                refused = Some(
                                    p.get("refusal")
                                        .and_then(Value::as_str)
                                        .unwrap_or("safety refusal")
                                        .to_string(),
                                );
                            }
                            _ => {}
                        }
                    }
                }
                items.push(item);
            }
            _ => {}
        }
    }

    let u = resp.get("usage");
    let usage = Usage {
        input_tokens: u
            .and_then(|x| x.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cached_tokens: u
            .and_then(|x| x.get("input_tokens_details"))
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write_tokens: 0,
        output_tokens: u
            .and_then(|x| x.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        reasoning_tokens: u
            .and_then(|x| x.get("output_tokens_details"))
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    };

    ModelResponse {
        items,
        tool_calls,
        reply_text: reply_parts.join("\n"),
        usage,
        incomplete: resp.get("status").and_then(Value::as_str) == Some("incomplete"),
        refused,
        model: resp
            .get("model")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        raw_summary: resp.clone(),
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
