use super::codex::parse_codex_stream;
use super::responses::{to_input, InputItem};
use super::*;
use crate::testserver::{env_lock, http_date_in, test_http_client, Reply, TestServer};
use neo_llm::{ContentBlock, ImageSource, Input, Message, Role, SystemBlock, ToolSpec, Usage};
use serde_json::value::RawValue;
use serde_json::Value;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

fn input(value: Value) -> Input {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn raw_block(text: &str) -> ContentBlock {
    ContentBlock::raw(RawValue::from_string(text.to_string()).unwrap())
}

fn bash(id: &str, cmd: &str) -> ContentBlock {
    ContentBlock::tool_use(id, "bash", input(json!({"cmd": cmd})))
}

fn result(id: &str, content: &str) -> Message {
    Message::new(
        Role::User,
        vec![ContentBlock::tool_result(id, content, false)],
    )
}

fn assistant(content: Vec<ContentBlock>) -> Message {
    Message::new(Role::Assistant, content)
}

/// The input items as the JSON they are sent as.
fn wire(messages: &[Message]) -> Value {
    serde_json::to_value(to_input(messages)).unwrap()
}

fn decode(body: &str) -> Result<Response, Error> {
    to_response(ApiResponse::decode(body).unwrap())
}

fn test_client(server: &TestServer) -> Client {
    Client {
        api_key: "test".into(),
        endpoint: server.url(),
        http: test_http_client(),
        max_retries: 3,
        base_delay: Duration::from_millis(1),
    }
}

fn model_request() -> Request {
    Request {
        model: "m".into(),
        ..Default::default()
    }
}

async fn complete(server: &TestServer, req: Request) -> Result<Response, Error> {
    test_client(server).complete(&Ctx::background(), req).await
}

const OK_BODY: &str = r#"{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}"#;
const OVERLOADED: &str = r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#;

// Go: TestNewAPIKeyGuidance
#[test]
fn new_api_key_guidance() {
    let _guard = env_lock();
    std::env::set_var("OPENAI_API_KEY", "");
    let err = Client::from_env().unwrap_err().to_string();
    assert_eq!(
        err,
        "OPENAI_API_KEY is not set. Create an API key at https://platform.openai.com/api-keys, then export it with `export OPENAI_API_KEY=\"your-api-key\"`. Run `neo doctor` to check your setup"
    );
    std::env::set_var("OPENAI_API_KEY", "sk-test");
    let client = Client::from_env().unwrap();
    std::env::remove_var("OPENAI_API_KEY");
    assert_eq!(client.api_key, "sk-test");
    assert_eq!(client.endpoint, "https://api.openai.com/v1/responses");
    assert_eq!(
        (client.max_retries, client.base_delay),
        (4, Duration::from_millis(500))
    );
    assert_eq!(client.name(), "openai");
}

// Go: TestComplete_HappyPath
#[tokio::test]
async fn happy_path() {
    let server = TestServer::start(|_| {
        Reply::text(200, r#"{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}],"usage":{"input_tokens":3,"output_tokens":1}}"#)
    })
    .await;
    let resp = complete(&server, model_request()).await.unwrap();
    assert_eq!(resp.stop_reason, "end_turn");
    assert_eq!(resp.content, vec![ContentBlock::text("hi")]);
    assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (3, 1));
    let request = &server.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.header("authorization"), "Bearer test");
    assert_eq!(request.header("content-type"), "application/json");
}

// Go: TestComplete_RefusalIsReturnedAsText
#[tokio::test]
async fn refusal_is_returned_as_text() {
    let server = TestServer::start(|_| {
        Reply::text(200, r#"{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"I cannot help with that request."}]}]}"#)
    })
    .await;
    let resp = complete(&server, model_request()).await.unwrap();
    assert_eq!(resp.stop_reason, "end_turn");
    assert_eq!(
        resp.content,
        vec![ContentBlock::text("I cannot help with that request.")]
    );
}

// Go: TestToResponse_EmptyRefusalIsNotBlankSuccess
#[test]
fn empty_refusal_is_not_blank_success() {
    let resp = decode(
        r#"{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":""}]}]}"#,
    )
    .unwrap();
    assert_eq!(
        resp.content,
        vec![ContentBlock::text(
            "The model refused to provide a response."
        )]
    );
}

// Go: TestComplete_ToolCallRoundTrip
#[tokio::test]
async fn tool_call_round_trip() {
    let server = TestServer::start(|_| {
        Reply::text(200, r#"{"status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"bash","arguments":"{\"cmd\":\"ls\"}"}]}"#)
    })
    .await;
    let req = Request {
        model: "m".into(),
        system: "you are neo".into(),
        tools: vec![ToolSpec {
            name: "bash".into(),
            description: "run a command".into(),
            input_schema: input(json!({"type": "object"})),
        }],
        messages: vec![Message::user_text("list files")],
        ..Default::default()
    };
    let resp = complete(&server, req).await.unwrap();

    // Request translation: system -> instructions, one user message input
    // item, and one flat function tool; nothing else on the wire.
    assert_eq!(
        server.requests()[0].json(),
        json!({
            "model": "m",
            "instructions": "you are neo",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "list files"}]}],
            "tools": [{"type": "function", "name": "bash", "description": "run a command", "parameters": {"type": "object"}}],
            "include": ["reasoning.encrypted_content"],
            "store": false,
        })
    );
    assert!(server.requests()[0].text().starts_with(
        r#"{"model":"m","instructions":"you are neo","input":[{"type":"message","role":"user","#
    ));

    // Response translation: function_call -> tool_use, keyed by call_id.
    assert_eq!(resp.stop_reason, "tool_use");
    assert_eq!(
        resp.content,
        vec![ContentBlock::tool_use(
            "call_1",
            "bash",
            input(json!({"cmd": "ls"}))
        )]
    );
}

