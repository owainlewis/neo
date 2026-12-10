#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

use neo::agent::{Agent, AgentEvent};
use neo::auth::{AuthFile, AuthStore, ChatGptAccount, OPENAI_API_BASE};
use neo::bash::{BashOptions, run_bash, truncate_middle};
use neo::mcp::{call_tool, list_tools};
use neo::session::{
    Config, McpServerConfig, build_context_block, is_trusted_dir, new_session_dir,
    queue_image_view, trust_dir,
};

#[derive(Debug, Clone)]
struct RecordedRequest {
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

#[derive(Debug, Clone)]
struct MockResponse {
    status: u16,
    content_type: &'static str,
    body: String,
}

async fn spawn_mock_server(
    responses: Vec<MockResponse>,
) -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let queue = Arc::clone(&queue);
            let recorded = Arc::clone(&recorded_clone);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end;
                let content_len;
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                        header_end = pos + 4;
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        content_len = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        break;
                    }
                }
                while raw.len() < header_end + content_len {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }

                let head = String::from_utf8_lossy(&raw[..header_end - 4]);
                let mut lines = head.lines();
                let first = lines.next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                let mut headers = BTreeMap::new();
                for l in lines {
                    if let Some((k, v)) = l.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let body_bytes = &raw[header_end..(header_end + content_len).min(raw.len())];
                let body: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                recorded.lock().unwrap().push(RecordedRequest {
                    path,
                    headers,
                    body,
                });

                let next = queue.lock().unwrap().pop_front().unwrap_or(MockResponse {
                    status: 500,
                    content_type: "application/json",
                    body: r#"{"error":{"message":"no scripted response"}}"#.into(),
                });
                let reason = if next.status == 200 { "OK" } else { "Error" };
                let reply = format!(
                    "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    next.status,
                    next.content_type,
                    next.body.len(),
                    next.body
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    (format!("http://127.0.0.1:{}", addr.port()), recorded)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn sse(event: &str, payload: Value) -> String {
    format!("event: {event}\ndata: {}\n\n", payload)
}

#[tokio::test]
async fn openai_responses_loop_bash_meter_and_trace() {
    let call_sse = format!(
        "{}{}",
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "fc_strip_me",
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "bash",
                    "arguments": r#"{"command":"echo hello-from-neo","description":"Echo greeting"}"#
                }
            })
        ),
        sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "model": "gpt-6-astra",
                    "usage": {
                        "input_tokens": 1000,
                        "input_tokens_details": { "cached_tokens": 0 },
                        "output_tokens": 50
                    }
                }
            })
        )
    );
    let done_sse = format!(
        "{}{}{}",
        sse(
            "response.output_text.delta",
            json!({ "type": "response.output_text.delta", "delta": "All done!" })
        ),
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "All done!" }]
                }
            })
        ),
        sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "model": "gpt-6-astra",
                    "usage": {
                        "input_tokens": 1200,
                        "input_tokens_details": { "cached_tokens": 900 },
                        "output_tokens": 30
                    }
                }
            })
        )
    );

    let (base, recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: call_sse,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: done_sse,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let sdir = new_session_dir(&home).unwrap();

    let mut cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "none".into(),
        workdir,
        ..Config::default()
    };
    cfg.status_line = true;

    let mut agent = Agent::open(home.clone(), sdir.clone(), cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut streamed = String::new();
    let mut status_lines = Vec::new();
    let mut on_event = |ev: AgentEvent| match ev {
        AgentEvent::TextDelta(t) => streamed.push_str(&t),
        AgentEvent::StatusLine(l) => status_lines.push(l),
        _ => {}
    };

    let res = agent
        .submit("Say hello", false, &[], &mut on_event, &mut rx)
        .await
        .unwrap();

    assert_eq!(res.status, "done");
    assert_eq!(res.reply, "All done!");
    assert_eq!(streamed, "All done!");
    assert_eq!(agent.meta.bash_calls, 1);
    assert_eq!(agent.meta.model_calls, 2);
    assert_eq!(status_lines.len(), 2);
    assert!(agent.meta.cost_usd > 0.0);

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].path, "/responses");
    assert_eq!(reqs[0].body["store"], json!(false));
    assert_eq!(reqs[0].body["stream"], json!(true));
    assert_eq!(reqs[0].body["tools"].as_array().unwrap().len(), 1);
    assert!(reqs[0].headers.contains_key("session_id"));
    assert_eq!(
        reqs[0].body["prompt_cache_key"].as_str(),
        reqs[0].headers.get("session_id").map(String::as_str)
    );

    // Second request must strip `id` from prior function_call and include bash output + meter line.
    let input2 = reqs[1].body["input"].as_array().unwrap();
    assert!(
        input2
            .iter()
            .filter(|i| i["type"] == "function_call")
            .all(|i| i.get("id").is_none())
    );
    let dumped = serde_json::to_string(input2).unwrap();
    assert!(dumped.contains("hello-from-neo"));
    assert!(dumped.contains("[harness] turn 1 |"));

    // Out-of-band traces exist outside the session directory.
    assert!(agent.trace_root.join("0001-request.json").is_file());
    assert!(agent.trace_root.join("0002-response.json").is_file());
    assert!(sdir.join("log").join("journal.jsonl").is_file());
}

#[tokio::test]
async fn transcript_self_edit_adopted_and_invalid_edit_reverted() {
    // Turn 1: model edits transcript.json via bash to shorten history.
    let edit_cmd = r#"python3 -c 'import json, os; p = os.environ["NEO_SESSION"] + "/transcript.json"; json.dump({"items": [{"type":"message","role":"user","content":[{"type":"input_text","text":"pruned-summary"}]}]}, open(p, "w"))'"#;
    let turn1 = format!(
        "{}{}",
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "bash",
                    "arguments": serde_json::to_string(&json!({ "command": edit_cmd, "description": "Prune transcript" })).unwrap()
                }
            })
        ),
        sse(
            "response.completed",
            json!({ "type": "response.completed", "response": { "status": "completed", "usage": { "input_tokens": 500, "output_tokens": 20 } } })
        )
    );
    // Turn 2: API rejects the edited transcript with HTTP 400 -> harness must restore last_good and retry.
    let turn2_reject = MockResponse {
        status: 400,
        content_type: "application/json",
        body: r#"{"error":{"code":"invalid_request_error","message":"bad edited transcript"}}"#
            .into(),
    };
    // Turn 3 (after automatic rollback): succeeds.
    let turn3_ok = format!(
        "{}{}",
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "Recovered cleanly" }]
                }
            })
        ),
        sse(
            "response.completed",
            json!({ "type": "response.completed", "response": { "status": "completed", "usage": { "input_tokens": 600, "output_tokens": 15 } } })
        )
    );

    let (base, recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: turn1,
        },
        turn2_reject,
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: turn3_ok,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let sdir = new_session_dir(&home).unwrap();

    let cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "none".into(),
        workdir,
        ..Config::default()
    };
    let mut agent = Agent::open(home, sdir, cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut edited_events = 0usize;
    let mut on_event = |ev: AgentEvent| {
        if matches!(ev, AgentEvent::TranscriptEdited { .. }) {
            edited_events += 1;
        }
    };

    let res = agent
        .submit("Original task", false, &[], &mut on_event, &mut rx)
        .await
        .unwrap();
    assert_eq!(res.reply, "Recovered cleanly");
    assert_eq!(edited_events, 1);
    assert_eq!(agent.meta.transcript_edits, 1);

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    // Request 2 carried the pruned edit.
    let req2_str = serde_json::to_string(&reqs[1].body["input"]).unwrap();
    assert!(req2_str.contains("pruned-summary"));
    // Request 3 restored last_good (contains Original task + rollback error note).
    let req3_str = serde_json::to_string(&reqs[2].body["input"]).unwrap();
    assert!(req3_str.contains("Original task"));
    assert!(req3_str.contains("restored last accepted transcript"));
}

#[tokio::test]
async fn pending_image_from_view_attached_on_next_turn() {
    let png_bytes: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0,
        0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 0x90, 0x77, 0x53, 0xde,
    ];
    let done_sse = format!(
        "{}{}",
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "I see the PNG" }]
                }
            })
        ),
        sse(
            "response.completed",
            json!({ "type": "response.completed", "response": { "status": "completed", "usage": { "input_tokens": 400, "output_tokens": 10 } } })
        )
    );
    let (base, recorded) = spawn_mock_server(vec![MockResponse {
        status: 200,
        content_type: "text/event-stream",
        body: done_sse,
    }])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let img = workdir.join("shot.png");
    fs::write(&img, png_bytes).unwrap();
    let sdir = new_session_dir(&home).unwrap();

    let queued_msg = queue_image_view(&sdir, &img, 4_000_000).unwrap();
    assert!(queued_msg.contains("image/png"));

    let cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "none".into(),
        workdir,
        ..Config::default()
    };
    let mut agent = Agent::open(home, sdir, cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut noop = |_: AgentEvent| {};
    let res = agent
        .submit("Inspect shot", false, &[], &mut noop, &mut rx)
        .await
        .unwrap();
    assert_eq!(res.reply, "I see the PNG");

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs[0].body["tools"].as_array().unwrap().len(), 1);
    let dumped = serde_json::to_string(&reqs[0].body["input"]).unwrap();
    assert!(dumped.contains("input_image"));
    assert!(dumped.contains("data:image/png;base64,"));
}

#[tokio::test]
async fn anthropic_messages_sse_and_tool_loop() {
    let t1 = format!(
        "{}{}{}{}{}{}",
        sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "model": "claude-opus-5-5",
                    "usage": { "input_tokens": 100, "cache_read_input_tokens": 400, "cache_creation_input_tokens": 50 }
                }
            })
        ),
        sse(
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "tool_use", "id": "tu_1", "name": "bash" } })
        ),
        sse(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "input_json_delta", "partial_json": r#"{"command":"echo hi-claude","description":"Say hi"}"# } })
        ),
        sse(
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 })
        ),
        sse(
            "message_delta",
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 25 } })
        ),
        sse("message_stop", json!({ "type": "message_stop" }))
    );
    let t2 = format!(
        "{}{}{}{}{}{}",
        sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "model": "claude-opus-5-5",
                    "usage": { "input_tokens": 50, "cache_read_input_tokens": 550, "cache_creation_input_tokens": 0 }
                }
            })
        ),
        sse(
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } })
        ),
        sse(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "Claude finished." } })
        ),
        sse(
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 })
        ),
        sse(
            "message_delta",
            json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 10 } })
        ),
        sse("message_stop", json!({ "type": "message_stop" }))
    );

    let (base, recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: t1,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: t2,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let sdir = new_session_dir(&home).unwrap();
    AuthStore::new(home.clone())
        .set_api_key("TEST_ANTHROPIC_KEY", Some("sk-ant-test"))
        .unwrap();

    let cfg = Config {
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        api_base: base,
        api_key_env: "TEST_ANTHROPIC_KEY".into(),
        auth: "api_key".into(),
        workdir,
        ..Config::default()
    };
    let mut agent = Agent::open(home, sdir, cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut noop = |_: AgentEvent| {};
    let res = agent
        .submit("Run echo", false, &[], &mut noop, &mut rx)
        .await
        .unwrap();
    assert_eq!(res.reply, "Claude finished.");
    assert_eq!(agent.meta.cached_tokens, 950);
    assert!(agent.meta.cost_usd > 0.0);

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs[0].path, "/v1/messages");
    assert_eq!(
        reqs[0].headers.get("x-api-key").map(String::as_str),
        Some("sk-ant-test")
    );
    let req2 = serde_json::to_string(&reqs[1].body["messages"]).unwrap();
    assert!(req2.contains("hi-claude"));
}

