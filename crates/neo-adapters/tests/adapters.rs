#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::time::Duration;

use neo_adapters::{AcpClient, CodexClient, SessionStartOptions, rpc::RpcClient, spawn_session};
use neo_protocol::{
    HarnessProtocol, HarnessSpec, ModelInfo, ThreadEvent, ThreadStatus, ToolCallStatus,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::mpsc;

fn test_opts(resume: Option<&str>, model: Option<&str>) -> SessionStartOptions {
    SessionStartOptions {
        thread_id: "test-thread-1".to_string(),
        cwd: PathBuf::from("/tmp"),
        model: model.map(String::from),
        resume_session_id: resume.map(String::from),
    }
}

async fn read_json_line(reader: &mut BufReader<tokio::io::ReadHalf<DuplexStream>>) -> Value {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out reading JSON-RPC line")
        .expect("failed reading JSON-RPC line");
    assert!(n > 0, "unexpected EOF while waiting for JSON-RPC line");
    serde_json::from_str(line.trim()).expect("invalid JSON from client")
}

async fn write_json_line(writer: &mut tokio::io::WriteHalf<DuplexStream>, msg: &Value) {
    let line = format!("{}\n", serde_json::to_string(msg).unwrap());
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn recv_event(rx: &mut mpsc::UnboundedReceiver<ThreadEvent>) -> ThreadEvent {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for ThreadEvent")
        .expect("event channel closed unexpectedly")
}

async fn collect_until<F>(
    rx: &mut mpsc::UnboundedReceiver<ThreadEvent>,
    predicate: F,
) -> Vec<ThreadEvent>
where
    F: Fn(&ThreadEvent) -> bool,
{
    let mut events = Vec::new();
    loop {
        let ev = recv_event(rx).await;
        let done = predicate(&ev);
        events.push(ev);
        if done {
            return events;
        }
    }
}

#[tokio::test]
async fn acp_handshake_streaming_tools_usage_and_title() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);

        // 1. initialize
        let init_req = read_json_line(&mut reader).await;
        assert_eq!(init_req["method"], "initialize");
        assert_eq!(init_req["params"]["protocolVersion"], 1);
        assert_eq!(init_req["params"]["clientInfo"]["name"], "neo");
        write_json_line(
            &mut server_write,
            &json!({
                "jsonrpc": "2.0",
                "id": init_req["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {}
                }
            }),
        )
        .await;

        // 2. session/new
        let new_req = read_json_line(&mut reader).await;
        assert_eq!(new_req["method"], "session/new");
        assert_eq!(new_req["params"]["cwd"], "/tmp");
        assert_eq!(new_req["params"]["mcpServers"], json!([]));
        write_json_line(
            &mut server_write,
            &json!({
                "jsonrpc": "2.0",
                "id": new_req["id"],
                "result": {
                    "sessionId": "acp-sess-42",
                    "models": {
                        "currentModelId": "claude-sonnet-4",
                        "availableModels": [
                            { "modelId": "claude-sonnet-4", "name": "Claude Sonnet 4" },
                            { "modelId": "gemini-2.5-pro", "name": "Gemini 2.5 Pro" }
                        ]
                    }
                }
            }),
        )
        .await;

        // 3. session/prompt
        let prompt_req = read_json_line(&mut reader).await;
        assert_eq!(prompt_req["method"], "session/prompt");
        assert_eq!(prompt_req["params"]["sessionId"], "acp-sess-42");
        assert_eq!(prompt_req["params"]["prompt"][0]["text"], "Fix tests");

        // Stream thought, text, tool call, tool update (with diff), title, usage
        for notif in [
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "acp-sess-42",
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "Checking files..." }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "acp-sess-42",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-1",
                        "title": "Edit main.rs"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "acp-sess-42",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-1",
                        "title": "Edit main.rs",
                        "status": "completed",
                        "content": [
                            { "type": "content", "content": { "type": "text", "text": "Applied patch" } },
                            { "type": "diff", "path": "src/main.rs", "oldText": "old()", "newText": "new()" }
                        ]
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "acp-sess-42",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "All tests pass." }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "acp-sess-42",
                    "update": {
                        "sessionUpdate": "session_info_update",
                        "title": "Fix unit tests"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "acp-sess-42",
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 1200,
                        "size": 200000
                    }
                }
            }),
        ] {
            write_json_line(&mut server_write, &notif).await;
        }

        // Complete session/prompt
        write_json_line(
            &mut server_write,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt_req["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {
                        "inputTokens": 900,
                        "outputTokens": 300,
                        "totalTokens": 1200
                    }
                }
            }),
        )
        .await;
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = AcpClient::connect_io(client_read, client_write, test_opts(None, None), tx)
        .await
        .unwrap();

    assert_eq!(handle.remote_session_id.as_deref(), Some("acp-sess-42"));
    assert_eq!(handle.active_model.as_deref(), Some("claude-sonnet-4"));
    assert_eq!(
        handle.initial_models,
        vec![
            ModelInfo {
                id: "claude-sonnet-4".to_string(),
                name: "Claude Sonnet 4".to_string(),
            },
            ModelInfo {
                id: "gemini-2.5-pro".to_string(),
                name: "Gemini 2.5 Pro".to_string(),
            },
        ]
    );

    handle
        .session
        .send_prompt("Fix tests".to_string())
        .await
        .unwrap();

    let events = collect_until(&mut rx, |ev| {
        matches!(
            ev,
            ThreadEvent::StatusChanged {
                status: ThreadStatus::Idle
            }
        )
    })
    .await;

    assert!(events.contains(&ThreadEvent::TurnStarted));
    assert!(events.contains(&ThreadEvent::ThinkingDelta {
        text: "Checking files...".to_string()
    }));
    assert!(events.contains(&ThreadEvent::ToolStart {
        call_id: "tc-1".to_string(),
        title: "Edit main.rs".to_string()
    }));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ThreadEvent::ToolUpdate {
            call_id,
            status: ToolCallStatus::Completed,
            output: Some(out),
            diff: Some(diff),
            ..
        } if call_id == "tc-1" && out == "Applied patch" && diff.contains("src/main.rs")
    )));
    assert!(events.contains(&ThreadEvent::TextDelta {
        text: "All tests pass.".to_string()
    }));
    assert!(events.contains(&ThreadEvent::TitleUpdated {
        title: "Fix unit tests".to_string()
    }));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ThreadEvent::UsageUpdated { usage }
            if usage.total_tokens == 1200 && usage.context_window == Some(200_000)
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ThreadEvent::UsageUpdated { usage }
            if usage.input_tokens == 900 && usage.output_tokens == 300
    )));
    assert!(events.contains(&ThreadEvent::TurnDone {
        stop_reason: "end_turn".to_string()
    }));

    handle.session.shutdown().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn acp_bidirectional_permission_allow_and_deny_without_deadlock() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);

        let init_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({ "jsonrpc": "2.0", "id": init_req["id"], "result": { "protocolVersion": 1 } }),
        )
        .await;

        let new_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({ "jsonrpc": "2.0", "id": new_req["id"], "result": { "sessionId": "acp-perm-sess" } }),
        )
        .await;

        // Receive session/prompt and keep it IN FLIGHT while sending two permission requests!
        let prompt_req = read_json_line(&mut reader).await;
        assert_eq!(prompt_req["method"], "session/prompt");

        // Permission 1: allow
        write_json_line(
            &mut server_write,
            &json!({
                "jsonrpc": "2.0",
                "id": "srv-req-1",
                "method": "session/request_permission",
                "params": {
                    "sessionId": "acp-perm-sess",
                    "toolCall": {
                        "toolCallId": "tc-run",
                        "title": "Run cargo test",
                        "kind": "execute",
                        "rawInput": { "command": "cargo test" }
                    },
                    "options": [
                        { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                        { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
                    ]
                }
            }),
        )
        .await;

        let perm_resp_1 = read_json_line(&mut reader).await;
        assert_eq!(perm_resp_1["id"], "srv-req-1");
        assert_eq!(
            perm_resp_1["result"],
            json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } })
        );

        // Permission 2: deny with no reject option -> outcome "cancelled"
        write_json_line(
            &mut server_write,
            &json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "acp-perm-sess",
                    "toolCall": {
                        "toolCallId": "tc-rm",
                        "title": "Delete temp dir",
                        "kind": "delete"
                    },
                    "options": [
                        { "optionId": "allow_always", "name": "Allow", "kind": "allow_always" }
                    ]
                }
            }),
        )
        .await;

        let perm_resp_2 = read_json_line(&mut reader).await;
        assert_eq!(perm_resp_2["id"], 99);
        assert_eq!(
            perm_resp_2["result"],
            json!({ "outcome": { "outcome": "cancelled" } })
        );

        // Now resolve the in-flight session/prompt!
        write_json_line(
            &mut server_write,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt_req["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = AcpClient::connect_io(client_read, client_write, test_opts(None, None), tx)
        .await
        .unwrap();

    handle
        .session
        .send_prompt("Run tests".to_string())
        .await
        .unwrap();

    // Wait for first permission request
    let events1 = collect_until(&mut rx, |ev| {
        matches!(ev, ThreadEvent::PermissionRequested { .. })
    })
    .await;
    let perm1 = events1
        .iter()
        .find_map(|ev| match ev {
            ThreadEvent::PermissionRequested { request } => Some(request.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(perm1.title, "Run cargo test");
    assert_eq!(perm1.detail, "cargo test");
    assert_eq!(perm1.options.len(), 2);

    // Approve first permission while session/prompt is in flight
    handle
        .session
        .respond_permission(perm1.id.clone(), true, None)
        .await
        .unwrap();

    // Wait for second permission request
    let events2 = collect_until(&mut rx, |ev| {
        matches!(ev, ThreadEvent::PermissionRequested { .. })
    })
    .await;
    let perm2 = events2
        .iter()
        .find_map(|ev| match ev {
            ThreadEvent::PermissionRequested { request } => Some(request.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(perm2.title, "Delete temp dir");

    // Deny second permission
    handle
        .session
        .respond_permission(perm2.id.clone(), false, None)
        .await
        .unwrap();

    let final_events = collect_until(&mut rx, |ev| {
        matches!(
            ev,
            ThreadEvent::StatusChanged {
                status: ThreadStatus::Idle
            }
        )
    })
    .await;

    assert!(final_events.contains(&ThreadEvent::PermissionResolved {
        permission_id: perm2.id,
        allowed: false
    }));
    assert!(final_events.contains(&ThreadEvent::TurnDone {
        stop_reason: "end_turn".to_string()
    }));

    handle.session.shutdown().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn acp_cancel_set_model_and_resume_fallback() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);

        let init_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({ "jsonrpc": "2.0", "id": init_req["id"], "result": { "protocolVersion": 1 } }),
        )
        .await;

        // session/load fails -> client falls back to session/new
        let load_req = read_json_line(&mut reader).await;
        assert_eq!(load_req["method"], "session/load");
        assert_eq!(load_req["params"]["sessionId"], "stale-session");
        write_json_line(
            &mut server_write,
            &json!({
                "jsonrpc": "2.0",
                "id": load_req["id"],
                "error": { "code": -32000, "message": "session not found" }
            }),
        )
        .await;

        let new_req = read_json_line(&mut reader).await;
        assert_eq!(new_req["method"], "session/new");
        write_json_line(
            &mut server_write,
            &json!({
                "jsonrpc": "2.0",
                "id": new_req["id"],
                "result": {
                    "sessionId": "fresh-session",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [
                            { "modelId": "model-a", "name": "Model A" },
                            { "modelId": "model-b", "name": "Model B" }
                        ]
                    }
                }
            }),
        )
        .await;

        // session/cancel notification
        let cancel_notif = read_json_line(&mut reader).await;
        assert_eq!(cancel_notif["method"], "session/cancel");
        assert!(cancel_notif.get("id").is_none());
        assert_eq!(cancel_notif["params"]["sessionId"], "fresh-session");

        // session/set_model request
        let set_model_req = read_json_line(&mut reader).await;
        assert_eq!(set_model_req["method"], "session/set_model");
        assert_eq!(set_model_req["params"]["sessionId"], "fresh-session");
        assert_eq!(set_model_req["params"]["modelId"], "model-b");
        write_json_line(
            &mut server_write,
            &json!({ "jsonrpc": "2.0", "id": set_model_req["id"], "result": {} }),
        )
        .await;
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = AcpClient::connect_io(
        client_read,
        client_write,
        test_opts(Some("stale-session"), None),
        tx,
    )
    .await
    .unwrap();

    assert_eq!(handle.remote_session_id.as_deref(), Some("fresh-session"));

    handle.session.cancel().await.unwrap();
    handle
        .session
        .set_model("model-b".to_string())
        .await
        .unwrap();

    let ev = recv_event(&mut rx).await;
    assert_eq!(
        ev,
        ThreadEvent::ModelsUpdated {
            active: Some("model-b".to_string()),
            models: vec![
                ModelInfo {
                    id: "model-a".to_string(),
                    name: "Model A".to_string()
                },
                ModelInfo {
                    id: "model-b".to_string(),
                    name: "Model B".to_string()
                },
            ]
        }
    );

    handle.session.shutdown().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn codex_handshake_streaming_tools_usage_and_completion() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);

        // 1. initialize (Codex omits "jsonrpc": "2.0" in replies; verify we accept it!)
        let init_req = read_json_line(&mut reader).await;
        assert_eq!(init_req["method"], "initialize");
        assert_eq!(init_req["params"]["clientInfo"]["name"], "neo");
        write_json_line(
            &mut server_write,
            &json!({ "id": init_req["id"], "result": { "userAgent": "codex/0.157.1" } }),
        )
        .await;

        // 2. initialized notification
        let initialized_notif = read_json_line(&mut reader).await;
        assert_eq!(initialized_notif["method"], "initialized");
        assert!(initialized_notif.get("id").is_none());

        // 3. model/list
        let model_req = read_json_line(&mut reader).await;
        assert_eq!(model_req["method"], "model/list");
        write_json_line(
            &mut server_write,
            &json!({
                "id": model_req["id"],
                "result": {
                    "data": [
                        { "id": "gpt-5.3-codex", "displayName": "GPT-5.3 Codex" },
                        { "id": "o3", "displayName": "o3" }
                    ]
                }
            }),
        )
        .await;

        // 4. thread/start
        let start_req = read_json_line(&mut reader).await;
        assert_eq!(start_req["method"], "thread/start");
        assert_eq!(start_req["params"]["cwd"], "/tmp");
        assert_eq!(start_req["params"]["approvalPolicy"], "on-request");
        write_json_line(
            &mut server_write,
            &json!({
                "id": start_req["id"],
                "result": {
                    "thread": { "id": "thr-123" },
                    "model": "gpt-5.3-codex"
                }
            }),
        )
        .await;

        // 5. turn/start
        let turn_req = read_json_line(&mut reader).await;
        assert_eq!(turn_req["method"], "turn/start");
        assert_eq!(turn_req["params"]["threadId"], "thr-123");
        assert_eq!(turn_req["params"]["model"], "gpt-5.3-codex");
        write_json_line(
            &mut server_write,
            &json!({
                "id": turn_req["id"],
                "result": { "turn": { "id": "turn-1" } }
            }),
        )
        .await;

        // Stream Codex notifications
        for notif in [
            json!({
                "method": "item/reasoning/summaryTextDelta",
                "params": { "delta": "Inspecting workspace..." }
            }),
            json!({
                "method": "item/started",
                "params": {
                    "item": {
                        "type": "commandExecution",
                        "id": "item-cmd-1",
                        "command": "cargo check"
                    }
                }
            }),
            json!({
                "method": "item/commandExecution/outputDelta",
                "params": { "itemId": "item-cmd-1", "delta": "Checking neo...\n" }
            }),
            json!({
                "method": "item/completed",
                "params": {
                    "item": {
                        "type": "commandExecution",
                        "id": "item-cmd-1",
                        "command": "cargo check",
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "Finished dev profile"
                    }
                }
            }),
            json!({
                "method": "item/agentMessage/delta",
                "params": { "delta": "Build is green." }
            }),
            json!({
                "method": "thread/name/updated",
                "params": { "threadName": "Check workspace build" }
            }),
            json!({
                "method": "thread/tokenUsage/updated",
                "params": {
                    "tokenUsage": {
                        "total": {
                            "inputTokens": 500,
                            "outputTokens": 120,
                            "totalTokens": 620
                        },
                        "modelContextWindow": 256000
                    }
                }
            }),
            json!({
                "method": "turn/completed",
                "params": { "turn": { "id": "turn-1", "status": "completed" } }
            }),
        ] {
            write_json_line(&mut server_write, &notif).await;
        }
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = CodexClient::connect_io(client_read, client_write, test_opts(None, None), tx)
        .await
        .unwrap();

    assert_eq!(handle.remote_session_id.as_deref(), Some("thr-123"));
    assert_eq!(handle.active_model.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(handle.initial_models.len(), 2);

    handle
        .session
        .send_prompt("Run cargo check".to_string())
        .await
        .unwrap();

    let events = collect_until(&mut rx, |ev| {
        matches!(
            ev,
            ThreadEvent::StatusChanged {
                status: ThreadStatus::Idle
            }
        )
    })
    .await;

    assert!(events.contains(&ThreadEvent::TurnStarted));
    assert!(events.contains(&ThreadEvent::ThinkingDelta {
        text: "Inspecting workspace...".to_string()
    }));
    assert!(events.contains(&ThreadEvent::ToolStart {
        call_id: "item-cmd-1".to_string(),
        title: "cargo check".to_string()
    }));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ThreadEvent::ToolUpdate {
            call_id,
            status: ToolCallStatus::Running,
            output: Some(out),
            ..
        } if call_id == "item-cmd-1" && out.contains("Checking neo")
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ThreadEvent::ToolUpdate {
            call_id,
            status: ToolCallStatus::Completed,
            output: Some(out),
            ..
        } if call_id == "item-cmd-1" && out == "Finished dev profile"
    )));
    assert!(events.contains(&ThreadEvent::TextDelta {
        text: "Build is green.".to_string()
    }));
    assert!(events.contains(&ThreadEvent::TitleUpdated {
        title: "Check workspace build".to_string()
    }));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ThreadEvent::UsageUpdated { usage }
            if usage.input_tokens == 500
                && usage.output_tokens == 120
                && usage.total_tokens == 620
                && usage.context_window == Some(256_000)
    )));
    assert!(events.contains(&ThreadEvent::TurnDone {
        stop_reason: "completed".to_string()
    }));

    handle.session.shutdown().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn codex_bidirectional_approvals_accept_and_decline() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);

        let init_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({ "id": init_req["id"], "result": {} }),
        )
        .await;
        let _initialized = read_json_line(&mut reader).await;
        let model_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({ "id": model_req["id"], "result": { "data": [] } }),
        )
        .await;
        let start_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({ "id": start_req["id"], "result": { "thread": { "id": "thr-appr" } } }),
        )
        .await;

        let turn_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({ "id": turn_req["id"], "result": { "turn": { "id": "turn-appr" } } }),
        )
        .await;

        // Server asks for command approval
        write_json_line(
            &mut server_write,
            &json!({
                "id": 501,
                "method": "item/commandExecution/requestApproval",
                "params": {
                    "command": "rm -rf target/tmp",
                    "reason": "Clean temporary build artifacts"
                }
            }),
        )
        .await;

        let resp1 = read_json_line(&mut reader).await;
        assert_eq!(resp1["id"], 501);
        assert_eq!(resp1["result"], json!({ "decision": "accept" }));

        // Server asks for file change approval
        write_json_line(
            &mut server_write,
            &json!({
                "id": "patch-502",
                "method": "item/fileChange/requestApproval",
                "params": {
                    "reason": "Modify Cargo.toml"
                }
            }),
        )
        .await;

        let resp2 = read_json_line(&mut reader).await;
        assert_eq!(resp2["id"], "patch-502");
        assert_eq!(resp2["result"], json!({ "decision": "decline" }));

        write_json_line(
            &mut server_write,
            &json!({
                "method": "turn/completed",
                "params": { "turn": { "id": "turn-appr", "status": "completed" } }
            }),
        )
        .await;
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = CodexClient::connect_io(client_read, client_write, test_opts(None, None), tx)
        .await
        .unwrap();

    handle
        .session
        .send_prompt("Clean build".to_string())
        .await
        .unwrap();

    let ev1 = collect_until(&mut rx, |ev| {
        matches!(ev, ThreadEvent::PermissionRequested { .. })
    })
    .await;
    let req1 = ev1
        .iter()
        .find_map(|ev| match ev {
            ThreadEvent::PermissionRequested { request } => Some(request.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(req1.kind, "command");
    assert!(req1.title.contains("rm -rf target/tmp"));

    handle
        .session
        .respond_permission(req1.id, true, None)
        .await
        .unwrap();

    let ev2 = collect_until(&mut rx, |ev| {
        matches!(ev, ThreadEvent::PermissionRequested { .. })
    })
    .await;
    let req2 = ev2
        .iter()
        .find_map(|ev| match ev {
            ThreadEvent::PermissionRequested { request } => Some(request.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(req2.kind, "file_change");

    handle
        .session
        .respond_permission(req2.id.clone(), false, None)
        .await
        .unwrap();

    let done = collect_until(&mut rx, |ev| {
        matches!(
            ev,
            ThreadEvent::StatusChanged {
                status: ThreadStatus::Idle
            }
        )
    })
    .await;
    assert!(done.contains(&ThreadEvent::PermissionResolved {
        permission_id: req2.id,
        allowed: false
    }));

    handle.session.shutdown().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn codex_interrupt_set_model_and_resume_fallback() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);

        let init_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({ "id": init_req["id"], "result": {} }),
        )
        .await;
        let _initialized = read_json_line(&mut reader).await;
        let model_req = read_json_line(&mut reader).await;
        write_json_line(
            &mut server_write,
            &json!({
                "id": model_req["id"],
                "error": { "code": -32601, "message": "not supported" }
            }),
        )
        .await;

        // thread/resume fails -> falls back to thread/start
        let resume_req = read_json_line(&mut reader).await;
        assert_eq!(resume_req["method"], "thread/resume");
        assert_eq!(resume_req["params"]["threadId"], "old-thr");
        write_json_line(
            &mut server_write,
            &json!({
                "id": resume_req["id"],
                "error": { "code": -32000, "message": "thread expired" }
            }),
        )
        .await;

        let start_req = read_json_line(&mut reader).await;
        assert_eq!(start_req["method"], "thread/start");
        write_json_line(
            &mut server_write,
            &json!({
                "id": start_req["id"],
                "result": { "thread": { "id": "new-thr" }, "model": "gpt-5" }
            }),
        )
        .await;

        // First turn -> interrupted
        let turn1 = read_json_line(&mut reader).await;
        assert_eq!(turn1["method"], "turn/start");
        assert_eq!(turn1["params"]["model"], "gpt-5");
        write_json_line(
            &mut server_write,
            &json!({ "id": turn1["id"], "result": { "turn": { "id": "turn-42" } } }),
        )
        .await;

        let interrupt = read_json_line(&mut reader).await;
        assert_eq!(interrupt["method"], "turn/interrupt");
        assert_eq!(interrupt["params"]["threadId"], "new-thr");
        assert_eq!(interrupt["params"]["turnId"], "turn-42");
        write_json_line(
            &mut server_write,
            &json!({ "id": interrupt["id"], "result": {} }),
        )
        .await;

        // Second turn after set_model("o3") sends model: "o3"
        let turn2 = read_json_line(&mut reader).await;
        assert_eq!(turn2["method"], "turn/start");
        assert_eq!(turn2["params"]["model"], "o3");
        write_json_line(
            &mut server_write,
            &json!({ "id": turn2["id"], "result": { "turn": { "id": "turn-43" } } }),
        )
        .await;
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = CodexClient::connect_io(
        client_read,
        client_write,
        test_opts(Some("old-thr"), None),
        tx,
    )
    .await
    .unwrap();

    assert_eq!(handle.remote_session_id.as_deref(), Some("new-thr"));

    handle
        .session
        .send_prompt("Long running task".to_string())
        .await
        .unwrap();
    handle.session.cancel().await.unwrap();

    handle.session.set_model("o3".to_string()).await.unwrap();
    let model_events = collect_until(&mut rx, |ev| {
        matches!(ev, ThreadEvent::ModelsUpdated { .. })
    })
    .await;
    assert!(model_events.contains(&ThreadEvent::ModelsUpdated {
        active: Some("o3".to_string()),
        models: Vec::new()
    }));

    handle
        .session
        .send_prompt("Second prompt".to_string())
        .await
        .unwrap();

    handle.session.shutdown().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn rpc_process_group_cleanup_on_shutdown() {
    let handler = std::sync::Arc::new(|_msg, _writer| Box::pin(async {}) as _);
    let client = RpcClient::spawn(
        &["sh".to_string(), "-c".to_string(), "sleep 30".to_string()],
        &PathBuf::from("/tmp"),
        handler,
    )
    .unwrap();

    // Shutdown should kill the process group quickly without hanging for 30s.
    tokio::time::timeout(Duration::from_secs(3), client.shutdown())
        .await
        .expect("RpcClient::shutdown hung while killing child process group");
    assert!(client.is_closed());
}

#[tokio::test]
#[ignore = "requires local `agy` binary on PATH"]
async fn live_agy_acp_handshake() {
    let spec = HarnessSpec {
        id: "agy".to_string(),
        label: "Antigravity (ACP)".to_string(),
        protocol: HarnessProtocol::Acp,
        command: vec!["agy".to_string(), "acp".to_string()],
        available: true,
    };
    let cwd = std::env::current_dir().unwrap();
    let opts = SessionStartOptions {
        thread_id: "live-smoke".to_string(),
        cwd,
        model: None,
        resume_session_id: None,
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let handle = spawn_session(&spec, opts, tx)
        .await
        .expect("live agy acp handshake failed");
    assert!(
        handle
            .remote_session_id
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        "expected non-empty remote session id from agy acp"
    );
    handle.session.shutdown().await.unwrap();
}