// conformance: OpenAI.test_request_shape, test_empty_tool_output_is_still_sent
#[tokio::test]
async fn request_shape_matches_the_go_wire_format() {
    let server = TestServer::start(|_| Reply::text(200, OK_BODY)).await;
    let req = Request {
        system_blocks: vec![
            SystemBlock {
                text: "summarize what changed.".into(),
                cache: true,
            },
            SystemBlock {
                text: "\n\n# Environment\n\n".into(),
                cache: false,
            },
        ],
        tools: vec![ToolSpec {
            name: "bash".into(),
            description: String::new(),
            input_schema: Input::new(),
        }],
        messages: vec![
            Message::user_text("hi"),
            assistant(vec![
                ContentBlock::text("Running."),
                ContentBlock::tool_use("c1", "bash", input(json!({"command": "echo hi"}))),
                ContentBlock::tool_use("c2", "bash", Input::new()),
            ]),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::tool_result("c1", "hi\n", false),
                    ContentBlock::tool_result("c2", "", true),
                ],
            ),
        ],
        ..Default::default()
    };
    complete(&server, req).await.unwrap();
    assert_eq!(
        server.requests()[0].json(),
        json!({
            "model": "gpt-6.1-sol",
            "instructions": "summarize what changed.\n\n\n\n# Environment\n\n",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Running."}]},
                {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"echo hi\"}"},
                {"type": "function_call", "call_id": "c2", "name": "bash", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "hi\n"},
                {"type": "function_call_output", "call_id": "c2", "output": ""},
            ],
            // Empty description and parameters are omitted, like Go's omitempty.
            "tools": [{"type": "function", "name": "bash"}],
            "include": ["reasoning.encrypted_content"],
            "store": false,
        })
    );

    // No instructions, no tools, an explicit output cap.
    let req = Request {
        model: "m".into(),
        max_tokens: 77,
        ..Default::default()
    };
    complete(&server, req).await.unwrap();
    assert_eq!(
        server.requests()[1].text(),
        r#"{"model":"m","input":[],"max_output_tokens":77,"include":["reasoning.encrypted_content"],"store":false}"#
    );
}

const REASONING: &str =
    r#"{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"secret"}"#;

// Go: TestToInput_ReplaysRawReasoningBeforeToolResult
#[test]
fn replays_raw_reasoning_before_tool_result() {
    let messages = [
        assistant(vec![raw_block(REASONING), bash("call_1", "ls")]),
        result("call_1", "file.txt"),
    ];
    let request = build_api_request(
        &Request {
            messages: messages.to_vec(),
            ..Default::default()
        },
        "m",
        false,
        "",
        false,
    );
    let body = serde_json::to_string(&request).unwrap();
    // The reasoning item is replayed byte for byte, ahead of the call.
    assert!(
        body.contains(&format!(
            r#""input":[{REASONING},{{"type":"function_call","call_id":"call_1","#
        )),
        "{body}"
    );
    assert_eq!(wire(&messages).as_array().unwrap().len(), 3);
}

// Go: TestToInput_ReplaysEncryptedReasoningWithoutSummary
#[test]
fn replays_encrypted_reasoning_without_summary() {
    let reasoning =
        r#"{"type":"reasoning","id":"rs_without_summary","encrypted_content":"secret"}"#;
    let items = to_input(&[assistant(vec![raw_block(reasoning)])]);
    assert_eq!(items.len(), 1);
    assert_eq!(serde_json::to_string(&items[0]).unwrap(), reasoning);
}