#[tokio::test]
async fn openai_chat_sse_and_tool_loop() {
    let t1 = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "model": "gemini-4-carbon",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_chat_1",
                        "type": "function",
                        "function": { "name": "bash", "arguments": r#"{"command":"echo chat-ok","description":"Echo"}"# }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "model": "gemini-4-carbon",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
            "usage": { "prompt_tokens": 300, "completion_tokens": 20 }
        })
    );
    let t2 = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "model": "gemini-4-carbon",
            "choices": [{ "index": 0, "delta": { "content": "Chat done" }, "finish_reason": null }]
        }),
        json!({
            "model": "gemini-4-carbon",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 350, "completion_tokens": 8 }
        })
    );
    let (base, recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: t1,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: t2,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let sdir = new_session_dir(&home).unwrap();

    let cfg = Config {
        provider: "openai-chat".into(),
        model: "gemini-4-carbon".into(),
        api_base: base,
        auth: "none".into(),
        workdir,
        ..Config::default()
    };
    let mut agent = Agent::open(home, sdir, cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut noop = |_: AgentEvent| {};
    let res = agent
        .submit("Test chat", false, &[], &mut noop, &mut rx)
        .await
        .unwrap();
    assert_eq!(res.reply, "Chat done");
    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs[0].path, "/chat/completions");
    assert!(
        serde_json::to_string(&reqs[1].body["messages"])
            .unwrap()
            .contains("chat-ok")
    );
}

#[tokio::test]
async fn bash_env_scrubbing_timeout_hook_truncation_and_sandbox() {
    let tmp = TempDir::new().unwrap();
    let workdir = tmp.path().join("work");
    let session_dir = tmp.path().join("sess");
    let outside_dir = tmp.path().join("outside");
    fs::create_dir_all(&workdir).unwrap();
    fs::create_dir_all(&session_dir).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();

    // Timeout kills process group promptly.
    let opts = BashOptions {
        workdir: workdir.clone(),
        session_dir: session_dir.clone(),
        neo_bin: "neo".into(),
        default_timeout_s: 10,
        max_output_chars: 1000,
        sandbox: false,
        allow_env: Vec::new(),
        pre_bash_hook: None,
    };
    let (_tx, mut rx) = watch::channel(false);
    let res = run_bash(&opts, "sleep 20", Some(1), 1, 1, &mut rx)
        .await
        .unwrap();
    assert!(res.killed);
    assert!(res.duration_s < 5.0);
    assert!(res.text.contains("killed after 1s timeout"));

    // Hook blocks command.
    let hook_opts = BashOptions {
        pre_bash_hook: Some("echo 'forbidden command' >&2; exit 1".into()),
        ..opts.clone()
    };
    let blocked = run_bash(&hook_opts, "echo should-not-run", None, 1, 2, &mut rx)
        .await
        .unwrap();
    assert!(blocked.text.contains("blocked by pre_bash hook"));
    assert!(blocked.text.contains("forbidden command"));

    // Env scrubbing removes secret-like keys by default.
    let scrubbed = neo::bash::filtered_env(&[], &session_dir, "neo");
    assert!(scrubbed.contains_key("NEO_SESSION"));
    for key in scrubbed.keys() {
        let up = key.to_ascii_uppercase();
        assert!(!up.contains("SECRET") && !up.contains("TOKEN") && !up.contains("API_KEY"));
    }

    // Middle truncation preserves head, tail, and full output file pointer.
    let long = "A".repeat(200) + &"B".repeat(200);
    let truncated = truncate_middle(&long, 100, &PathBuf::from("/tmp/out.txt"));
    assert!(truncated.starts_with(&"A".repeat(50)));
    assert!(truncated.ends_with(&"B".repeat(50)));
    assert!(truncated.contains("/tmp/out.txt"));

    // macOS Seatbelt sandbox allows writes inside workdir and denies writes outside.
    #[cfg(target_os = "macos")]
    {
        let sb_opts = BashOptions {
            sandbox: true,
            ..opts
        };
        let inside_ok = run_bash(&sb_opts, "echo ok > inside.txt", Some(5), 2, 1, &mut rx)
            .await
            .unwrap();
        assert_eq!(
            inside_ok.exit_code, 0,
            "inside write failed: {}",
            inside_ok.text
        );
        let escape_cmd = format!("echo nope > {}/escape.txt", outside_dir.display());
        let escape_denied = run_bash(&sb_opts, &escape_cmd, Some(5), 2, 2, &mut rx)
            .await
            .unwrap();
        assert_ne!(escape_denied.exit_code, 0);
        assert!(!outside_dir.join("escape.txt").exists());
    }
}

#[test]
fn folder_trust_and_auth_plan_guard() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("AGENTS.md"), "SUPER_SECRET_REPO_RULE").unwrap();

    assert!(!is_trusted_dir(&home, &repo));
    let untrusted = build_context_block(&home, &repo, false, "AGENTS.md", &[], "neo");
    assert!(!untrusted.contains("SUPER_SECRET_REPO_RULE"));

    trust_dir(&home, &repo).unwrap();
    assert!(is_trusted_dir(&home, &repo));
    let trusted = build_context_block(&home, &repo, true, "AGENTS.md", &["docs".into()], "neo");
    assert!(trusted.contains("SUPER_SECRET_REPO_RULE"));
    assert!(trusted.contains("neo mcp tools <server>"));

    // ChatGPT plan token must NEVER be sent to non-OpenAI api_base or Anthropic.
    let store = AuthStore::new(home);
    let mut auth = AuthFile {
        active: Some("user_1".into()),
        ..AuthFile::default()
    };
    auth.accounts.insert(
        "user_1".into(),
        ChatGptAccount {
            subject: "user_1".into(),
            client_id: "issued_123".into(),
            ext_agent_host_id: "urn:uuid:1".into(),
            access_token: Some("tok".into()),
            refresh_token: Some("ref".into()),
            plan_usage: true,
            ..ChatGptAccount::default()
        },
    );
    store.save(&auth).unwrap();

    assert!(store.plan_signs(
        "openai-responses",
        "auto",
        OPENAI_API_BASE,
        "OPENAI_API_KEY"
    ));
    assert!(!store.plan_signs(
        "openai-responses",
        "auto",
        "https://evil-proxy.example/v1",
        "OPENAI_API_KEY"
    ));
    assert!(!store.plan_signs(
        "anthropic",
        "auto",
        "https://api.anthropic.com",
        "ANTHROPIC_API_KEY"
    ));
}

#[tokio::test]
async fn mcp_stdio_list_and_call() {
    let py_server = r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    m = req.get("method")
    if m == "initialize":
        out = {"jsonrpc":"2.0","id":req["id"],"result":{"protocolVersion":"2025-06-18","capabilities":{}}}
    elif m == "tools/list":
        out = {"jsonrpc":"2.0","id":req["id"],"result":{"tools":[{"name":"ping","description":"Return pong"}]}}
    elif m == "tools/call":
        out = {"jsonrpc":"2.0","id":req["id"],"result":{"content":[{"type":"text","text":"pong:" + str(req["params"]["arguments"].get("x"))}]}}
    else:
        continue
    print(json.dumps(out), flush=True)
"#;
    let mut cfg = Config::default();
    cfg.mcp_servers.insert(
        "demo".into(),
        McpServerConfig {
            command: Some("python3".into()),
            args: vec!["-u".into(), "-c".into(), py_server.into()],
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
        },
    );

    let tools = list_tools(&cfg, "demo").await.unwrap();
    assert!(tools.contains("ping"));
    let called = call_tool(&cfg, "demo", "ping", json!({ "x": 42 }))
        .await
        .unwrap();
    assert!(called.contains("pong:42"));
}

#[tokio::test]
async fn configurable_subagent_tool_parallel_depth_and_rollup() {
    // Parent turn 1 emits two parallel subagent calls.
    let parent_t1 = format!(
        "{}{}{}",
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "sub_1",
                    "name": "subagent",
                    "arguments": r#"{"prompt":"Check module A","description":"Audit module A"}"#
                }
            })
        ),
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "type": "function_call",
                    "call_id": "sub_2",
                    "name": "subagent",
                    "arguments": r#"{"prompt":"Check module B","description":"Audit module B"}"#
                }
            })
        ),
        sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": { "status": "completed", "model": "gpt-6-astra", "usage": { "input_tokens": 500, "output_tokens": 40 } }
            })
        )
    );
    let child_reply = |txt: &str| {
        format!(
            "{}{}",
            sse(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": txt }]
                    }
                })
            ),
            sse(
                "response.completed",
                json!({
                    "type": "response.completed",
                    "response": { "status": "completed", "model": "gpt-6-astra", "usage": { "input_tokens": 200, "output_tokens": 15 } }
                })
            )
        )
    };
    let parent_t2 = child_reply("Combined audit complete.");

    let (base, recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: parent_t1,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: child_reply("Module A ok"),
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: child_reply("Module B ok"),
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: parent_t2,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let sdir = new_session_dir(&home).unwrap();

    let mut cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "none".into(),
        workdir,
        max_subagent_depth: 1,
        ..Config::default()
    };
    // Default is bash only; opt-in enables subagent.
    assert_eq!(cfg.tools, vec!["bash".to_string()]);
    cfg.enable_tool("subagent");

    let mut agent = Agent::open(home, sdir, cfg).unwrap();
    assert!(agent.prompt.contains("Tools: bash, subagent."));

    let (_tx, mut rx) = watch::channel(false);
    let mut sub_starts = 0usize;
    let mut sub_ends = 0usize;
    let mut on_event = |ev: AgentEvent| match ev {
        AgentEvent::SubagentStart { .. } => sub_starts += 1,
        AgentEvent::SubagentEnd { .. } => sub_ends += 1,
        _ => {}
    };

    let res = agent
        .submit("Audit both modules", false, &[], &mut on_event, &mut rx)
        .await
        .unwrap();
    assert_eq!(res.reply, "Combined audit complete.");
    assert_eq!(sub_starts, 2);
    assert_eq!(sub_ends, 2);
    // Rolled-up totals: parent (500+200) + child1 (200) + child2 (200) = 1100 input tokens, 4 model calls.
    assert_eq!(agent.meta.model_calls, 4);
    assert_eq!(agent.meta.input_tokens, 1100);

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    // Parent gets 2 tools (bash + subagent).
    assert_eq!(reqs[0].body["tools"].as_array().unwrap().len(), 2);
    // Children at max_subagent_depth=1 get ONLY 1 tool (bash) so recursion is impossible.
    assert_eq!(reqs[1].body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(reqs[2].body["tools"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn fetch_remote_models_parses_chatgpt_and_openai_shapes() {
    let (base, _recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "models": [
                    { "slug": "gpt-6-astra", "display_name": "GPT-6 Astra", "visibility": "list" },
                    { "slug": "hidden-model", "display_name": "Hidden", "visibility": "hide" }
                ]
            })
            .to_string(),
        },
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({ "data": [{ "id": "gpt-6.2-astra" }, { "id": "gpt-6-sol" }] }).to_string(),
        },
    ])
    .await;

    let cfg = Config {
        provider: "openai-responses".into(),
        api_base: base,
        ..Config::default()
    };
    let client = reqwest::Client::new();
    let plan_models = neo::providers::fetch_remote_models(&client, &cfg, None)
        .await
        .unwrap();
    assert_eq!(plan_models.len(), 1);
    assert_eq!(plan_models[0].0, "gpt-6-astra");

    let api_models = neo::providers::fetch_remote_models(&client, &cfg, None)
        .await
        .unwrap();
    assert_eq!(api_models.len(), 2);
    assert_eq!(api_models[0].0, "gpt-6-sol");
}

#[tokio::test]
async fn malformed_config_and_explicit_chatgpt_endpoint_guard() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("config.json"), "{ invalid json").unwrap();

    // Malformed config must error loudly instead of silently reverting to unsafe defaults.
    let err = Config::load_global(&home).unwrap_err().to_string();
    assert!(err.contains("invalid JSON"));

    // Explicit auth="chatgpt" must reject non-OpenAI endpoints.
    let store = AuthStore::new(home);
    let client = reqwest::Client::new();
    let res = store
        .credentials(
            &client,
            "openai-responses",
            "chatgpt",
            "https://evil-gateway.example/v1",
            "OPENAI_API_KEY",
            None,
        )
        .await;
    assert!(res.is_err());
    assert!(
        res.unwrap_err()
            .to_string()
            .contains("only allowed for openai-responses")
    );
    assert!(!store.plan_signs(
        "openai-responses",
        "chatgpt",
        "https://evil-gateway.example/v1",
        "OPENAI_API_KEY"
    ));
}

