use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::agent::{Agent, AgentEvent};
use crate::session::{Config, is_trusted_dir, new_session_dir};
use crate::{NeoError, Result, VERSION};

struct SessionEntry {
    agent: Arc<Mutex<Agent>>,
    cancel_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
}

pub async fn run_stdio(home: PathBuf, base_cfg: Config) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut sessions: BTreeMap<String, SessionEntry> = BTreeMap::new();
    let mut tasks: JoinSet<()> = JoinSet::new();

    while let Some(line) = lines.next_line().await? {
        while tasks.try_join_next().is_some() {}
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_rpc(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": { "name": "neo", "version": VERSION },
                            "agentCapabilities": { "loadSession": false }
                        }
                    }))?;
                }
            }
            "session/new" => {
                let Some(id) = id else { continue };
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| base_cfg.workdir.clone());
                let mut cfg = base_cfg.clone();
                cfg.workdir = cwd;
                match new_session_dir(&home).and_then(|sdir| Agent::open(home.clone(), sdir, cfg)) {
                    Ok(agent) => {
                        let sid = agent.meta.session_id.clone();
                        sessions.insert(
                            sid.clone(),
                            SessionEntry {
                                agent: Arc::new(Mutex::new(agent)),
                                cancel_tx: Arc::new(Mutex::new(None)),
                            },
                        );
                        write_rpc(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "sessionId": sid }
                        }))?;
                    }
                    Err(err) => {
                        write_error(&id, -32000, &err.to_string())?;
                    }
                }
            }
            "session/cancel" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(entry) = sessions.get(sid)
                    && let Some(tx) = entry.cancel_tx.lock().await.as_ref()
                {
                    let _ = tx.send(true);
                }
                if let Some(id) = id {
                    write_rpc(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))?;
                }
            }
            "session/prompt" => {
                let Some(id) = id else { continue };
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some(entry) = sessions.get(sid) else {
                    write_error(&id, -32602, "unknown sessionId")?;
                    continue;
                };
                let text = extract_prompt_text(params.get("prompt"));
                if text.trim().is_empty() {
                    write_error(&id, -32602, "prompt is empty")?;
                    continue;
                }
                let agent_arc = Arc::clone(&entry.agent);
                let cancel_slot = Arc::clone(&entry.cancel_tx);
                let home_clone = home.clone();
                let sid_owned = sid.to_string();

                let (tx, mut rx) = watch::channel(false);
                {
                    let mut slot = cancel_slot.lock().await;
                    if slot.is_some() {
                        write_error(&id, -32002, "session already has a prompt in progress")?;
                        continue;
                    }
                    *slot = Some(tx);
                }

                // Run prompt in a tracked task so stdin continues accepting `session/cancel`
                // and half-closed clients still receive in-flight completions on EOF.
                tasks.spawn(async move {
                    let mut agent = agent_arc.lock().await;
                    let trusted = is_trusted_dir(&home_clone, &agent.cfg.workdir);
                    let mut active_tool: Option<String> = None;
                    let mut saw_text_delta = false;

                    let mut on_event = |ev: AgentEvent| match ev {
                        AgentEvent::TextDelta(t) => {
                            saw_text_delta = true;
                            let _ = write_update(
                                &sid_owned,
                                json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": t }
                                }),
                            );
                        }
                        AgentEvent::ToolStart {
                            description,
                            command,
                            ..
                        } => {
                            let tid = Uuid::new_v4().simple().to_string();
                            active_tool = Some(tid.clone());
                            let _ = write_update(
                                &sid_owned,
                                json!({
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": tid,
                                    "title": description,
                                    "kind": "execute",
                                    "status": "in_progress",
                                    "rawInput": { "command": command }
                                }),
                            );
                        }
                        AgentEvent::ToolEnd {
                            exit_code,
                            killed,
                            preview,
                            ..
                        } => {
                            if let Some(tid) = active_tool.take() {
                                let status = if killed || exit_code != 0 {
                                    "failed"
                                } else {
                                    "completed"
                                };
                                let _ = write_update(
                                    &sid_owned,
                                    json!({
                                        "sessionUpdate": "tool_call_update",
                                        "toolCallId": tid,
                                        "status": status,
                                        "content": [{ "type": "content", "content": { "type": "text", "text": preview } }]
                                    }),
                                );
                            }
                        }
                        AgentEvent::SubagentStart {
                            id: sub_id,
                            description,
                        } => {
                            let _ = write_update(
                                &sid_owned,
                                json!({
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": format!("sub_{sub_id}"),
                                    "title": format!("subagent: {description}"),
                                    "kind": "other",
                                    "status": "in_progress"
                                }),
                            );
                        }
                        AgentEvent::SubagentEnd {
                            id: sub_id,
                            turns,
                            duration_s,
                            ok,
                            ..
                        } => {
                            let _ = write_update(
                                &sid_owned,
                                json!({
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": format!("sub_{sub_id}"),
                                    "status": if ok { "completed" } else { "failed" },
                                    "content": [{ "type": "content", "content": { "type": "text", "text": format!("{turns} turns in {duration_s:.1}s") } }]
                                }),
                            );
                        }
                        _ => {}
                    };

                    let res = agent
                        .submit(&text, trusted, &[], &mut on_event, &mut rx)
                        .await;
                    *cancel_slot.lock().await = None;
                    match res {
                        Ok(turn) => {
                            if !saw_text_delta && !turn.reply.is_empty() {
                                let _ = write_update(
                                    &sid_owned,
                                    json!({
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": turn.reply }
                                    }),
                                );
                            }
                            let stop = map_stop_reason(&turn.status);
                            let _ = write_rpc(&json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "stopReason": stop }
                            }));
                        }
                        Err(NeoError::Cancelled) => {
                            let _ = write_rpc(&json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "stopReason": "cancelled" }
                            }));
                        }
                        Err(err) => {
                            let _ = write_error(&id, -32000, &err.to_string());
                        }
                    }
                });
            }
            _ => {
                if let Some(id) = id {
                    write_error(&id, -32601, &format!("method not found: {method}"))?;
                }
            }
        }
    }
    while tasks.join_next().await.is_some() {}
    Ok(())
}

fn map_stop_reason(status: &str) -> &'static str {
    match status {
        "done" => "end_turn",
        "stopped_max_turns" => "max_turn_requests",
        "stopped_refusal" => "refusal",
        "stopped_max_cost" | "stopped_usage_limit" => "max_tokens",
        _ => "cancelled",
    }
}

fn extract_prompt_text(prompt: Option<&Value>) -> String {
    let Some(arr) = prompt.and_then(Value::as_array) else {
        return String::new();
    };
    arr.iter()
        .filter_map(|b| {
            if b.get("type").and_then(Value::as_str) == Some("text") {
                b.get("text")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn write_update(sid: &str, update: Value) -> Result<()> {
    write_rpc(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": sid, "update": update }
    }))
}

fn write_error(id: &Value, code: i32, message: &str) -> Result<()> {
    write_rpc(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    }))
}

fn write_rpc(val: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, val)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