// conformance: OpenAI.test_reasoning_items_are_replayed_verbatim
#[tokio::test]
async fn reasoning_items_are_replayed_verbatim_across_a_turn() {
    let reasoning = json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "opaque", "extra": {"k": [1, 2]}});
    let skipped = json!({"type": "reasoning", "id": "rs_2", "summary": []});
    let first = json!({"status": "completed", "output": [
        reasoning, skipped,
        {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"true\"}"}]});
    let server = TestServer::script(vec![Reply::json(200, first), Reply::text(200, OK_BODY)]).await;
    let turn = complete(&server, model_request()).await.unwrap();
    assert_eq!(turn.stop_reason, "tool_use");
    assert_eq!(turn.content.len(), 3);

    let mut req = model_request();
    req.messages = vec![
        Message::user_text("hi"),
        assistant(turn.content),
        result("c1", ""),
    ];
    complete(&server, req).await.unwrap();
    let sent = server.requests()[1].json();
    let items = sent["input"].as_array().unwrap();
    let kinds: Vec<&str> = items.iter().map(|i| i["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "message",
            "reasoning",
            "function_call",
            "function_call_output"
        ]
    );
    assert_eq!(items[1], reasoning);
    assert_eq!(
        items[3],
        json!({"type": "function_call_output", "call_id": "c1", "output": ""})
    );
}