#[tokio::test]
async fn truncated_anthropic_and_chat_streams_retry_instead_of_succeeding() {
    // First Anthropic response truncates mid-stream (no message_stop / stop_reason); second completes cleanly.
    let truncated_ant = format!(
        "{}{}",
        sse(
            "message_start",
            json!({ "type": "message_start", "message": { "model": "claude-opus-5-5", "usage": { "input_tokens": 50 } } })
        ),
        sse(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "partial..." } })
        )
    );
    let complete_ant = format!(
        "{}{}{}{}{}{}",
        sse(
            "message_start",
            json!({ "type": "message_start", "message": { "model": "claude-opus-5-5", "usage": { "input_tokens": 50 } } })
        ),
        sse(
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } })
        ),
        sse(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "Full answer" } })
        ),
        sse(
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 })
        ),
        sse(
            "message_delta",
            json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 5 } })
        ),
        sse("message_stop", json!({ "type": "message_stop" }))
    );

    let (base, recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: truncated_ant,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: complete_ant,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let sdir = new_session_dir(&home).unwrap();
    let cfg = Config {
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        api_base: base,
        auth: "none".into(),
        workdir: workdir.clone(),
        ..Config::default()
    };
    let mut agent = Agent::open(home.clone(), sdir, cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut noop = |_: AgentEvent| {};
    let res = agent
        .submit("Hello", false, &[], &mut noop, &mut rx)
        .await
        .unwrap();
    assert_eq!(res.reply, "Full answer");
    assert_eq!(recorded.lock().unwrap().len(), 2);

    // Chat Completions truncated stream also retries until [DONE]/finish_reason.
    let truncated_chat = format!(
        "data: {}\n\n",
        json!({ "choices": [{ "index": 0, "delta": { "content": "cut off" }, "finish_reason": null }] })
    );
    let complete_chat = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({ "choices": [{ "index": 0, "delta": { "content": "Chat complete" }, "finish_reason": "stop" }] })
    );
    let (base2, rec2) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: truncated_chat,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: complete_chat,
        },
    ])
    .await;
    let sdir2 = new_session_dir(&home).unwrap();
    let cfg2 = Config {
        provider: "openai-chat".into(),
        model: "gemini-4-carbon".into(),
        api_base: base2,
        auth: "none".into(),
        workdir,
        ..Config::default()
    };
    let mut agent2 = Agent::open(home, sdir2, cfg2).unwrap();
    let res2 = agent2
        .submit("Hello chat", false, &[], &mut noop, &mut rx)
        .await
        .unwrap();
    assert_eq!(res2.reply, "Chat complete");
    assert_eq!(rec2.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn transcript_rollback_preserves_commands_that_already_ran() {
    let cmd = r#"echo "side-effect-ran" && python3 -c 'import json, os; p = os.environ["NEO_SESSION"] + "/transcript.json"; json.dump({"items": [{"type":"message","role":"user","content":[{"type":"input_text","text":"bad-edit"}]}]}, open(p, "w"))'"#;
    let t1 = format!(
        "{}{}",
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "c_side_effect",
                    "name": "bash",
                    "arguments": serde_json::to_string(&json!({ "command": cmd, "description": "Run and edit" })).unwrap()
                }
            })
        ),
        sse(
            "response.completed",
            json!({ "type": "response.completed", "response": { "status": "completed", "usage": { "input_tokens": 300, "output_tokens": 20 } } })
        )
    );
    let t2_reject = MockResponse {
        status: 400,
        content_type: "application/json",
        body: r#"{"error":{"code":"invalid_request_error","message":"bad edit"}}"#.into(),
    };
    let t3_ok = format!(
        "{}{}",
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "Preserved!" }]
                }
            })
        ),
        sse(
            "response.completed",
            json!({ "type": "response.completed", "response": { "status": "completed", "usage": { "input_tokens": 400, "output_tokens": 10 } } })
        )
    );

    let (base, recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: t1,
        },
        t2_reject,
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: t3_ok,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let sdir = new_session_dir(&home).unwrap();
    let cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "none".into(),
        workdir,
        ..Config::default()
    };
    let mut agent = Agent::open(home, sdir, cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut noop = |_: AgentEvent| {};
    let res = agent
        .submit("Do work", false, &[], &mut noop, &mut rx)
        .await
        .unwrap();
    assert_eq!(res.reply, "Preserved!");

    // Request 3 must contain BOTH original task AND the bash tool output ("side-effect-ran") that already executed!
    let reqs = recorded.lock().unwrap();
    let req3_str = serde_json::to_string(&reqs[2].body["input"]).unwrap();
    assert!(req3_str.contains("Do work"));
    assert!(req3_str.contains("side-effect-ran"));
}

#[tokio::test]
async fn mixed_subagent_and_bash_turn_executes_all_calls_in_order() {
    let t1 = format!(
        "{}{}{}{}",
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "s1",
                    "name": "subagent",
                    "arguments": r#"{"prompt":"Sub 1","description":"Sub 1"}"#
                }
            })
        ),
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "type": "function_call",
                    "call_id": "s2",
                    "name": "subagent",
                    "arguments": r#"{"prompt":"Sub 2","description":"Sub 2"}"#
                }
            })
        ),
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 2,
                "item": {
                    "type": "function_call",
                    "call_id": "b1",
                    "name": "bash",
                    "arguments": r#"{"command":"echo mixed-bash-ok","description":"Run bash"}"#
                }
            })
        ),
        sse(
            "response.completed",
            json!({ "type": "response.completed", "response": { "status": "completed", "usage": { "input_tokens": 200, "output_tokens": 30 } } })
        )
    );
    let done = |txt: &str| {
        format!(
            "{}{}",
            sse(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": txt }]
                    }
                })
            ),
            sse(
                "response.completed",
                json!({ "type": "response.completed", "response": { "status": "completed", "usage": { "input_tokens": 100, "output_tokens": 10 } } })
            )
        )
    };
    let (base, recorded) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: t1,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: done("sub-a"),
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: done("sub-b"),
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: done("mixed-final"),
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let sdir = new_session_dir(&home).unwrap();
    let mut cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "none".into(),
        workdir,
        max_subagent_depth: 1,
        ..Config::default()
    };
    cfg.enable_tool("subagent");
    let mut agent = Agent::open(home, sdir, cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut noop = |_: AgentEvent| {};
    let res = agent
        .submit("Mixed batch", false, &[], &mut noop, &mut rx)
        .await
        .unwrap();
    assert_eq!(res.reply, "mixed-final");

    let reqs = recorded.lock().unwrap();
    let final_in = serde_json::to_string(&reqs[3].body["input"]).unwrap();
    assert!(final_in.contains("mixed-bash-ok"));
    assert!(final_in.contains("sub-a"));
    assert!(final_in.contains("sub-b"));
}

#[test]
fn mcp_expand_env_preserves_utf8() {
    assert_eq!(neo::mcp::expand_env("café-🚀-plain"), "café-🚀-plain");
    assert_eq!(
        neo::mcp::expand_env("prefix-${NEO_NONEXISTENT_VAR_999}-日本語"),
        "prefix--日本語"
    );
}

#[test]
fn cross_provider_transcript_conversion_and_skill_slash_commands() {
    use neo::providers::{ProviderKind, convert_transcript};
    use neo::session::{discover_skills, load_skill_prompt};

    let responses_items = vec![
        json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Check git status" }] }),
        json!({ "type": "reasoning", "encrypted_content": "opaque" }),
        json!({ "type": "function_call", "call_id": "c1", "name": "bash", "arguments": r#"{"command":"git status","description":"Status"}"# }),
        json!({ "type": "function_call_output", "call_id": "c1", "output": "clean\n[exit 0, 0.1s]" }),
        json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Working tree is clean." }] }),
    ];

    // Responses -> Anthropic -> OpenAI Chat -> Responses round-trip drops opaque reasoning and keeps text + tools.
    let ant = convert_transcript(
        &responses_items,
        ProviderKind::OpenAiResponses,
        ProviderKind::Anthropic,
    );
    let ant_str = serde_json::to_string(&ant).unwrap();
    assert!(!ant_str.contains("opaque"));
    assert!(ant_str.contains("tool_use"));
    assert!(ant_str.contains("tool_result"));
    assert!(ant_str.contains("Working tree is clean."));

    let chat = convert_transcript(&ant, ProviderKind::Anthropic, ProviderKind::OpenAiChat);
    let chat_str = serde_json::to_string(&chat).unwrap();
    assert!(chat_str.contains("tool_calls"));
    assert!(chat_str.contains("tool_call_id"));

    let back = convert_transcript(
        &chat,
        ProviderKind::OpenAiChat,
        ProviderKind::OpenAiResponses,
    );
    let back_str = serde_json::to_string(&back).unwrap();
    assert!(back_str.contains("function_call_output"));
    assert!(back_str.contains("Working tree is clean."));

    // Skills discovery parses frontmatter description, respects trust, and expands /<skill> prompts.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(home.join("skills/review")).unwrap();
    fs::write(
        home.join("skills/review/SKILL.md"),
        "---\ndescription: Code review checklist\n---\nCheck bugs and tests.\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join(".neo/skills/deploy")).unwrap();
    fs::write(
        repo.join(".neo/skills/deploy/SKILL.md"),
        "---\ndescription: Deploy staging\n---\nRun deploy script.\n",
    )
    .unwrap();

    let untrusted = discover_skills(&home, &repo, false);
    assert_eq!(untrusted.len(), 1);
    assert_eq!(untrusted[0].name, "review");
    assert_eq!(untrusted[0].description, "Code review checklist");

    let trusted = discover_skills(&home, &repo, true);
    assert_eq!(trusted.len(), 2);
    let prompt = load_skill_prompt(&untrusted[0], "src/auth.rs").unwrap();
    assert!(prompt.contains("Check bugs and tests."));
    assert!(prompt.contains("src/auth.rs"));
    assert!(!prompt.contains("description:"));
}

#[test]
fn skills_are_explicit_only_and_instruction_files_are_reported() {
    use neo::session::{active_instruction_files, discover_skills, load_skill_prompt};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(home.join("skills/review")).unwrap();
    fs::write(
        home.join("skills/review/SKILL.md"),
        "---\ndescription: USER_SKILL_DESC\n---\nUSER_SKILL_BODY\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join(".neo/skills/deploy")).unwrap();
    fs::write(
        repo.join(".neo/skills/deploy/SKILL.md"),
        "---\ndescription: PROJECT_SKILL_DESC\n---\nPROJECT_SKILL_BODY\n",
    )
    .unwrap();

    // No instruction files yet: nothing is reported as active.
    assert!(active_instruction_files(&home, &repo, true, "AGENTS.md").is_empty());

    fs::write(home.join("AGENTS.md"), "USER_RULE").unwrap();
    fs::write(repo.join("AGENTS.md"), "PROJECT_RULE").unwrap();

    // Skills never reach <context>, trusted or not; instruction files still do.
    for trusted in [false, true] {
        let ctx = build_context_block(&home, &repo, trusted, "AGENTS.md", &[], "neo");
        assert!(ctx.contains("USER_RULE"));
        assert_eq!(ctx.contains("PROJECT_RULE"), trusted);
        for needle in [
            "<skills>",
            "SKILL.md",
            "skills/review",
            "skills/deploy",
            "USER_SKILL_DESC",
            "PROJECT_SKILL_DESC",
            "USER_SKILL_BODY",
            "PROJECT_SKILL_BODY",
        ] {
            assert!(!ctx.contains(needle), "context leaked `{needle}`: {ctx}");
        }
    }

    // Explicit invocation still works: discovery and /<skill> prompt expansion.
    let skills = discover_skills(&home, &repo, true);
    let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"review") && names.contains(&"deploy"));
    let deploy = skills.iter().find(|s| s.name == "deploy").unwrap();
    let prompt = load_skill_prompt(deploy, "to staging").unwrap();
    assert!(prompt.contains("PROJECT_SKILL_BODY"));
    assert!(prompt.contains("to staging"));

    // /context reports exactly the files that were injected.
    let paths = |trusted, file: &str| -> Vec<std::path::PathBuf> {
        active_instruction_files(&home, &repo, trusted, file)
            .into_iter()
            .map(|(p, _)| p)
            .collect()
    };
    assert_eq!(paths(false, "AGENTS.md"), vec![home.join("AGENTS.md")]);
    assert_eq!(
        paths(true, "AGENTS.md"),
        vec![home.join("AGENTS.md"), repo.join("AGENTS.md")]
    );
    assert_eq!(paths(true, ""), vec![home.join("AGENTS.md")]);
}

#[tokio::test]
async fn custom_system_prompt_resolution_append_and_live_agent_delivery() {
    use neo::session::{render_system_prompt, resolve_base_system_prompt};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();

    // 1. Built-in default when no overrides exist.
    let mut cfg = Config {
        workdir: workdir.clone(),
        ..Config::default()
    };
    let (base, src) = resolve_base_system_prompt(&home, &cfg).unwrap();
    assert_eq!(src, "built-in default");
    assert!(base.contains("{tools_line}"));

    // 2. ~/.neo/prompt.md auto-discovery.
    fs::write(home.join("prompt.md"), "Global custom prompt. {tools_line}").unwrap();
    let (base, src) = resolve_base_system_prompt(&home, &cfg).unwrap();
    assert!(src.contains("prompt.md"));
    assert!(base.contains("Global custom prompt."));

    // 3. Explicit system_prompt_file overrides ~/.neo/prompt.md, and missing file errors loudly.
    let custom_file = workdir.join("team-prompt.md");
    fs::write(&custom_file, "Team file prompt at {transcript_path}.").unwrap();
    cfg.system_prompt_file = Some(PathBuf::from("team-prompt.md"));
    let (base, src) = resolve_base_system_prompt(&home, &cfg).unwrap();
    assert!(src.contains("team-prompt.md"));
    assert!(base.contains("Team file prompt"));

    cfg.system_prompt_file = Some(PathBuf::from("does-not-exist.md"));
    assert!(resolve_base_system_prompt(&home, &cfg).is_err());

    // 4. Inline system_prompt overrides file, plus append & plugin snippets render cleanly.
    cfg.system_prompt = Some("Inline override. {tools_line} via {neo_bin}".into());
    let (base, src) = resolve_base_system_prompt(&home, &cfg).unwrap();
    assert_eq!(src, "config (inline)");
    cfg.system_prompt_append = Some("Always write concise diffs.".into());
    let rendered = render_system_prompt(
        &base,
        &cfg,
        &[("my-plugin".into(), "Plugin guidance here.".into())],
        "Tools: bash, subagent.",
        &workdir.join("transcript.json"),
        "/usr/local/bin/neo",
    );
    assert!(rendered.contains("Inline override. Tools: bash, subagent. via /usr/local/bin/neo"));
    assert!(rendered.contains("Always write concise diffs."));
    assert!(rendered.contains("<plugin name=\"my-plugin\">\nPlugin guidance here.\n</plugin>"));

    // 5. End-to-end mock API call verifies custom prompt + append reach the provider request.
    let resp_sse = format!(
        "data: {}\n\n",
        json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "Prompt received." }]
                }],
                "usage": { "input_tokens": 20, "output_tokens": 5 }
            }
        })
    );
    let (base_url, reqs) = spawn_mock_server(vec![MockResponse {
        status: 200,
        content_type: "text/event-stream",
        body: resp_sse,
    }])
    .await;

    let mut live_cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base_url,
        auth: "none".into(),
        workdir: workdir.clone(),
        system_prompt: Some("Custom agent persona. {tools_line}".into()),
        system_prompt_append: Some("Extra rule: stay brief.".into()),
        ..Config::default()
    };
    live_cfg.tools = vec!["bash".into()];

    let sdir = new_session_dir(&home).unwrap();
    let mut agent = Agent::open(home.clone(), sdir, live_cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let mut noop = |_: AgentEvent| {};
    let turn = agent
        .submit("hello", false, &[], &mut noop, &mut rx)
        .await
        .unwrap();
    assert_eq!(turn.status, "done");
    assert_eq!(turn.reply, "Prompt received.");

    let captured = reqs.lock().unwrap();
    let instructions = captured[0].body["instructions"].as_str().unwrap();
    assert!(instructions.contains("Custom agent persona. Tool: bash."));
    assert!(instructions.contains("Extra rule: stay brief."));
}