// Go: TestToInput_SkipsUnencryptedReasoning
#[test]
fn skips_unencrypted_reasoning() {
    let messages = [
        assistant(vec![
            raw_block(r#"{"type":"reasoning","id":"rs_legacy"}"#),
            bash("call_1", "ls"),
        ]),
        result("call_1", "file.txt"),
    ];
    assert_eq!(
        wire(&messages),
        json!([
            {"type": "function_call", "call_id": "call_1", "name": "bash", "arguments": "{\"cmd\":\"ls\"}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "file.txt"},
        ])
    );
}

// Go: TestToInput_SkipsForeignAndMalformedRawItems
#[test]
fn skips_foreign_and_malformed_raw_items() {
    let mut malformed = ContentBlock::text("");
    malformed.kind = "raw".into();
    // A session file can only hold valid JSON in `raw`, so Go's truncated
    // `{"type":"reasoning"` case is represented by the closest valid values.
    let messages = [
        assistant(vec![
            raw_block(r#"{"type":"thinking","thinking":"anthropic-private"}"#),
            raw_block(r#"{"thought":true,"thoughtSignature":"gemini-private"}"#),
            malformed,
            raw_block(r#""{\"type\":\"reasoning\"""#),
            raw_block(r#"["reasoning"]"#),
            raw_block(r#"{"type":"reasoning","summary":[],"encrypted_content":"secret"}"#),
            raw_block(
                r#"{"type":"reasoning","id":"rs_null_summary","summary":null,"encrypted_content":"secret"}"#,
            ),
            raw_block(
                r#"{"type":"reasoning","id":"rs_object_summary","summary":{},"encrypted_content":"secret"}"#,
            ),
            raw_block(r#"{"type":"reasoning","id":123,"summary":[],"encrypted_content":"secret"}"#),
            raw_block(r#"{"type":"reasoning","encrypted_content":123}"#),
            ContentBlock::text("I will check."),
            bash("call_1", "pwd"),
        ]),
        result("call_1", "/repo"),
    ];
    assert_eq!(
        wire(&messages),
        json!([
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "I will check."}]},
            {"type": "function_call", "call_id": "call_1", "name": "bash", "arguments": "{\"cmd\":\"pwd\"}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "/repo"},
        ])
    );
}

// Go: TestToInput_PreservesAssistantItemOrder
#[test]
fn preserves_assistant_item_order() {
    let messages = [
        assistant(vec![
            ContentBlock::text("I will check."),
            bash("call_1", "ls"),
            ContentBlock::text("Done."),
        ]),
        result("call_1", "file.txt"),
    ];
    assert_eq!(
        wire(&messages),
        json!([
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "I will check."}]},
            {"type": "function_call", "call_id": "call_1", "name": "bash", "arguments": "{\"cmd\":\"ls\"}"},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done."}]},
            {"type": "function_call_output", "call_id": "call_1", "output": "file.txt"},
        ])
    );
}

// Go: TestToResponse_PreservesReasoningItems
#[test]
fn preserves_reasoning_items() {
    let resp = decode(
        r#"{"status":"completed","output":[{"type":"reasoning","id":"rs_1","encrypted_content":"secret"},{"type":"function_call","call_id":"call_1","name":"bash","arguments":"{\"cmd\":\"ls\"}"}]}"#,
    )
    .unwrap();
    assert_eq!(resp.content.len(), 2);
    assert_eq!(resp.content[0].kind, "raw");
    assert_eq!(
        resp.content[0].raw.as_ref().unwrap().get(),
        r#"{"type":"reasoning","id":"rs_1","encrypted_content":"secret"}"#
    );
    assert_eq!(
        (resp.content[1].kind.as_str(), resp.content[1].id.as_str()),
        ("tool_use", "call_1")
    );
}

// Go: TestParallelToolCallsAndResultsPreserveOrder
#[test]
fn parallel_tool_calls_and_results_preserve_order() {
    let resp = decode(
        r#"{"status":"completed","output":[{"type":"function_call","call_id":"call_a","name":"read","arguments":"{\"path\":\"a\"}"},{"type":"function_call","call_id":"call_b","name":"read","arguments":"{\"path\":\"b\"}"}]}"#,
    )
    .unwrap();
    let ids: Vec<&str> = resp.content.iter().map(|b| b.id.as_str()).collect();
    assert_eq!(ids, ["call_a", "call_b"]);
    let messages = [
        assistant(resp.content.clone()),
        Message::new(
            Role::User,
            vec![
                ContentBlock::tool_result("call_a", "A", false),
                ContentBlock::tool_result("call_b", "B", false),
            ],
        ),
    ];
    let sent = wire(&messages);
    let ids: Vec<&str> = sent
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["call_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["call_a", "call_b", "call_a", "call_b"]);
}

// Go: TestToInput_ToolUseAndResult
#[test]
fn tool_use_and_result() {
    let items = to_input(&[
        assistant(vec![bash("call_1", "ls")]),
        result("call_1", "file.txt"),
    ]);
    assert!(matches!(
        &items[..],
        [
            InputItem::FunctionCall { call_id, name, arguments },
            InputItem::FunctionCallOutput { call_id: result_id, output },
        ] if call_id == "call_1" && name == "bash" && arguments == r#"{"cmd":"ls"}"#
            && result_id == "call_1" && output == "file.txt"
    ));
}

// Go: TestToInput_EmptyToolOutputStillSerialized. Guards against the
// Responses API 400 "Missing required parameter: 'input[N].output'".
#[test]
fn empty_tool_output_still_serialized() {
    let items = to_input(&[result("call_1", "")]);
    assert_eq!(items.len(), 1);
    assert_eq!(
        serde_json::to_string(&items[0]).unwrap(),
        r#"{"type":"function_call_output","call_id":"call_1","output":""}"#
    );
}

// Go: TestToInput_ImageBecomesInputImage
#[test]
fn image_becomes_input_image() {
    let image = |data: &str| ContentBlock {
        kind: "image".into(),
        source: Some(ImageSource {
            kind: "base64".into(),
            media_type: "image/png".into(),
            data: data.into(),
        }),
        ..Default::default()
    };
    let messages = [Message::new(
        Role::User,
        vec![
            image("QUJD"),
            image(""),
            ContentBlock::text("what is this"),
            ContentBlock::text(""),
        ],
    )];
    assert_eq!(
        wire(&messages),
        json!([{"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": "data:image/png;base64,QUJD"},
            {"type": "input_text", "text": "what is this"}]}])
    );
    // A message with nothing sendable produces no item at all.
    assert_eq!(
        wire(&[
            Message::user_text(""),
            assistant(vec![ContentBlock::text("")])
        ]),
        json!([])
    );
}

// Go: TestStopReason_MaxTokensAndCachedUsage
#[test]
fn stop_reason_max_tokens_and_cached_usage() {
    let resp = decode(
        r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":10,"output_tokens":2,"input_tokens_details":{"cached_tokens":7}}}"#,
    )
    .unwrap();
    assert_eq!(resp.stop_reason, "max_tokens");
    assert_eq!(
        resp.usage,
        Usage {
            input_tokens: 3,
            output_tokens: 2,
            cache_creation_tokens: 0,
            cache_read_tokens: 7
        }
    );
    // Other incomplete reasons, and a cached count above the total, do not
    // produce max_tokens or a negative input count.
    let resp = decode(
        r#"{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"usage":{"input_tokens":1,"output_tokens":null,"input_tokens_details":{"cached_tokens":5}}}"#,
    )
    .unwrap();
    assert_eq!(resp.stop_reason, "end_turn");
    assert_eq!(
        (resp.usage.input_tokens, resp.usage.cache_read_tokens),
        (0, 5)
    );
    assert_eq!(
        decode("null").unwrap(),
        Response {
            stop_reason: "end_turn".into(),
            ..Default::default()
        }
    );
}

// Go: TestComplete_RetriesOn5xxThenSucceeds (+ conformance Retries.*)
#[tokio::test]
async fn retries_on_5xx_then_succeeds() {
    let server = TestServer::script(vec![
        Reply::text(503, r#"{"error":{"message":"overloaded"}}"#),
        Reply::text(503, r#"{"error":{"message":"overloaded"}}"#),
        Reply::text(200, OK_BODY),
    ])
    .await;
    let mut req = model_request();
    req.messages = vec![Message::user_text("hi")];
    let resp = complete(&server, req).await.unwrap();
    assert_eq!(resp.content, vec![ContentBlock::text("ok")]);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r.body == requests[0].body));
}

// conformance: Retries.test_gives_up_after_five_attempts,
// test_408_is_retried_only_by_google, Backoff.test_body_retry_after_is_anthropic_only,
// Retries.test_dropped_connection_is_retried
#[tokio::test]
async fn retry_policy() {
    let server =
        TestServer::start(|_| Reply::text(503, OVERLOADED).header("Retry-After", "0")).await;
    let mut client = test_client(&server);
    client.max_retries = 4;
    client.base_delay = Duration::from_secs(5);
    let err = client
        .complete(&Ctx::background(), model_request())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "openai 503 overloaded_error: Overloaded");
    assert_eq!(server.hits(), 5);

    let server =
        TestServer::start(|_| Reply::text(408, r#"{"error":{"message":"timeout"}}"#)).await;
    let err = complete(&server, model_request()).await.unwrap_err();
    assert_eq!(err.to_string(), "openai 408: timeout");
    assert_eq!(server.hits(), 1);

    // A retry_after in the body is an Anthropic convention; here it is ignored.
    let server = TestServer::script(vec![
        Reply::text(503, r#"{"error":{"message":"Overloaded"},"retry_after":0}"#),
        Reply::text(200, OK_BODY),
    ])
    .await;
    let mut client = test_client(&server);
    client.base_delay = Duration::from_millis(150);
    let start = Instant::now();
    client
        .complete(&Ctx::background(), model_request())
        .await
        .unwrap();
    assert!(start.elapsed() >= Duration::from_millis(150));

    let server = TestServer::script(vec![Reply::Disconnect, Reply::text(200, OK_BODY)]).await;
    complete(&server, model_request()).await.unwrap();
    assert_eq!(server.hits(), 2);
}

// Go: TestClientDoRequest_ReturnsRetryAfterHeader
#[tokio::test]
async fn do_request_returns_retry_after_header() {
    let when = http_date_in(5);
    let server = TestServer::start(move |_| {
        Reply::text(429, r#"{"error":{"message":"slow down"}}"#).header("Retry-After", &when)
    })
    .await;
    let result = test_client(&server).do_request(b"{}").await.unwrap();
    assert_eq!(result.status, 429);
    assert_eq!(result.body, br#"{"error":{"message":"slow down"}}"#);
    assert!(result.retry_after.present);
    assert!(
        result.retry_after.delay > Duration::ZERO
            && result.retry_after.delay <= Duration::from_secs(5),
        "delay = {:?}, want within the HTTP-date window",
        result.retry_after.delay
    );
}

// Go: TestComplete_4xxNoRetry (+ conformance error-string cases)
#[tokio::test]
async fn no_retry_on_4xx() {
    for (status, body, want) in [
        (
            401,
            r#"{"error":{"message":"bad key"}}"#,
            "openai 401: bad key (check OPENAI_API_KEY)",
        ),
        (
            403,
            r#"{"error":{"message":"invalid key"}}"#,
            "openai 403: invalid key (check OPENAI_API_KEY)",
        ),
        (
            400,
            r#"{"error":{"type":"invalid_request_error","message":"bad request"}}"#,
            "openai 400 invalid_request_error: bad request",
        ),
        (
            404,
            r#"{"error":{"code":"model_not_found","message":"m"}}"#,
            "openai 404 model_not_found: m",
        ),
        (
            404,
            "<html>\n  not   found\n</html>",
            "openai 404: <html> not found </html>",
        ),
    ] {
        let server = TestServer::start(move |_| Reply::text(status, body)).await;
        let err = complete(&server, model_request()).await.unwrap_err();
        assert_eq!(err.to_string(), want);
        assert_eq!(server.hits(), 1);
    }
}

// Go: TestToResponseRejectsMalformedToolArguments (+ conformance test_malformed_tool_arguments)
#[tokio::test]
async fn rejects_malformed_tool_arguments() {
    let body = json!({"status": "completed", "output": [
        {"type": "function_call", "call_id": "call_1", "name": "bash", "arguments": "{\"command\": "}]});
    let err = decode(&body.to_string()).unwrap_err().to_string();
    assert!(
        err.starts_with("openai: decode tool arguments for bash: "),
        "{err}"
    );

    let server = TestServer::script(vec![Reply::json(200, body), Reply::text(200, OK_BODY)]).await;
    let err = complete(&server, model_request())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("openai: decode tool arguments for bash: "),
        "{err}"
    );
    assert_eq!(server.hits(), 1);

    // Empty arguments are a call with no arguments, not an error.
    let resp =
        decode(r#"{"output":[{"type":"function_call","call_id":"c","name":"ls","arguments":""}]}"#)
            .unwrap();
    assert_eq!(resp.content[0].input, Some(Input::new()));
}

// conformance: EveryProvider.test_undecodable_success_body, OpenAI.test_refusal_and_error_bodies
#[tokio::test]
async fn undecodable_and_error_bodies() {
    let server = TestServer::script(vec![
        Reply::text(200, "<html>gateway</html>"),
        Reply::text(
            200,
            r#"{"status":"failed","error":{"message":"model exploded"}}"#,
        ),
        Reply::text(
            200,
            r#"{"status":"completed","output":[{"type":"message","content":"not a list"}]}"#,
        ),
    ])
    .await;
    let err = complete(&server, model_request())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("decode: "), "{err}");
    assert!(err.ends_with(" (body: <html>gateway</html>)"), "{err}");
    assert_eq!(server.hits(), 1);

    let err = complete(&server, model_request()).await.unwrap_err();
    assert_eq!(err.to_string(), "openai: model exploded");

    // A field of the wrong type fails the whole decode, as in Go.
    let err = complete(&server, model_request())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("decode: "), "{err}");
}

#[test]
fn unknown_output_items_and_parts_are_ignored() {
    let resp = decode(
        r#"{"status":"completed","output":[
            {"type":"web_search_call","id":"ws_1","status":"completed"},
            {"type":"message","role":"assistant","content":[
                {"type":"output_text","text":"a","annotations":[]},
                {"type":"future_part","text":"ignored"},
                {"type":"output_text","text":"b"}]},
            {"type":"message","role":"assistant","content":[]}]}"#,
    )
    .unwrap();
    assert_eq!(resp.content, vec![ContentBlock::text("ab")]);
    assert_eq!(resp.stop_reason, "end_turn");
}

// --- Codex subscription client ----------------------------------------------

struct StubSource {
    calls: AtomicU32,
    result: Result<Credential, CredentialError>,
}

impl StubSource {
    fn ok() -> Arc<StubSource> {
        Arc::new(StubSource {
            calls: AtomicU32::new(0),
            result: Ok(Credential {
                access_token: "tok".into(),
                account_id: "acct_1".into(),
            }),
        })
    }

    fn failing(message: &str, permanent: bool) -> Arc<StubSource> {
        Arc::new(StubSource {
            calls: AtomicU32::new(0),
            result: Err(CredentialError {
                message: message.into(),
                permanent,
            }),
        })
    }
}

impl CredentialSource for StubSource {
    fn token<'a>(&'a self, _ctx: &'a Ctx) -> BoxFuture<'a, Result<Credential, CredentialError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.result.clone()
        })
    }
}