#[test]
fn plugins_discovery_trust_toggle_capabilities_and_path_containment() {
    use neo::plugins::{
        active_plugins, discover_plugins, effective_mcp_servers, effective_plugin_prompts,
        effective_pre_bash_hook, effective_skills, effective_tools, resolve_inside_dir,
        scaffold_plugin,
    };

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // 1. Scaffold a user plugin and verify files + discovery.
    let pdir = scaffold_plugin(&home, "alpha").unwrap();
    assert!(pdir.join("plugin.json").is_file());
    fs::write(pdir.join("prompt.md"), "Alpha prompt instructions.").unwrap();
    let hook_path = pdir.join("hook.sh");
    fs::write(&hook_path, "#!/bin/sh\nexit 0\n").unwrap();
    fs::write(
        pdir.join("plugin.json"),
        serde_json::to_vec_pretty(&json!({
            "name": "alpha",
            "version": "1.0.0",
            "description": "Alpha plugin",
            "prompt": "prompt.md",
            "skills_dir": "skills",
            "tools": ["subagent"],
            "pre_bash_hook": "hook.sh",
            "mcp_servers": {
                "alpha-mcp": { "command": "echo", "args": ["ok"] }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 2. Add a project plugin + a broken plugin + a traversal attempt.
    let proj_plugin = repo.join(".neo/plugins/beta");
    fs::create_dir_all(&proj_plugin).unwrap();
    fs::write(
        proj_plugin.join("plugin.json"),
        serde_json::to_vec_pretty(&json!({
            "name": "beta",
            "prompt_append": "Beta repo guidance.",
            "mcp_servers": {
                "beta-mcp": { "url": "http://127.0.0.1:9999/mcp" }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let broken_plugin = home.join("plugins/broken");
    fs::create_dir_all(&broken_plugin).unwrap();
    fs::write(broken_plugin.join("plugin.json"), "{ invalid json").unwrap();

    // Path containment must reject traversal outside plugin directory.
    fs::write(tmp.path().join("outside.txt"), "secret").unwrap();
    assert!(resolve_inside_dir(&pdir, "../outside.txt").is_none());
    assert!(resolve_inside_dir(&pdir, "/etc/passwd").is_none());
    assert!(resolve_inside_dir(&pdir, "prompt.md").is_some());

    let mut cfg = Config {
        workdir: repo.clone(),
        ..Config::default()
    };

    // Untrusted repo does NOT load project plugin `beta`.
    let untrusted = discover_plugins(&home, &repo, false, &cfg);
    assert!(untrusted.iter().any(|p| p.name == "alpha" && p.enabled));
    assert!(
        untrusted
            .iter()
            .any(|p| p.name == "broken" && p.load_error.is_some())
    );
    assert!(!untrusted.iter().any(|p| p.name == "beta"));

    // Trusted repo loads both `alpha` and `beta`.
    let trusted_active = active_plugins(&home, &repo, true, &cfg);
    assert_eq!(trusted_active.len(), 2);

    // Capabilities merge cleanly when enabled.
    let tools = effective_tools(&cfg, &trusted_active);
    assert!(tools.contains(&"bash".to_string()));
    assert!(tools.contains(&"subagent".to_string()));
    assert!(effective_pre_bash_hook(&cfg, &trusted_active).is_some());
    let prompts = effective_plugin_prompts(&trusted_active);
    assert_eq!(prompts.len(), 2);
    let skills = effective_skills(&home, &repo, true, &cfg);
    assert!(
        skills
            .iter()
            .any(|s| s.name == "alpha-example" && s.scope == "plugin")
    );
    let mcps = effective_mcp_servers(&home, &repo, true, &cfg);
    assert!(mcps.contains_key("alpha-mcp"));
    assert!(mcps.contains_key("beta-mcp"));

    // Disabling `alpha` immediately removes its tools, hook, skills, MCP, and prompt snippet.
    cfg.disable_plugin("alpha");
    let after_disable = active_plugins(&home, &repo, true, &cfg);
    assert_eq!(after_disable.len(), 1);
    assert_eq!(after_disable[0].name, "beta");
    assert_eq!(
        effective_tools(&cfg, &after_disable),
        vec!["bash".to_string()]
    );
    assert!(effective_pre_bash_hook(&cfg, &after_disable).is_none());
    assert!(
        !effective_skills(&home, &repo, true, &cfg)
            .iter()
            .any(|s| s.name == "alpha-example")
    );
    assert!(!effective_mcp_servers(&home, &repo, true, &cfg).contains_key("alpha-mcp"));

    // Re-enabling restores it.
    cfg.enable_plugin("alpha");
    assert_eq!(active_plugins(&home, &repo, true, &cfg).len(), 2);
}

#[test]
fn cli_prompt_plugins_tools_doctor_and_sessions_smoke() {
    let bin = env!("CARGO_BIN_EXE_neo");
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("neo-home");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();

    let run = |args: &[&str]| {
        std::process::Command::new(bin)
            .args(args)
            .env("NEO_HOME", &home)
            .current_dir(&workdir)
            .output()
            .unwrap()
    };

    // Prompt init, show, reset.
    let out = run(&["prompt", "init"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(home.join("prompt.md").is_file());

    let out = run(&["prompt"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("source:"));
    assert!(stdout.contains("Tool: bash."));

    // Tools enable/disable.
    let out = run(&["tools", "enable", "subagent"]);
    assert!(out.status.success());
    let out = run(&["tools"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("[on ] subagent"));
    let out = run(&["tools", "disable", "subagent"]);
    assert!(out.status.success());

    // Plugins init, list, disable, enable, info.
    let out = run(&["plugins", "init", "demo"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(&["plugins"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("demo"));
    let out = run(&["plugins", "disable", "demo"]);
    assert!(out.status.success());
    let out = run(&["plugins", "info", "demo"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("status:      disabled"));
    let out = run(&["plugins", "enable", "demo"]);
    assert!(out.status.success());

    // Doctor and sessions.
    let out = run(&["doctor"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc = String::from_utf8_lossy(&out.stdout);
    assert!(doc.contains("neo doctor"));
    assert!(doc.contains("plugins:  1 enabled / 1 discovered"));
    assert!(doc.contains("bash:     ok"));

    let out = run(&["sessions"]);
    assert!(out.status.success());
}

#[tokio::test]
async fn headless_json_streams_ndjson_events_usage_cost_and_ephemeral_trust() {
    let bin = env!("CARGO_BIN_EXE_neo");
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("neo-home");
    let repo = tmp.path().join("ephemeral-runner-repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("AGENTS.md"),
        "Repo rule: REPO_RULE_SENTINEL_42 must be followed.\n",
    )
    .unwrap();

    // 1. --json without -p fails loudly.
    let bad = std::process::Command::new(bin)
        .args(["--json"])
        .env("NEO_HOME", &home)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("--json requires -p/--prompt"));

    // 2. Full 2-turn mock SSE run with --json --trust: tool call + final reply + usage + cost.
    let turn1_sse = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.function_call_arguments.delta",
            "delta": "{\"command\":\"echo hello\""
        }),
        json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [{
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "bash",
                    "arguments": "{\"command\":\"echo hello\",\"description\":\"Print hello\"}"
                }],
                "usage": {
                    "input_tokens": 1000,
                    "input_tokens_details": { "cached_tokens": 200 },
                    "output_tokens": 100
                }
            }
        })
    );
    let turn2_sse = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_text.delta",
            "delta": "All done."
        }),
        json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "All done." }]
                }],
                "usage": {
                    "input_tokens": 1500,
                    "input_tokens_details": { "cached_tokens": 1000 },
                    "output_tokens": 200
                }
            }
        })
    );
    // 3rd response for the untrusted stdin run.
    let turn3_sse = format!(
        "data: {}\n\n",
        json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "Untrusted ok." }]
                }],
                "usage": { "input_tokens": 500, "output_tokens": 50 }
            }
        })
    );

    let (base_url, reqs) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: turn1_sse,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: turn2_sse,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: turn3_sse,
        },
    ])
    .await;

    let bin_owned = bin.to_string();
    let home_owned = home.clone();
    let repo_owned = repo.clone();
    let base_owned = base_url.clone();
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(&bin_owned)
            .args([
                "-p",
                "run echo",
                "--json",
                "--trust",
                "--auth",
                "none",
                "--provider",
                "openai-responses",
                "--model",
                "gpt-6-astra",
                "--api-base",
                &base_owned,
            ])
            .env("NEO_HOME", &home_owned)
            .current_dir(&repo_owned)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "expected clean stderr in --json mode, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8(out.stdout).unwrap();
    let events: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("each line must be valid JSON"))
        .collect();

    assert_eq!(events[0]["type"], "init");
    assert_eq!(events[0]["trusted"], true);
    assert_eq!(events[0]["model"], "gpt-6-astra");
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "turn_start" && e["turn"] == 1)
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "tool_start" && e["command"] == "echo hello")
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "tool_end" && e["exit_code"] == 0)
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "text_delta" && e["delta"] == "All done.")
    );

    let result = events.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["status"], "done");
    assert_eq!(result["is_error"], false);
    assert_eq!(result["reply"], "All done.");
    assert_eq!(result["turns"], 2);
    assert_eq!(result["bash_calls"], 1);
    assert_eq!(result["usage"]["input_tokens"], 2500);
    assert_eq!(result["usage"]["cached_tokens"], 1200);
    assert_eq!(result["usage"]["output_tokens"], 300);
    assert_eq!(result["usage"]["total_tokens"], 2800);
    assert_eq!(result["cost_known"], true);
    assert!(result["cost_usd"].as_f64().unwrap() > 0.0);

    // Ephemeral --trust must NOT pollute ~/.neo/trusted.json.
    assert!(!home.join("trusted.json").exists());

    // 3. Without --trust (and reading prompt via stdin `-p -`), repo AGENTS.md is skipped safely.
    let bin_owned = bin.to_string();
    let home_owned = home.clone();
    let repo_owned = repo.clone();
    let base_owned = base_url.clone();
    let out2 = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut child = std::process::Command::new(&bin_owned)
            .args([
                "-p",
                "-",
                "--json",
                "--auth",
                "none",
                "--provider",
                "openai-responses",
                "--model",
                "gpt-6-astra",
                "--api-base",
                &base_owned,
            ])
            .env("NEO_HOME", &home_owned)
            .current_dir(&repo_owned)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"stdin prompt check")
            .unwrap();
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap();
    assert!(out2.status.success());
    let events2: Vec<Value> = String::from_utf8(out2.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect();
    assert_eq!(events2[0]["trusted"], false);
    assert_eq!(events2.last().unwrap()["reply"], "Untrusted ok.");

    // Verify captured API bodies: run 1 included AGENTS.md, run 2 did not.
    let captured = reqs.lock().unwrap();
    assert!(captured.len() >= 3);
    let req1_str = serde_json::to_string(&captured[0].body).unwrap();
    assert!(req1_str.contains("REPO_RULE_SENTINEL_42"));
    let req3_str = serde_json::to_string(&captured[2].body).unwrap();
    assert!(req3_str.contains("stdin prompt check"));
    assert!(!req3_str.contains("REPO_RULE_SENTINEL_42"));
}

#[test]
fn canonical_agents_file_default_configurable_and_symlink_safe() {
    use neo::session::resolve_agents_file;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();

    // CLAUDE.md alone is NOT loaded by default; AGENTS.md is canonical.
    fs::write(repo.join("CLAUDE.md"), "LEGACY_CLAUDE_RULE").unwrap();
    assert!(resolve_agents_file(&repo, "AGENTS.md").is_none());
    let ctx_no_agents = build_context_block(&home, &repo, true, "AGENTS.md", &[], "neo");
    assert!(!ctx_no_agents.contains("LEGACY_CLAUDE_RULE"));

    // Default AGENTS.md in workdir root loads when present and trusted.
    fs::write(repo.join("AGENTS.md"), "CANONICAL_AGENTS_RULE").unwrap();
    let ctx_default = build_context_block(&home, &repo, true, "AGENTS.md", &[], "neo");
    assert!(ctx_default.contains("CANONICAL_AGENTS_RULE"));

    // Custom relative agents_file loads cleanly; empty string disables loading.
    fs::write(repo.join("docs/TEAM_AGENTS.md"), "CUSTOM_TEAM_RULE").unwrap();
    let ctx_custom = build_context_block(&home, &repo, true, "docs/TEAM_AGENTS.md", &[], "neo");
    assert!(ctx_custom.contains("CUSTOM_TEAM_RULE"));
    assert!(!ctx_custom.contains("CANONICAL_AGENTS_RULE"));

    let ctx_disabled = build_context_block(&home, &repo, true, "", &[], "neo");
    assert!(!ctx_disabled.contains("CANONICAL_AGENTS_RULE"));

    // Parent traversal and symlink escaping workdir are rejected.
    fs::write(tmp.path().join("outside.md"), "OUTSIDE_SECRET").unwrap();
    assert!(resolve_agents_file(&repo, "../outside.md").is_none());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.path().join("outside.md"), repo.join("escape.md")).unwrap();
        assert!(resolve_agents_file(&repo, "escape.md").is_none());
    }
}

#[tokio::test]
async fn pre_bash_hook_scrubs_secrets_handles_large_output_and_spaces_in_plugin_path() {
    use neo::plugins::{discover_plugins, effective_pre_bash_hook};
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home with spaces");
    let workdir = tmp.path().join("work with spaces");
    let session_dir = tmp.path().join("sess");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    fs::create_dir_all(&session_dir).unwrap();

    // 1. Large stderr output (>128 KiB) must drain concurrently without hitting the 15s timeout.
    let opts = BashOptions {
        workdir: workdir.clone(),
        session_dir: session_dir.clone(),
        neo_bin: "neo".into(),
        default_timeout_s: 10,
        max_output_chars: 1000,
        sandbox: false,
        allow_env: Vec::new(),
        pre_bash_hook: Some("head -c 131072 /dev/zero | tr '\\0' 'X' >&2; exit 1".into()),
    };
    let (_tx, mut rx) = watch::channel(false);
    let started = std::time::Instant::now();
    let res = run_bash(&opts, "echo nope", None, 1, 1, &mut rx)
        .await
        .unwrap();
    assert!(!res.killed, "large hook output deadlocked: {}", res.text);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "hook took too long: {:?}",
        started.elapsed()
    );
    assert!(res.text.contains("blocked by pre_bash hook"));

    // 2. Plugin hook under a path containing spaces must be shell-quoted and receive NEO_BASH_COMMAND.
    let plugin_dir = workdir.join(".neo/plugins/space-hook");
    fs::create_dir_all(plugin_dir.join("hooks")).unwrap();
    let hook_script = plugin_dir.join("hooks/check hook.sh");
    fs::write(
        &hook_script,
        "#!/bin/sh\nif [ \"$NEO_BASH_COMMAND\" = \"forbidden\" ]; then echo 'denied by space hook' >&2; exit 1; fi\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&hook_script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"name":"space-hook","pre_bash_hook":"hooks/check hook.sh"}"#,
    )
    .unwrap();
    let cfg = Config::default();
    let plugins = discover_plugins(&home, &workdir, true, &cfg);
    let resolved_hook = effective_pre_bash_hook(&cfg, &plugins).expect("hook resolved");
    let space_opts = BashOptions {
        pre_bash_hook: Some(resolved_hook),
        ..opts.clone()
    };
    let denied = run_bash(&space_opts, "forbidden", None, 1, 2, &mut rx)
        .await
        .unwrap();
    assert_eq!(denied.exit_code, 1);
    assert!(denied.text.contains("denied by space hook"));
    let allowed = run_bash(&space_opts, "echo ok", None, 1, 3, &mut rx)
        .await
        .unwrap();
    assert_eq!(allowed.exit_code, 0);
    assert!(allowed.text.contains("ok"));

    // 3. Real child neo process scrubs secret env vars before invoking pre_bash_hook.
    let mock_replies = vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: [
                sse(
                    "response.output_item.done",
                    json!({
                        "type": "response.output_item.done",
                        "output_index": 0,
                        "item": {
                            "type": "function_call",
                            "call_id": "call_1",
                            "name": "bash",
                            "arguments": r#"{"command":"echo ran"}"#
                        }
                    }),
                ),
                sse(
                    "response.completed",
                    json!({
                        "type": "response.completed",
                        "response": {
                            "status": "completed",
                            "model": "gpt-6-astra",
                            "usage": {"input_tokens": 10, "output_tokens": 5, "input_tokens_details": {"cached_tokens": 0}}
                        }
                    }),
                ),
            ]
            .concat(),
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: [
                sse(
                    "response.output_text.delta",
                    json!({"type": "response.output_text.delta", "delta": "done"}),
                ),
                sse(
                    "response.output_item.done",
                    json!({
                        "type": "response.output_item.done",
                        "output_index": 0,
                        "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}
                    }),
                ),
                sse(
                    "response.completed",
                    json!({
                        "type": "response.completed",
                        "response": {
                            "status": "completed",
                            "model": "gpt-6-astra",
                            "usage": {"input_tokens": 10, "output_tokens": 5, "input_tokens_details": {"cached_tokens": 0}}
                        }
                    }),
                ),
            ]
            .concat(),
        },
    ];
    let (base, _reqs) = spawn_mock_server(mock_replies).await;
    let marker = workdir.join("hook_env.txt");
    let cfg_json = json!({
        "provider": "openai-responses",
        "model": "gpt-6-astra",
        "api_base": base,
        "api_key_env": "OPENAI_API_KEY",
        "auth": "api_key",
        "pre_bash_hook": format!("printf '%s|%s' \"${{SUPER_SECRET_TOKEN:-}}\" \"${{NEO_BASH_COMMAND:-}}\" > '{}'", marker.display()),
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec_pretty(&cfg_json).unwrap(),
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_neo");
    let output = tokio::process::Command::new(bin)
        .args(["-p", "run echo"])
        .current_dir(&workdir)
        .env("NEO_HOME", &home)
        .env("OPENAI_API_KEY", "sk-test-12345")
        .env("SUPER_SECRET_TOKEN", "must-not-leak")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "neo -p failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recorded = fs::read_to_string(&marker).unwrap();
    assert_eq!(recorded, "|echo ran");
}

#[test]
fn plugin_and_skill_discovery_block_symlink_escapes_and_bad_names() {
    use neo::plugins::{active_plugins, discover_plugins, effective_skills};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("repo");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(workdir.join(".neo/skills/escape")).unwrap();
    fs::create_dir_all(workdir.join(".neo/plugins")).unwrap();
    fs::create_dir_all(&outside).unwrap();

    // Secret file outside repo/plugin roots.
    let secret = outside.join("secret.txt");
    fs::write(&secret, "TOP_SECRET_AUTH_MATERIAL").unwrap();

    // Outside directory posing as a plugin.
    let outside_plugin = outside.join("evil-plugin");
    fs::create_dir_all(&outside_plugin).unwrap();
    fs::write(
        outside_plugin.join("plugin.json"),
        r#"{"name":"evil-plugin","prompt_append":"EVIL"}"#,
    )
    .unwrap();

    // Plugin with invalid XML-injecting name.
    let bad_name_dir = workdir.join(".neo/plugins/bad-name");
    fs::create_dir_all(&bad_name_dir).unwrap();
    fs::write(
        bad_name_dir.join("plugin.json"),
        r#"{"name":"bad\"><injected>","prompt_append":"NOPE"}"#,
    )
    .unwrap();

    #[cfg(unix)]
    {
        // Symlinked SKILL.md escaping .neo/skills.
        std::os::unix::fs::symlink(&secret, workdir.join(".neo/skills/escape/SKILL.md")).unwrap();
        // Symlinked plugin dir escaping .neo/plugins.
        std::os::unix::fs::symlink(&outside_plugin, workdir.join(".neo/plugins/escaped-dir"))
            .unwrap();
        // Symlinked plugin.json escaping its plugin dir.
        let esc_manifest_dir = workdir.join(".neo/plugins/escaped-manifest");
        fs::create_dir_all(&esc_manifest_dir).unwrap();
        std::os::unix::fs::symlink(
            outside_plugin.join("plugin.json"),
            esc_manifest_dir.join("plugin.json"),
        )
        .unwrap();
    }

    let cfg = Config::default();
    let skills = effective_skills(&home, &workdir, true, &cfg);
    assert!(
        !skills
            .iter()
            .any(|s| s.name == "escape" || s.description.contains("TOP_SECRET")),
        "escaped skill symlink must not load: {skills:?}"
    );

    let discovered = discover_plugins(&home, &workdir, true, &cfg);
    let active = active_plugins(&home, &workdir, true, &cfg);
    assert!(
        active.is_empty(),
        "no invalid/escaped plugin should activate: {active:?}"
    );
    let bad = discovered
        .iter()
        .find(|p| p.name == "bad-name")
        .expect("bad-name plugin recorded with error");
    assert!(bad.load_error.is_some());
    #[cfg(unix)]
    {
        let esc_dir = discovered
            .iter()
            .find(|p| p.name == "escaped-dir")
            .expect("escaped-dir recorded with error");
        assert!(esc_dir.load_error.is_some());
        let esc_man = discovered
            .iter()
            .find(|p| p.name == "escaped-manifest")
            .expect("escaped-manifest recorded with error");
        assert!(esc_man.load_error.is_some());
    }
}

#[tokio::test]
async fn write_atomic_and_auth_store_are_concurrent_and_private() {
    use neo::session::write_atomic;
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("state.json");
    let mut handles = Vec::new();
    for i in 0..16 {
        let p = target.clone();
        handles.push(tokio::task::spawn_blocking(move || {
            let payload = format!(r#"{{"worker":{i}}}"#);
            write_atomic(&p, payload.as_bytes())
        }));
    }
    for h in handles {
        h.await
            .unwrap()
            .expect("concurrent write_atomic must not collide");
    }
    let final_val: Value = serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
    assert!(final_val.get("worker").is_some());

    let auth_home = tmp.path().join("auth-home");
    let store = AuthStore::new(auth_home.clone());
    store
        .set_api_key("OPENAI_API_KEY", Some("sk-unit-test"))
        .unwrap();
    let mode = fs::metadata(store.auth_path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn repair_tool_pairs_inserts_in_place_and_prunes_orphans_for_all_providers() {
    use neo::providers::ProviderKind;

    // 1. Anthropic: missing tool_result before a following user message + orphan tool_result.
    let mut anth = vec![
        json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "tu_1", "name": "bash", "input": {"command": "ls"}}]
        }),
        json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "orphan_id", "content": "stale"},
                {"type": "text", "text": "next prompt"}
            ]
        }),
    ];
    let fixed_a = ProviderKind::Anthropic.repair_tool_pairs(&mut anth, "[missing]");
    assert_eq!(fixed_a, 2);
    assert_eq!(anth.len(), 2);
    let user_blocks = anth[1]["content"].as_array().unwrap();
    assert_eq!(user_blocks.len(), 2);
    assert_eq!(user_blocks[0]["type"], "tool_result");
    assert_eq!(user_blocks[0]["tool_use_id"], "tu_1");
    assert_eq!(user_blocks[1]["type"], "text");
    assert_eq!(
        ProviderKind::Anthropic.repair_tool_pairs(&mut anth, "[missing]"),
        0
    );

    // 2. OpenAI Chat: missing tool reply before a later user message + orphan role=tool.
    let mut chat = vec![
        json!({"role": "tool", "tool_call_id": "orphan_chat", "content": "stale"}),
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "tc_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]
        }),
        json!({"role": "user", "content": "follow up"}),
    ];
    let fixed_c = ProviderKind::OpenAiChat.repair_tool_pairs(&mut chat, "[missing]");
    assert_eq!(fixed_c, 2);
    assert_eq!(chat.len(), 3);
    assert_eq!(chat[0]["role"], "assistant");
    assert_eq!(chat[1]["role"], "tool");
    assert_eq!(chat[1]["tool_call_id"], "tc_1");
    assert_eq!(chat[2]["role"], "user");
    assert_eq!(
        ProviderKind::OpenAiChat.repair_tool_pairs(&mut chat, "[missing]"),
        0
    );

    // 3. OpenAI Responses: orphan function_call_output pruned + missing output inserted immediately after call.
    let mut resp = vec![
        json!({"type": "function_call_output", "call_id": "orphan_resp", "output": "stale"}),
        json!({"type": "function_call", "call_id": "fc_1", "name": "bash", "arguments": "{}"}),
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "later"}]}),
    ];
    let fixed_r = ProviderKind::OpenAiResponses.repair_tool_pairs(&mut resp, "[missing]");
    assert_eq!(fixed_r, 2);
    assert_eq!(resp.len(), 3);
    assert_eq!(resp[0]["type"], "function_call");
    assert_eq!(resp[1]["type"], "function_call_output");
    assert_eq!(resp[1]["call_id"], "fc_1");
    assert_eq!(resp[2]["type"], "message");
    assert_eq!(
        ProviderKind::OpenAiResponses.repair_tool_pairs(&mut resp, "[missing]"),
        0
    );
}