fn test_codex(server: &TestServer, source: Arc<StubSource>) -> CodexClient {
    CodexClient {
        source,
        endpoint: server.url(),
        http: test_http_client(),
        max_retries: 3,
        base_delay: Duration::from_millis(1),
    }
}

/// Mirrors the real ChatGPT/Codex backend: content arrives in per-item
/// "response.output_item.done" events, and the terminal "response.completed"
/// event carries status and usage but NO output array.
const CODEX_COMPLETED_STREAM: &str = r#"event: response.created
data: {"type":"response.created","response":{"id":"resp_1"}}

event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":"hel"}

event: response.output_item.done
data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hello"}]}}

event: response.output_item.done
data: {"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"bash","arguments":"{\"cmd\":\"ls\"}"}}

event: response.completed
data: {"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":5,"output_tokens":3,"input_tokens_details":{"cached_tokens":2}}}}

data: [DONE]
"#;

fn event_stream(body: &str) -> Reply {
    Reply::text(200, body).header("Content-Type", "text/event-stream")
}

// Go: TestCodex_StreamAssembly (+ conformance OpenAISubscription.test_uses_stored_credentials...)
#[tokio::test]
async fn codex_stream_assembly() {
    let server = TestServer::start(|_| event_stream(CODEX_COMPLETED_STREAM)).await;
    let req = Request {
        model: "gpt-5-codex".into(),
        system: "be brief".into(),
        messages: vec![
            Message::user_text("hi"),
            assistant(vec![ContentBlock::tool_use(
                "c1",
                "bash",
                input(json!({"command": "echo hi"})),
            )]),
            result("c1", "hi\n"),
        ],
        ..Default::default()
    };
    let client = test_codex(&server, StubSource::ok());
    assert_eq!(client.name(), "openai-codex");
    let resp = client.complete(&Ctx::background(), req).await.unwrap();
    assert_eq!(resp.stop_reason, "tool_use");
    assert_eq!(
        resp.content,
        vec![ContentBlock::text("hello"), bash("call_1", "ls")]
    );
    // input_tokens is 5 with 2 of it cached; `Usage` partitions them, so
    // input_tokens carries only the uncached 3 and the total is still 5.
    assert_eq!(
        resp.usage,
        Usage {
            input_tokens: 3,
            output_tokens: 3,
            cache_creation_tokens: 0,
            cache_read_tokens: 2
        }
    );
    assert_eq!(resp.usage.prompt_tokens(), 5);

    let request = &server.requests()[0];
    assert_eq!(request.header("authorization"), "Bearer tok");
    assert_eq!(request.header("chatgpt-account-id"), "acct_1");
    assert_eq!(request.header("originator"), "neo");
    assert_eq!(request.header("openai-beta"), "responses=experimental");
    assert_eq!(request.header("accept"), "text/event-stream");
    assert_eq!(request.header("content-type"), "application/json");
    assert_eq!(
        request.json(),
        json!({
            "model": "gpt-5-codex",
            "instructions": "be brief",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"echo hi\"}"},
                {"type": "function_call_output", "call_id": "c1", "output": "hi\n"}],
            "tool_choice": "auto",
            "include": ["reasoning.encrypted_content"],
            "store": false,
            "stream": true,
        })
    );
}