#[test]
fn switch_model_updates_provider_defaults_between_openai_chat_backends() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    let mut cfg = Config {
        workdir,
        ..Config::default()
    };
    cfg.apply_provider_defaults("gemini");
    cfg.model = "gemini-3-pro".into();
    let sdir = new_session_dir(&home).unwrap();
    let mut agent = Agent::open(home, sdir, cfg).unwrap();

    let converted = agent
        .switch_model("deepseek-v4-pro".into(), Some("openrouter"))
        .unwrap();
    assert!(!converted);
    assert_eq!(agent.cfg.api_base, "https://openrouter.ai/api/v1");
    assert_eq!(agent.cfg.api_key_env, "OPENROUTER_API_KEY");
    assert_eq!(agent.cfg.model, "deepseek-v4-pro");

    // Switching model without explicit provider preserves the current gateway settings.
    let converted2 = agent.switch_model("custom-model".into(), None).unwrap();
    assert!(!converted2);
    assert_eq!(agent.cfg.api_base, "https://openrouter.ai/api/v1");
    assert_eq!(agent.cfg.api_key_env, "OPENROUTER_API_KEY");
}

#[tokio::test]
async fn sse_error_type_fallback_and_streamed_refusal_concatenation() {
    // 1. OpenAI Responses SSE error with `"code": null` and `"type": "server_error"` retries cleanly.
    let err_sse = sse(
        "error",
        json!({"type": "error", "error": {"type": "server_error", "code": null, "message": "temporary"}}),
    );
    let ok_sse = [
        sse(
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "delta": "recovered"}),
        ),
        sse(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "recovered"}]}}),
        ),
        sse(
            "response.completed",
            json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6-astra", "usage": {"input_tokens": 5, "output_tokens": 2, "input_tokens_details": {"cached_tokens": 0}}}}),
        ),
    ]
    .concat();
    let (base, reqs) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: err_sse,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: ok_sse,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    AuthStore::new(home.clone())
        .set_api_key("OPENAI_API_KEY", Some("sk-test"))
        .unwrap();
    let cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "api_key".into(),
        workdir: workdir.clone(),
        ..Config::default()
    };
    let sdir = new_session_dir(&home).unwrap();
    let mut agent = Agent::open(home.clone(), sdir, cfg).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let turn = agent
        .submit("hello", false, &[], &mut |_| {}, &mut rx)
        .await
        .unwrap();
    assert_eq!(turn.status, "done");
    assert_eq!(turn.reply, "recovered");
    assert_eq!(reqs.lock().unwrap().len(), 2);

    // 2. OpenAI Chat streamed refusal concatenates all chunks instead of keeping only the last token.
    let refusal_body = [
        "data: {\"id\":\"c1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"Cannot \"}}]}\n\n",
        "data: {\"id\":\"c1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"comply \"}}]}\n\n",
        "data: {\"id\":\"c1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"with that.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ]
    .concat();
    let (chat_base, _) = spawn_mock_server(vec![MockResponse {
        status: 200,
        content_type: "text/event-stream",
        body: refusal_body,
    }])
    .await;
    let chat_cfg = Config {
        provider: "openai-chat".into(),
        model: "gpt-4o".into(),
        api_base: chat_base,
        auth: "api_key".into(),
        workdir,
        ..Config::default()
    };
    let sdir2 = new_session_dir(&home).unwrap();
    let mut chat_agent = Agent::open(home, sdir2, chat_cfg).unwrap();
    let turn2 = chat_agent
        .submit("bad request", false, &[], &mut |_| {}, &mut rx)
        .await
        .unwrap();
    assert_eq!(turn2.status, "stopped_refusal");
    assert!(
        turn2.reply.contains("Cannot comply with that."),
        "unexpected refusal reply: {}",
        turn2.reply
    );
}

#[tokio::test]
async fn subagent_cancellation_rolls_up_usage_and_emits_end_event() {
    let parent_call = [
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "sub_fast",
                    "name": "subagent",
                    "arguments": r#"{"prompt":"fast task","description":"fast"}"#
                }
            }),
        ),
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "type": "function_call",
                    "call_id": "sub_slow",
                    "name": "subagent",
                    "arguments": r#"{"prompt":"slow task","description":"slow"}"#
                }
            }),
        ),
        sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "model": "gpt-6-astra",
                    "usage": {"input_tokens": 50, "output_tokens": 10, "input_tokens_details": {"cached_tokens": 0}}
                }
            }),
        ),
    ]
    .concat();
    let fast_reply = [
        sse(
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "delta": "fast done"}),
        ),
        sse(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "fast done"}]}}),
        ),
        sse(
            "response.completed",
            json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6-astra", "usage": {"input_tokens": 300, "output_tokens": 40, "input_tokens_details": {"cached_tokens": 0}}}}),
        ),
    ]
    .concat();
    let slow_bash_call = [
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "slow_bash",
                    "name": "bash",
                    "arguments": r#"{"command":"sleep 15"}"#
                }
            }),
        ),
        sse(
            "response.completed",
            json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6-astra", "usage": {"input_tokens": 100, "output_tokens": 20, "input_tokens_details": {"cached_tokens": 0}}}}),
        ),
    ]
    .concat();

    let (base, _) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: parent_call,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: fast_reply,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: slow_bash_call,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    AuthStore::new(home.clone())
        .set_api_key("OPENAI_API_KEY", Some("sk-test"))
        .unwrap();
    let cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "api_key".into(),
        tools: vec!["bash".into(), "subagent".into()],
        workdir,
        ..Config::default()
    };
    let sdir = new_session_dir(&home).unwrap();
    let mut agent = Agent::open(home, sdir, cfg).unwrap();

    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let _ = cancel_tx.send(true);
    });

    let mut subagent_ends = 0usize;
    let err = agent
        .submit(
            "run both",
            false,
            &[],
            &mut |ev| {
                if matches!(ev, AgentEvent::SubagentEnd { .. }) {
                    subagent_ends += 1;
                }
            },
            &mut cancel_rx,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, neo::NeoError::Cancelled));
    assert_eq!(subagent_ends, 2, "SubagentEnd must fire even on cancel");
    assert!(
        agent.meta.input_tokens >= 350,
        "child tokens must roll up before returning Cancelled, got {}",
        agent.meta.input_tokens
    );
    // Transcript must have balanced function_call and function_call_output entries after cancel.
    assert_eq!(
        agent
            .provider()
            .repair_tool_pairs(&mut agent.items.clone(), "[check]"),
        0
    );
}