#[tokio::test]
async fn codex_defaults_model_and_instructions() {
    let server = TestServer::start(|_| event_stream(CODEX_COMPLETED_STREAM)).await;
    test_codex(&server, StubSource::ok())
        .complete(&Ctx::background(), Request::default())
        .await
        .unwrap();
    let sent = server.requests()[0].json();
    assert_eq!(sent["model"], json!("gpt-6.1-sol"));
    assert_eq!(sent["instructions"], json!("You are a helpful assistant."));
}

// Go: TestCodex_StreamPreservesRawReasoning
#[test]
fn codex_stream_preserves_raw_reasoning() {
    let raw = r#"event: response.output_item.done
data: {"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","encrypted_content":"secret"}}

event: response.output_item.done
data: {"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"call_1","name":"bash","arguments":"{\"cmd\":\"ls\"}"}}

event: response.completed
data: {"type":"response.completed","response":{"status":"completed"}}

data: [DONE]
"#;
    let resp = parse_codex_stream(raw.as_bytes()).unwrap();
    assert_eq!(resp.content.len(), 2);
    assert_eq!(resp.content[0].kind, "raw");
    assert_eq!(
        resp.content[0].raw.as_ref().unwrap().get(),
        r#"{"type":"reasoning","id":"rs_1","encrypted_content":"secret"}"#
    );
    assert_eq!(
        (resp.content[1].kind.as_str(), resp.content[1].id.as_str()),
        ("tool_use", "call_1")
    );
}