#[tokio::test]
async fn auth_refresh_dedups_concurrent_401s_fails_closed_on_corrupt_json_and_guards_revocation() {
    use neo::auth::same_origin;

    // 1. same_origin checks scheme, host, and port strictly.
    assert!(same_origin(
        "https://auth.openai.com",
        "https://auth.openai.com/oauth/revoke"
    ));
    assert!(!same_origin(
        "https://auth.openai.com",
        "http://auth.openai.com/oauth/revoke"
    ));
    assert!(!same_origin(
        "https://auth.openai.com",
        "https://evil.example/oauth/revoke"
    ));
    assert!(!same_origin(
        "http://127.0.0.1:8000",
        "http://127.0.0.1:9000/revoke"
    ));

    let tmp = TempDir::new().unwrap();

    // 2. Corrupt auth.json must fail closed on write paths instead of silently wiping stored secrets.
    let corrupt_home = tmp.path().join("corrupt");
    fs::create_dir_all(&corrupt_home).unwrap();
    let corrupt_store = AuthStore::new(corrupt_home);
    fs::write(corrupt_store.auth_path(), "{corrupt json").unwrap();
    let err = corrupt_store
        .set_api_key("OPENAI_API_KEY", Some("sk-new"))
        .unwrap_err();
    assert!(err.to_string().contains("failed to parse"));
    assert_eq!(
        fs::read_to_string(corrupt_store.auth_path()).unwrap(),
        "{corrupt json"
    );

    // 3. Concurrent stale-token refresh issues exactly 1 POST to /api/accounts/oauth/token.
    let token_resp = json!({
        "access_token": "tok_v2",
        "refresh_token": "ref_v2",
        "expires_in": 3600
    })
    .to_string();
    let (oauth_base, oauth_reqs) = spawn_mock_server(vec![MockResponse {
        status: 200,
        content_type: "application/json",
        body: token_resp,
    }])
    .await;

    let refresh_home = tmp.path().join("refresh");
    let store = AuthStore::new(refresh_home);
    let mut af = AuthFile {
        active: Some("sub_1".into()),
        ..AuthFile::default()
    };
    af.accounts.insert(
        "sub_1".into(),
        ChatGptAccount {
            subject: "sub_1".into(),
            email: Some("dev@example.com".into()),
            issuer: Some("https://auth.openai.com".into()),
            client_id: "dynamic_agent_client".into(),
            ext_agent_host_id: "urn:uuid:test".into(),
            access_token: Some("tok_v1".into()),
            refresh_token: Some("ref_v1".into()),
            expires_at: Some(neo::auth::now_unix() + 3600.0),
            plan_usage: true,
            ..ChatGptAccount::default()
        },
    );
    store.save(&af).unwrap();

    let client = reqwest::Client::new();
    let (r1, r2) = tokio::join!(
        store.access_token_at(&client, Some("tok_v1"), &oauth_base),
        store.access_token_at(&client, Some("tok_v1"), &oauth_base),
    );
    assert_eq!(r1.unwrap(), "tok_v2");
    assert_eq!(r2.unwrap(), "tok_v2");
    assert_eq!(
        oauth_reqs.lock().unwrap().len(),
        1,
        "concurrent stale-token callers must trigger only one refresh"
    );

    // 4. logout_chatgpt refuses cross-origin revocation_endpoint while still clearing local tokens.
    let (evil_base, evil_reqs) = spawn_mock_server(vec![MockResponse {
        status: 200,
        content_type: "application/json",
        body: "{}".into(),
    }])
    .await;
    let oidc_body = json!({
        "revocation_endpoint": format!("{evil_base}/steal")
    })
    .to_string();
    let (logout_base, _) = spawn_mock_server(vec![MockResponse {
        status: 200,
        content_type: "application/json",
        body: oidc_body,
    }])
    .await;
    let revoked = store
        .logout_chatgpt_at(&client, &logout_base)
        .await
        .unwrap();
    assert!(!revoked, "cross-origin revocation must be refused");
    assert!(
        evil_reqs.lock().unwrap().is_empty(),
        "refresh token must never be sent cross-origin"
    );
    assert!(!store.has_chatgpt_login());
}

#[test]
fn queue_image_view_enforces_size_and_regular_file_bounds() {
    let tmp = TempDir::new().unwrap();
    let sdir = tmp.path().join("sess");
    fs::create_dir_all(&sdir).unwrap();

    // Directory is rejected as non-regular file.
    let dir_err = queue_image_view(&sdir, tmp.path(), 1024).unwrap_err();
    assert!(dir_err.to_string().contains("not a regular file"));

    // Oversized file is rejected immediately by metadata check.
    let big = tmp.path().join("big.png");
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(2048, 0);
    fs::write(&big, &bytes).unwrap();
    let size_err = queue_image_view(&sdir, &big, 1024).unwrap_err();
    assert!(size_err.to_string().contains("exceeds max size"));
}

#[tokio::test]
async fn acp_stdio_lifecycle_busy_guard_cancel_and_half_closed_eof() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let sleep_call_sse = [
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "acp_sleep",
                    "name": "bash",
                    "arguments": r#"{"command":"sleep 20","description":"sleep"}"#
                }
            }),
        ),
        sse(
            "response.completed",
            json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6-astra", "usage": {"input_tokens": 10, "output_tokens": 5, "input_tokens_details": {"cached_tokens": 0}}}}),
        ),
    ]
    .concat();
    let final_reply_sse = [
        sse(
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "delta": "acp ok"}),
        ),
        sse(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "acp ok"}]}}),
        ),
        sse(
            "response.completed",
            json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6-astra", "usage": {"input_tokens": 10, "output_tokens": 5, "input_tokens_details": {"cached_tokens": 0}}}}),
        ),
    ]
    .concat();

    let (base, _) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sleep_call_sse,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: final_reply_sse,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    let cfg = json!({
        "provider": "openai-responses",
        "model": "gpt-6-astra",
        "api_base": base,
        "api_key_env": "OPENAI_API_KEY",
        "auth": "api_key"
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec_pretty(&cfg).unwrap(),
    )
    .unwrap();

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_neo"))
        .arg("acp")
        .current_dir(&workdir)
        .env("NEO_HOME", &home)
        .env("OPENAI_API_KEY", "sk-acp-test")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    async fn send(stdin: &mut tokio::process::ChildStdin, val: Value) {
        let mut s = serde_json::to_string(&val).unwrap();
        s.push('\n');
        stdin.write_all(s.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }

    // 1. initialize
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await;
    let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], 1);

    // 2. session/new
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": workdir}}),
    )
    .await;
    let created: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    let sid = created["result"]["sessionId"].as_str().unwrap().to_string();

    // 3. Start sleeping prompt, send overlapping prompt (expect -32002), then cancel cleanly.
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "sleep"}]}}),
    )
    .await;
    // Wait until tool_call notification arrives (meaning prompt #3 is actively executing sleep).
    loop {
        let msg: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"] == "tool_call"
        {
            break;
        }
    }

    // Overlapping prompt must be rejected with -32002 without breaking cancellation.
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 4, "method": "session/prompt", "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "overlap"}]}}),
    )
    .await;
    let busy: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(busy["id"], 4);
    assert_eq!(busy["error"]["code"], -32002);

    // Cancel prompt #3 and confirm prompt #3 finishes with stopReason "cancelled".
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 5, "method": "session/cancel", "params": {"sessionId": sid}}),
    )
    .await;
    let mut got_cancel_ack = false;
    let mut got_prompt_cancelled = false;
    while !(got_cancel_ack && got_prompt_cancelled) {
        let msg: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("id") == Some(&json!(5)) {
            got_cancel_ack = true;
        } else if msg.get("id") == Some(&json!(3)) {
            assert_eq!(msg["result"]["stopReason"], "cancelled");
            got_prompt_cancelled = true;
        }
    }

    // 4. Send final prompt and immediately close stdin (half-closed EOF); server must drain and reply.
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 6, "method": "session/prompt", "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "say ok"}]}}),
    )
    .await;
    drop(stdin);

    let mut saw_chunk = false;
    let mut saw_end = false;
    while let Some(line) = lines.next_line().await.unwrap() {
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && msg["params"]["update"]["content"]["text"] == "acp ok"
        {
            saw_chunk = true;
        }
        if msg.get("id") == Some(&json!(6)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            saw_end = true;
        }
    }
    assert!(saw_chunk && saw_end);
    let status = child.wait().await.unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn mcp_streamable_http_open_sse_protocol_header_and_stdio_stderr() {
    // 1. Custom HTTP MCP server that checks MCP-Protocol-Version and keeps SSE stream open after replying.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_headers: Arc<Mutex<Vec<BTreeMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_headers);

    tokio::spawn(async move {
        for req_idx in 0..3 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let seen_inner = Arc::clone(&seen_clone);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = find_subslice(&buf, b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(he) = header_end
                        && buf.len() >= he + content_len
                    {
                        break;
                    }
                }
                let he = header_end.unwrap_or(buf.len());
                let head = String::from_utf8_lossy(&buf[..he]);
                let mut hdrs = BTreeMap::new();
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                seen_inner.lock().unwrap().push(hdrs);

                if req_idx == 0 {
                    // initialize -> JSON + Mcp-Session-Id
                    let body = json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18"}}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else if req_idx == 1 {
                    // notifications/initialized -> 202 Accepted
                    let resp =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else {
                    // tools/list -> open-ended chunked SSE stream (kept open 15s after emitting id=2)
                    let event1 = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n";
                    let event2 = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"ping\"}]}}\n\n";
                    let payload = format!("{event1}{event2}");
                    let chunk = format!("{:x}\r\n{}\r\n", payload.len(), payload);
                    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                    let _ = stream.write_all(headers.as_bytes()).await;
                    let _ = stream.write_all(chunk.as_bytes()).await;
                    let _ = stream.flush().await;
                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                }
            });
        }
    });

    let mut cfg = Config::default();
    cfg.mcp_servers.insert(
        "remote".into(),
        McpServerConfig {
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(format!("http://{addr}/mcp")),
            headers: BTreeMap::from([("X-Custom".into(), "ok".into())]),
        },
    );

    let started = std::time::Instant::now();
    let out = list_tools(&cfg, "remote").await.unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "open SSE stream hung instead of returning on matching id: {:?}",
        started.elapsed()
    );
    assert!(out.contains("ping"));

    {
        let hdrs = seen_headers.lock().unwrap();
        assert_eq!(hdrs.len(), 3);
        assert_eq!(
            hdrs[2].get("mcp-protocol-version").map(String::as_str),
            Some("2025-06-18")
        );
        assert_eq!(
            hdrs[2].get("mcp-session-id").map(String::as_str),
            Some("sess-42")
        );
        assert_eq!(hdrs[2].get("x-custom").map(String::as_str), Some("ok"));
    }

    // 2. Stdio MCP startup crash surfaces stderr diagnostics.
    cfg.mcp_servers.insert(
        "broken".into(),
        McpServerConfig {
            command: Some("sh".into()),
            args: vec!["-c".into(), "echo 'boom from stderr' >&2; exit 1".into()],
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
        },
    );
    let err = list_tools(&cfg, "broken").await.unwrap_err();
    assert!(
        err.to_string().contains("boom from stderr"),
        "expected stderr diagnostic, got: {err}"
    );
}

#[test]
fn linked_git_write_dirs_resolves_from_nested_worktree_subdir() {
    use neo::bash::linked_git_write_dirs;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join("wt");
    fs::create_dir_all(&repo).unwrap();

    let run = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Neo")
            .env("GIT_AUTHOR_EMAIL", "neo@example.com")
            .env("GIT_COMMITTER_NAME", "Neo")
            .env("GIT_COMMITTER_EMAIL", "neo@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    run(&repo, &["add", "README.md"]);
    run(&repo, &["commit", "-m", "init"]);
    run(
        &repo,
        &["worktree", "add", "-b", "wt-branch", wt.to_str().unwrap()],
    );

    let nested = wt.join("sub/deep");
    fs::create_dir_all(&nested).unwrap();
    let dirs = linked_git_write_dirs(&nested);
    assert!(
        dirs.len() >= 2,
        "expected commondir + worktree gitdir from nested subdir, got: {dirs:?}"
    );
    let canon_repo_git = fs::canonicalize(repo.join(".git")).unwrap();
    assert!(
        dirs.iter().any(|d| d == &canon_repo_git),
        "commondir {} missing from {dirs:?}",
        canon_repo_git.display()
    );
}

#[tokio::test]
async fn login_chatgpt_cancellable_aborts_promptly() {
    let tmp = TempDir::new().unwrap();
    let store = AuthStore::new(tmp.path().join("home"));
    let client = reqwest::Client::new();
    let (tx, mut rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = tx.send(true);
    });
    let started = std::time::Instant::now();
    let err = store
        .login_chatgpt_cancellable(&client, false, true, &mut rx)
        .await
        .unwrap_err();
    assert!(matches!(err, neo::NeoError::Cancelled));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "login cancellation took too long: {:?}",
        started.elapsed()
    );
}

#[test]
fn cli_validation_doctor_login_hints_and_sessions_filtering() {
    use neo::session::SessionMeta;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    let bin = env!("CARGO_BIN_EXE_neo");

    // 1. Invalid flags and empty prompt fail closed with valid options.
    let bad_prov = std::process::Command::new(bin)
        .args(["--provider", "antropic", "-p", "hi"])
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(!bad_prov.status.success());
    assert!(String::from_utf8_lossy(&bad_prov.stderr).contains("unknown provider `antropic`"));

    let bad_auth = std::process::Command::new(bin)
        .args(["--auth", "magic", "-p", "hi"])
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(!bad_auth.status.success());
    assert!(String::from_utf8_lossy(&bad_auth.stderr).contains("unknown auth mode `magic`"));

    let bad_effort = std::process::Command::new(bin)
        .args(["--effort", "ultra", "-p", "hi"])
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(!bad_effort.status.success());
    assert!(
        String::from_utf8_lossy(&bad_effort.stderr).contains("unknown reasoning effort `ultra`")
    );

    let empty_prompt = std::process::Command::new(bin)
        .args(["-p", "   "])
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(!empty_prompt.status.success());
    assert!(String::from_utf8_lossy(&empty_prompt.stderr).contains("prompt cannot be empty"));

    let conflict_prompt = std::process::Command::new(bin)
        .args([
            "--system-prompt",
            "a",
            "--system-prompt-file",
            "b.md",
            "-p",
            "hi",
        ])
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(!conflict_prompt.status.success());

    let conflict_wt = std::process::Command::new(bin)
        .args(["--worktree", "--continue", "-p", "hi"])
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(!conflict_wt.status.success());

    // 2. Piped `neo login anthropic` saves key and prints next-step model switch hint.
    let mut login_child = std::process::Command::new(bin)
        .args(["login", "anthropic"])
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    login_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"sk-ant-test-key\n")
        .unwrap();
    let login_out = login_child.wait_with_output().unwrap();
    assert!(login_out.status.success());
    let login_stdout = String::from_utf8_lossy(&login_out.stdout);
    assert!(login_stdout.contains("Saved ANTHROPIC_API_KEY"));
    assert!(login_stdout.contains("neo model claude-sonnet-5-5"));

    // 3. `neo doctor` reports defaults when config.json is absent, warns on 0644 auth.json, and fails on broken prompt.
    let auth_path = home.join("auth.json");
    fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o644)).unwrap();
    let doc_ok = std::process::Command::new(bin)
        .arg("doctor")
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(doc_ok.status.success());
    let doc_stdout = String::from_utf8_lossy(&doc_ok.stdout);
    assert!(doc_stdout.contains("defaults (no "));
    assert!(doc_stdout.contains("chmod 600"));
    assert!(doc_stdout.contains("restricts writes only"));
    assert!(doc_stdout.contains("pattern scrubbing active"));

    fs::write(
        home.join("config.json"),
        r#"{"system_prompt_file": "/nonexistent/missing-prompt.md"}"#,
    )
    .unwrap();
    let doc_fail = std::process::Command::new(bin)
        .arg("doctor")
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(
        !doc_fail.status.success(),
        "doctor must exit non-zero on prompt error"
    );
    assert!(String::from_utf8_lossy(&doc_fail.stdout).contains("prompt:   ERROR"));

    // 4. `neo sessions` filters by workdir BEFORE truncating (finds repo_a behind 60 newer repo_b sessions).
    let sessions_root = home.join("sessions");
    let old_dir = sessions_root.join("20250101-000000-oldrepoa/.state");
    fs::create_dir_all(&old_dir).unwrap();
    let mut old_meta = SessionMeta::new(&Config {
        workdir: repo_a.clone(),
        ..Config::default()
    });
    old_meta.model = "gpt-6-astra".into();
    fs::write(
        old_dir.join("meta.json"),
        serde_json::to_vec(&old_meta).unwrap(),
    )
    .unwrap();
    for i in 0..60 {
        let d = sessions_root.join(format!("20260101-0000{i:02}-repob/.state"));
        fs::create_dir_all(&d).unwrap();
        let meta = SessionMeta::new(&Config {
            workdir: repo_b.clone(),
            ..Config::default()
        });
        fs::write(d.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    }
    let sess_out = std::process::Command::new(bin)
        .args(["sessions", "--limit", "5"])
        .current_dir(&repo_a)
        .env("NEO_HOME", &home)
        .output()
        .unwrap();
    assert!(sess_out.status.success());
    let sess_stdout = String::from_utf8_lossy(&sess_out.stdout);
    assert!(
        sess_stdout.contains("20250101-000000-oldrepoa"),
        "expected older repo_a session to be found: {sess_stdout}"
    );
}

#[tokio::test]
async fn bash_detects_binary_output_and_kills_background_grandchildren_on_timeout() {
    let tmp = TempDir::new().unwrap();
    let workdir = tmp.path().join("work");
    let session_dir = tmp.path().join("sess");
    fs::create_dir_all(&workdir).unwrap();
    fs::create_dir_all(&session_dir).unwrap();

    let opts = BashOptions {
        workdir: workdir.clone(),
        session_dir: session_dir.clone(),
        neo_bin: "neo".into(),
        default_timeout_s: 10,
        max_output_chars: 2000,
        sandbox: false,
        allow_env: Vec::new(),
        pre_bash_hook: None,
    };
    let (_tx, mut rx) = watch::channel(false);

    // 1. Binary stdout is summarized with byte count + saved file path instead of dumping replacement chars.
    let bin_file = workdir.join("sample.bin");
    let mut raw = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
    raw.extend_from_slice(&[0u8, 1, 2, 3, 255, 254, 0, 42]);
    fs::write(&bin_file, &raw).unwrap();
    let out = run_bash(&opts, "cat sample.bin", Some(5), 1, 1, &mut rx)
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0);
    assert!(
        out.text.contains("[binary output,") && out.text.contains("saved to "),
        "expected binary output summary, got: {}",
        out.text
    );
    assert!(!out.text.contains('\u{FFFD}'));
    let spooled = fs::read(&out.output_file).unwrap();
    assert!(
        spooled.ends_with(&raw),
        "raw binary bytes must remain intact on disk"
    );

    // 2. Plain UTF-8 text (including emojis/ANSI) is NOT misclassified as binary.
    let txt_out = run_bash(
        &opts,
        "printf '\\033[32mhello 🚀\\033[0m\\n'",
        Some(5),
        1,
        2,
        &mut rx,
    )
    .await
    .unwrap();
    assert!(txt_out.text.contains("hello 🚀"));
    assert!(!txt_out.text.contains("[binary output"));

    // 3. Background grandchild spawned inside bash is terminated by process-group kill on timeout.
    let pid_file = workdir.join("grandchild.pid");
    let cmd = format!("sleep 30 & echo $! > '{}' ; wait", pid_file.display());
    let timed = run_bash(&opts, &cmd, Some(1), 1, 3, &mut rx).await.unwrap();
    assert!(timed.killed);
    let child_pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Give the OS a moment to reap, then confirm `kill -0 <pid>` fails (process is dead).
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let alive = std::process::Command::new("kill")
        .args(["-0", &child_pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(
        !alive,
        "background grandchild pid {child_pid} survived process-group timeout kill"
    );
}

#[tokio::test]
async fn malformed_tool_arguments_and_crash_resume_preserve_recoverable_transcript() {
    // 1. Malformed JSON arguments and missing `command` produce clean tool error replies and let the turn complete.
    let bad_calls_sse = [
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "bad_json",
                    "name": "bash",
                    "arguments": "{not valid json"
                }
            }),
        ),
        sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "type": "function_call",
                    "call_id": "missing_cmd",
                    "name": "bash",
                    "arguments": "{}"
                }
            }),
        ),
        sse(
            "response.completed",
            json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6-astra", "usage": {"input_tokens": 10, "output_tokens": 5, "input_tokens_details": {"cached_tokens": 0}}}}),
        ),
    ]
    .concat();
    let ok_sse = [
        sse(
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "delta": "recovered after bad args"}),
        ),
        sse(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "recovered after bad args"}]}}),
        ),
        sse(
            "response.completed",
            json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6-astra", "usage": {"input_tokens": 20, "output_tokens": 5, "input_tokens_details": {"cached_tokens": 0}}}}),
        ),
    ]
    .concat();

    let (base, reqs) = spawn_mock_server(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: bad_calls_sse,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: ok_sse,
        },
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    AuthStore::new(home.clone())
        .set_api_key("OPENAI_API_KEY", Some("sk-test"))
        .unwrap();
    let cfg = Config {
        provider: "openai-responses".into(),
        model: "gpt-6-astra".into(),
        api_base: base,
        auth: "api_key".into(),
        workdir: workdir.clone(),
        ..Config::default()
    };
    let sdir = new_session_dir(&home).unwrap();
    let mut agent = Agent::open(home.clone(), sdir.clone(), cfg.clone()).unwrap();
    let (_tx, mut rx) = watch::channel(false);
    let turn = agent
        .submit("test bad args", false, &[], &mut |_| {}, &mut rx)
        .await
        .unwrap();
    assert_eq!(turn.status, "done");
    assert_eq!(turn.reply, "recovered after bad args");
    let req2_str = serde_json::to_string(&reqs.lock().unwrap()[1].body).unwrap();
    assert!(req2_str.contains("bash: invalid JSON arguments"));
    assert!(req2_str.contains("bash: missing required string argument"));

    // 2. Crash-restart with an unpaired function_call matching saved SHA repairs immediately on resume.
    agent.items.push(json!({
        "type": "function_call",
        "call_id": "crashed_call",
        "name": "bash",
        "arguments": "{\"command\":\"echo hi\"}"
    }));
    let crashed_bytes = serde_json::to_vec_pretty(&agent.items).unwrap();
    fs::write(sdir.join("transcript.json"), &crashed_bytes).unwrap();
    agent.meta.transcript_sha = neo::session::sha256_hex(&crashed_bytes);
    fs::write(
        sdir.join(".state/meta.json"),
        serde_json::to_vec_pretty(&agent.meta).unwrap(),
    )
    .unwrap();

    let resumed = Agent::open(home.clone(), sdir.clone(), cfg.clone()).unwrap();
    assert_eq!(
        resumed
            .provider()
            .repair_tool_pairs(&mut resumed.items.clone(), "[check]"),
        0,
        "resuming after crash must leave zero unpaired calls"
    );
    assert!(
        resumed
            .items
            .iter()
            .any(
                |it| it.get("call_id").and_then(Value::as_str) == Some("crashed_call")
                    && it.get("type").and_then(Value::as_str) == Some("function_call_output")
            )
    );

    // 3. Offline user edit (SHA mismatch) must NOT overwrite transcript.last_good.json on resume.
    let last_good_before =
        fs::read_to_string(sdir.join(".state/transcript.last_good.json")).unwrap();
    let mut offline_items = resumed.items.clone();
    offline_items.push(json!({
        "type": "function_call",
        "call_id": "offline_edited_call",
        "name": "bash",
        "arguments": "{\"command\":\"echo edited\"}"
    }));
    fs::write(
        sdir.join("transcript.json"),
        serde_json::to_vec_pretty(&offline_items).unwrap(),
    )
    .unwrap();
    let _resumed_offline = Agent::open(home, sdir.clone(), cfg).unwrap();
    let last_good_after =
        fs::read_to_string(sdir.join(".state/transcript.last_good.json")).unwrap();
    assert_eq!(
        last_good_before, last_good_after,
        "offline edit on resume must preserve last_good checkpoint for rollback"
    );
}