// Go: TestCodex_StreamRefusalIsReturnedAsText
#[test]
fn codex_stream_refusal_is_returned_as_text() {
    let raw = r#"event: response.output_item.done
data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","status":"completed","content":[{"type":"refusal","refusal":"I cannot help with that request."}]}}

event: response.completed
data: {"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":5,"output_tokens":4}}}

data: [DONE]
"#;
    let resp = parse_codex_stream(raw.as_bytes()).unwrap();
    assert_eq!(resp.stop_reason, "end_turn");
    assert_eq!(
        resp.content,
        vec![ContentBlock::text("I cannot help with that request.")]
    );
    assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (5, 4));
}

// Go: TestCodex_StreamIncompleteReturnsMaxTokens
#[test]
fn codex_stream_incomplete_returns_max_tokens() {
    let raw = "event: response.output_item.done\r\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"partial\"}]}}\r\n\r\nevent: response.incomplete\r\ndata: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}}\r\n\r\ndata: [DONE]\r\n";
    let resp = parse_codex_stream(raw.as_bytes()).unwrap();
    assert_eq!(resp.stop_reason, "max_tokens");
    assert_eq!(resp.content, vec![ContentBlock::text("partial")]);
    assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (4, 2));
}

// Go: TestCodex_StreamError
#[tokio::test]
async fn codex_stream_error() {
    let server = TestServer::start(|_| {
        event_stream("event: error\ndata: {\"type\":\"error\",\"message\":\"boom\"}\n\n")
    })
    .await;
    let err = test_codex(&server, StubSource::ok())
        .complete(&Ctx::background(), Request::default())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "openai-codex: boom");
    assert_eq!(server.hits(), 1);
}

// conformance: OpenAISubscription.test_stream_failure_event (+ the other failure shapes)
#[test]
fn codex_failure_events() {
    let error_of = |stream: &str| {
        parse_codex_stream(stream.as_bytes())
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        error_of("data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n\n"),
        "openai-codex: boom"
    );
    assert_eq!(
        error_of(
            "data: {\"type\":\"error\",\"error\":{\"message\":\"nested\"},\"message\":\"outer\"}\n"
        ),
        "openai-codex: nested"
    );
    assert_eq!(
        error_of("data: {\"type\":\"error\",\"error\":{\"message\":\"\"},\"message\":\"outer\"}\n"),
        "openai-codex: outer"
    );
    assert_eq!(
        error_of("data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\"}}\n"),
        "openai-codex: request failed"
    );
    assert_eq!(
        error_of("data: {\"type\":\"response.failed\"}\n"),
        "openai-codex: request failed"
    );
    assert_eq!(
        error_of("data: {\"type\":\"response.created\",\"response\":{}}\n\ndata: [DONE]\n"),
        "openai-codex: stream ended without a completed response"
    );
    let err = error_of("data: {\"type\":\"response.completed\"}\n");
    assert!(err.starts_with("decode response.completed: "), "{err}");
    let err = error_of("data: {\"type\":\"response.incomplete\",\"response\":{\"output\":7}}\n");
    assert!(err.starts_with("decode response.incomplete: "), "{err}");
}

#[test]
fn codex_stream_fallbacks() {
    // A non-SSE body is parsed directly.
    let resp = parse_codex_stream(OK_BODY.as_bytes()).unwrap();
    assert_eq!(resp.content, vec![ContentBlock::text("ok")]);
    let err = parse_codex_stream(b"<html>gateway</html>")
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("decode: ") && err.ends_with(" (body: <html>gateway</html>)"),
        "{err}"
    );

    // Output on the terminal event (the public API shape) wins over the
    // per-item events; malformed lines and items are skipped.
    let stream = concat!(
        "data: {not json\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"from item\"}]}}\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":\"bad\"}}\n",
        "data: {\"type\":\"response.output_item.done\"}\n",
        "   data:{\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"from response\"}]}]}}\n",
    );
    let resp = parse_codex_stream(stream.as_bytes()).unwrap();
    assert_eq!(resp.content, vec![ContentBlock::text("from response")]);

    let stream = concat!(
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"from item\"}]}}\n",
        "data: {\"type\":\"response.completed\",\"response\":null}\n",
    );
    let resp = parse_codex_stream(stream.as_bytes()).unwrap();
    assert_eq!(resp.content, vec![ContentBlock::text("from item")]);
}

// Go: TestCodex_RetriesOn5xx
#[tokio::test]
async fn codex_retries_on_5xx() {
    let server = TestServer::script(vec![
        Reply::text(503, ""),
        Reply::text(503, ""),
        event_stream(CODEX_COMPLETED_STREAM),
    ])
    .await;
    let source = StubSource::ok();
    let resp = test_codex(&server, source.clone())
        .complete(&Ctx::background(), Request::default())
        .await
        .unwrap();
    assert_eq!(resp.content[0].text, "hello");
    assert_eq!(server.hits(), 3);
    // A token is fetched for every attempt, so a refresh between retries is used.
    assert_eq!(source.calls.load(Ordering::SeqCst), 3);
    let requests = server.requests();
    assert!(requests.iter().all(|r| r.body == requests[0].body));
}

// Go: TestCodexDoRequest_ReturnsRetryAfterHeader
#[tokio::test]
async fn codex_do_request_returns_retry_after_header() {
    let when = http_date_in(5);
    let server = TestServer::start(move |_| {
        Reply::text(429, r#"{"error":{"message":"slow down"}}"#).header("Retry-After", &when)
    })
    .await;
    let result = test_codex(&server, StubSource::ok())
        .do_request(&Ctx::background(), b"{}")
        .await
        .unwrap();
    assert_eq!(result.status, 429);
    assert!(result.retry_after.present);
    assert!(
        result.retry_after.delay > Duration::ZERO
            && result.retry_after.delay <= Duration::from_secs(5),
        "delay = {:?}, want within the HTTP-date window",
        result.retry_after.delay
    );
}

// Go: TestOpenAIDefaultModels
#[test]
fn default_models() {
    assert_eq!(
        (DEFAULT_MODEL, DEFAULT_CODEX_MODEL),
        ("gpt-6.1-sol", "gpt-6.1-sol")
    );
    assert_eq!(
        CODEX_ENDPOINT,
        "https://chatgpt.com/backend-api/codex/responses"
    );
}

// conformance: OpenAISubscription.test_auth_error_hint,
// test_expired_credentials_without_refresh_token
#[tokio::test]
async fn codex_credential_and_auth_errors() {
    let server =
        TestServer::start(|_| Reply::text(401, r#"{"error":{"message":"token revoked"}}"#)).await;
    let err = test_codex(&server, StubSource::ok())
        .complete(&Ctx::background(), Request::default())
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "openai-codex 401: token revoked (run `neo login`)"
    );
    assert_eq!(server.hits(), 1);

    // A permanent credential failure is reported as is and never retried.
    let message =
        "OpenAI subscription credentials: session expired and no refresh token; run `neo login`";
    let server = TestServer::start(|_| event_stream(CODEX_COMPLETED_STREAM)).await;
    let source = StubSource::failing(message, true);
    let err = test_codex(&server, source.clone())
        .complete(&Ctx::background(), Request::default())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), message);
    assert_eq!((source.calls.load(Ordering::SeqCst), server.hits()), (1, 0));

    // A transient one is retried like a transport error.
    let source = StubSource::failing("refresh failed", false);
    let err = test_codex(&server, source.clone())
        .complete(&Ctx::background(), Request::default())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "refresh failed");
    assert_eq!((source.calls.load(Ordering::SeqCst), server.hits()), (4, 0));
}

#[test]
fn codex_client_constructor_defaults() {
    let client = CodexClient::new(StubSource::ok()).unwrap();
    assert_eq!(client.endpoint, CODEX_ENDPOINT);
    assert_eq!(
        (client.max_retries, client.base_delay),
        (4, Duration::from_millis(500))
    );
    assert!(!format!("{client:?}").contains("tok"));
}
