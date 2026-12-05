use super::stream::parse_stream;
use super::*;
use crate::testserver::{env_lock, http_date_in, test_http_client, Reply, TestServer};
use neo_llm::{SystemBlock as LlmSystemBlock, Usage};
use serde_json::json;
use serde_json::value::RawValue;
use std::time::Instant;

fn input(value: Value) -> Input {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn raw(text: &str) -> Option<Box<RawValue>> {
    Some(RawValue::from_string(text.to_string()).unwrap())
}

fn event(payload: Value) -> String {
    format!(
        "event: {}\ndata: {}\n\n",
        payload["type"].as_str().unwrap(),
        payload
    )
}

fn split_half(s: &str) -> Vec<&str> {
    if s.len() < 2 {
        return vec![s];
    }
    let mut mid = s.len() / 2;
    while !s.is_char_boundary(mid) {
        mid -= 1;
    }
    vec![&s[..mid], &s[mid..]]
}

/// Render a finished response as the event stream the Messages API sends, so
/// tests can keep describing responses by their final shape.
fn sse_frames(blocks: &[ContentBlock], stop_reason: &str, usage: Option<Value>) -> Vec<String> {
    let mut frames = Vec::new();
    let message = match &usage {
        Some(usage) => json!({"usage": usage}),
        None => json!({}),
    };
    frames.push(event(json!({"type": "message_start", "message": message})));
    for (i, block) in blocks.iter().enumerate() {
        // The API opens a block empty and fills it with deltas; only the
        // envelope (type, id, name) is present at content_block_start.
        let mut envelope = block.clone();
        envelope.input = None;
        envelope.text = String::new();
        frames.push(event(
            json!({"type": "content_block_start", "index": i, "content_block": envelope}),
        ));
        if block.kind == "text" {
            for chunk in split_half(&block.text) {
                frames.push(event(json!({"type": "content_block_delta", "index": i,
                    "delta": {"type": "text_delta", "text": chunk}})));
            }
        }
        if let (true, Some(input)) = (block.kind == "tool_use", &block.input) {
            let raw = serde_json::to_string(input).unwrap();
            for chunk in split_half(&raw) {
                frames.push(event(json!({"type": "content_block_delta", "index": i,
                    "delta": {"type": "input_json_delta", "partial_json": chunk}})));
            }
        }
        frames.push(event(json!({"type": "content_block_stop", "index": i})));
    }
    let mut delta = json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}});
    if let Some(usage) = &usage {
        delta["usage"] = json!({"output_tokens": usage["output_tokens"]});
    }
    frames.push(event(delta));
    frames.push(event(json!({"type": "message_stop"})));
    frames
}

fn sse_response(blocks: &[ContentBlock], stop_reason: &str, usage: Option<Value>) -> String {
    sse_frames(blocks, stop_reason, usage).concat()
}

fn text(s: &str) -> String {
    sse_response(&[ContentBlock::text(s)], "end_turn", None)
}

fn ok(s: &str) -> Reply {
    Reply::text(200, text(s))
}

fn test_client(server: &TestServer) -> Client {
    Client {
        api_key: "test".into(),
        endpoint: server.url(),
        version: DEFAULT_VERSION.into(),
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

const OVERLOADED: &str = r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#;

// Go: TestNewAPIKeyGuidance
#[test]
fn new_api_key_guidance() {
    let _guard = env_lock();
    std::env::set_var("ANTHROPIC_API_KEY", "");
    let err = Client::from_env().unwrap_err().to_string();
    assert_eq!(
        err,
        "ANTHROPIC_API_KEY is not set. Create an API key at https://console.anthropic.com/settings/keys, then export it with `export ANTHROPIC_API_KEY=\"your-api-key\"`. Run `neo doctor` to check your setup"
    );
    std::env::set_var("ANTHROPIC_API_KEY", "  sk-test  ");
    let client = Client::from_env().unwrap();
    std::env::remove_var("ANTHROPIC_API_KEY");
    assert_eq!(client.api_key, "sk-test");
    assert_eq!(client.endpoint, "https://api.anthropic.com/v1/messages");
    assert_eq!(client.version, "2023-06-01");
    assert_eq!(
        (client.max_retries, client.base_delay),
        (4, Duration::from_millis(500))
    );
    assert_eq!(client.name(), "anthropic");
}

// Go: TestComplete_HappyPath (+ conformance EveryProvider.test_authentication_headers)
#[tokio::test]
async fn happy_path() {
    let server = TestServer::start(|_| ok("hi")).await;
    let resp = complete(&server, model_request()).await.unwrap();
    assert_eq!(resp.stop_reason, "end_turn");
    assert_eq!(resp.content, vec![ContentBlock::text("hi")]);

    let request = &server.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.header("x-api-key"), "test");
    assert_eq!(request.header("anthropic-version"), "2023-06-01");
    assert_eq!(request.header("accept"), "text/event-stream");
    assert_eq!(request.header("content-type"), "application/json");
    assert!(!request.headers.contains_key("authorization"));
}

// Go: TestComplete_PreservesParallelCallsAndOrderedResults
#[tokio::test]
async fn preserves_parallel_calls_and_ordered_results() {
    let calls = [
        ContentBlock::tool_use("call_a", "read", input(json!({"path": "a"}))),
        ContentBlock::tool_use("call_b", "read", input(json!({"path": "b"}))),
    ];
    let body = sse_response(&calls, "tool_use", None);
    let server = TestServer::start(move |_| Reply::text(200, body.clone())).await;

    let first = complete(&server, model_request()).await.unwrap();
    assert_eq!(first.content, calls);
    assert_eq!(first.stop_reason, "tool_use");

    let mut req = model_request();
    req.messages = vec![
        Message::new(Role::Assistant, first.content),
        Message::new(
            Role::User,
            vec![
                ContentBlock::tool_result("call_a", "A", false),
                ContentBlock::tool_result("call_b", "B", false),
            ],
        ),
    ];
    complete(&server, req).await.unwrap();
    let sent = server.requests()[1].json();
    assert_eq!(
        sent["messages"],
        json!([
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_a", "name": "read", "input": {"path": "a"}},
                {"type": "tool_use", "id": "call_b", "name": "read", "input": {"path": "b"}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_a", "content": "A"},
                {"type": "tool_result", "tool_use_id": "call_b", "content": "B"}]},
        ])
    );
}

// Go: TestComplete_RetriesOn5xxThenSucceeds
#[tokio::test]
async fn retries_on_5xx_then_succeeds() {
    let server = TestServer::script(vec![
        Reply::text(503, "overloaded"),
        Reply::text(503, "overloaded"),
        ok("ok"),
    ])
    .await;
    let resp = complete(&server, model_request()).await.unwrap();
    assert_eq!(server.hits(), 3);
    assert_eq!(resp.content[0].text, "ok");
}

// conformance: Retries.test_5xx_statuses_are_retried, test_429_then_success
#[tokio::test]
async fn every_retryable_status_is_retried_with_identical_bytes() {
    let fast = |status: u16, body: &str| Reply::text(status, body).header("Retry-After", "0");
    let server = TestServer::script(vec![
        fast(429, OVERLOADED),
        fast(500, OVERLOADED),
        fast(502, "bad gateway"),
        fast(503, OVERLOADED),
        fast(529, OVERLOADED),
        ok("recovered"),
    ])
    .await;
    let mut client = test_client(&server);
    client.max_retries = 5;
    client.base_delay = Duration::from_secs(5);
    let mut req = model_request();
    req.messages = vec![Message::user_text("hi <there> & \u{2028} é")];
    req.tools = vec![ToolSpec {
        name: "bash".into(),
        description: "run".into(),
        input_schema: input(json!({"type": "object", "properties": {"b": {}, "a": {}}})),
    }];
    let start = Instant::now();
    let resp = client.complete(&Ctx::background(), req).await.unwrap();
    assert_eq!(resp.content[0].text, "recovered");
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "Retry-After: 0 skips the backoff"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    assert!(requests.iter().all(|r| r.body == requests[0].body));
}

// Go: TestComplete_RetriesOn429 (+ conformance Backoff.test_anthropic_retry_after_in_the_error_body)
#[tokio::test]
async fn retries_on_429_and_reads_retry_after_from_the_body() {
    let server = TestServer::script(vec![
        Reply::text(429, r#"{"retry_after":0}"#),
        Reply::text(
            529,
            r#"{"error":{"type":"overloaded_error","message":"Overloaded"},"retry_after":"0"}"#,
        ),
        ok("ok"),
    ])
    .await;
    let mut client = test_client(&server);
    client.base_delay = Duration::from_secs(5);
    let start = Instant::now();
    client
        .complete(&Ctx::background(), model_request())
        .await
        .unwrap();
    assert_eq!(server.hits(), 3);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "body hints skip the backoff"
    );
}

#[test]
fn retry_after_body_forms() {
    let parse = |body: &str| parse_retry_after_body(body.as_bytes());
    assert_eq!(
        parse(r#"{"retry_after":0}"#),
        RetryAfter::after(Duration::ZERO)
    );
    assert_eq!(
        parse(r#"{"retry_after":1.5}"#),
        RetryAfter::after(Duration::from_millis(1500))
    );
    assert_eq!(
        parse(r#"{"retry_after":"2"}"#),
        RetryAfter::after(Duration::from_secs(2))
    );
    for body in [
        r#"{"retry_after":-1}"#,
        r#"{"retry_after":"-1"}"#,
        r#"{"retry_after":"1.5"}"#,
        r#"{"retry_after":"soon"}"#,
        r#"{"retry_after":null}"#,
        r#"{"retry_after":true}"#,
        r#"{"error":{"message":"x"}}"#,
        "overloaded",
        "",
    ] {
        assert_eq!(parse(body), RetryAfter::absent(), "{body}");
    }
}

// Go: TestComplete_RetryAfterHeaderOverridesBodyHint
#[tokio::test]
async fn retry_after_header_overrides_body_hint() {
    let server = TestServer::script(vec![
        Reply::text(429, r#"{"retry_after":30}"#).header("Retry-After", "0"),
        ok("ok"),
    ])
    .await;
    let ctx = Ctx::background().with_timeout(Duration::from_secs(2));
    test_client(&server)
        .complete(&ctx, model_request())
        .await
        .unwrap();
    assert_eq!(server.hits(), 2);
}

// Go: TestSend_ReturnsRetryAfterHeader
#[tokio::test]
async fn send_returns_retry_after_header() {
    let when = http_date_in(5);
    let server =
        TestServer::start(move |_| Reply::text(429, "slow down").header("Retry-After", &when))
            .await;
    let response = test_client(&server).send(b"{}").await.unwrap();
    assert_eq!(response.status().as_u16(), 429);
    let hint = retry::retry_after_from(&response);
    assert!(hint.present);
    assert!(
        hint.delay > Duration::ZERO && hint.delay <= Duration::from_secs(5),
        "delay = {:?}, want within the HTTP-date window",
        hint.delay
    );
}

// Go: TestComplete_DoesNotRetry4xxClientErrors (+ conformance test_http_400_is_not_retried)
#[tokio::test]
async fn does_not_retry_4xx_client_errors() {
    let server = TestServer::start(|_| {
        Reply::text(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"bad request"}}"#,
        )
    })
    .await;
    let err = complete(&server, model_request()).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "anthropic 400 invalid_request_error: bad request"
    );
    assert!(matches!(err, Error::Http(e) if e.status == 400));
    assert_eq!(server.hits(), 1);
}

// conformance: EveryProvider.test_auth_errors_carry_a_hint,
// test_non_json_error_body_is_excerpted, Retries.test_408_is_retried_only_by_google
#[tokio::test]
async fn client_error_messages() {
    for (status, body, want) in [
        (
            401,
            r#"{"error":{"message":"invalid key"}}"#,
            "anthropic 401: invalid key (check ANTHROPIC_API_KEY)",
        ),
        (
            403,
            r#"{"error":{"message":"invalid key"}}"#,
            "anthropic 403: invalid key (check ANTHROPIC_API_KEY)",
        ),
        (
            404,
            "<html>\n  not   found\n</html>",
            "anthropic 404: <html> not found </html>",
        ),
        (400, "", "anthropic 400"),
        (
            408,
            r#"{"error":{"message":"timeout"}}"#,
            "anthropic 408: timeout",
        ),
    ] {
        let server = TestServer::start(move |_| Reply::text(status, body)).await;
        let err = complete(&server, model_request()).await.unwrap_err();
        assert_eq!(err.to_string(), want);
        assert_eq!(server.hits(), 1);
    }
}

// Go: TestComplete_GivesUpAfterMaxRetries (+ conformance test_gives_up_after_five_attempts)
#[tokio::test]
async fn gives_up_after_max_retries() {
    let server = TestServer::start(|_| Reply::text(503, "")).await;
    let mut client = test_client(&server);
    client.max_retries = 2;
    let err = client
        .complete(&Ctx::background(), model_request())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "anthropic 503");
    assert_eq!(server.hits(), 3); // attempt 0 + 2 retries

    let server =
        TestServer::start(|_| Reply::text(503, OVERLOADED).header("Retry-After", "0")).await;
    let mut client = test_client(&server);
    client.max_retries = 4;
    let err = client
        .complete(&Ctx::background(), model_request())
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "anthropic 503 overloaded_error: Overloaded"
    );
    assert_eq!(server.hits(), 5);
}

// Go: TestComplete_SystemBlocksCarryCacheControl
#[tokio::test]
async fn system_blocks_carry_cache_control() {
    let server = TestServer::start(|_| ok("ok")).await;
    let mut req = model_request();
    req.system = "ignored when blocks are present".into();
    req.system_blocks = vec![
        LlmSystemBlock {
            text: "static base".into(),
            cache: true,
        },
        LlmSystemBlock {
            text: String::new(),
            cache: true,
        },
        LlmSystemBlock {
            text: "dynamic tail".into(),
            cache: false,
        },
    ];
    complete(&server, req).await.unwrap();
    assert_eq!(
        server.requests()[0].json()["system"],
        json!([
            {"type": "text", "text": "static base", "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": "dynamic tail"},
        ])
    );
}

// Go: TestComplete_FallsBackToSystemString
#[tokio::test]
async fn falls_back_to_system_string() {
    let server = TestServer::start(|_| ok("ok")).await;
    let mut req = model_request();
    req.system = "plain prompt".into();
    complete(&server, req).await.unwrap();
    let sent = server.requests()[0].json();
    assert_eq!(sent["system"], json!("plain prompt"));
    assert!(!server.requests()[0].text().contains("cache_control"));
}

#[test]
fn system_payload_omission_follows_go() {
    // Go's omitempty drops a nil interface, not an empty string held in one:
    // a request with no system prompt at all still sends "system": "".
    assert_eq!(system_payload(&Request::default()), SystemPayload::Text(""));
    let only_empty_blocks = Request {
        system: "unused".into(),
        system_blocks: vec![LlmSystemBlock {
            text: String::new(),
            cache: true,
        }],
        ..Default::default()
    };
    assert_eq!(system_payload(&only_empty_blocks), SystemPayload::Absent);
    let body = |req: &Request| {
        serde_json::to_value(ApiRequest {
            model: "m",
            system: system_payload(req),
            messages: wire_messages(&req.messages, cache_requested(req)),
            tools: &req.tools,
            max_tokens: 1,
            stream: true,
        })
        .unwrap()
    };
    assert_eq!(
        body(&Request::default()),
        json!({"model": "m", "system": "", "messages": [], "max_tokens": 1, "stream": true})
    );
    assert_eq!(
        body(&only_empty_blocks),
        json!({"model": "m", "messages": [], "max_tokens": 1, "stream": true})
    );
}

// Go: TestComplete_ParsesCacheUsage
#[tokio::test]
async fn parses_cache_usage() {
    let body = sse_response(
        &[ContentBlock::text("ok")],
        "end_turn",
        Some(json!({"input_tokens": 5, "output_tokens": 7,
            "cache_creation_input_tokens": 100, "cache_read_input_tokens": 200})),
    );
    let server = TestServer::start(move |_| Reply::text(200, body.clone())).await;
    let resp = complete(&server, model_request()).await.unwrap();
    assert_eq!(
        resp.usage,
        Usage {
            input_tokens: 5,
            output_tokens: 7,
            cache_creation_tokens: 100,
            cache_read_tokens: 200
        }
    );
}

// Go: TestComplete_StripsForeignRawBlocksFromMessages
#[tokio::test]
async fn strips_foreign_raw_blocks_from_messages() {
    let server = TestServer::start(|_| ok("ok")).await;
    // A transcript resumed from a Gemini session: neutral text and tool blocks
    // carry opaque Gemini replay metadata, plus a raw-only thought block. The
    // neutral history must survive without any foreign wire data.
    let mut text_block = ContentBlock::text("hello");
    text_block.raw = raw(r#"{"text":"hello","thoughtSignature":"text-signature"}"#);
    let mut tool_block =
        ContentBlock::tool_use("call_1", "read", input(json!({"path": "README.md"})));
    tool_block.raw = raw(
        r#"{"functionCall":{"name":"read","args":{"path":"README.md"}},"thoughtSignature":"tool-signature"}"#,
    );
    let thought = |text: &str| ContentBlock {
        kind: "raw".into(),
        raw: raw(text),
        ..Default::default()
    };
    let mut req = model_request();
    req.messages = vec![
        Message::user_text("hi"),
        Message::new(
            Role::Assistant,
            vec![
                thought(r#"{"thought":true,"thoughtSignature":"private"}"#),
                text_block,
                tool_block,
            ],
        ),
        Message::new(
            Role::User,
            vec![ContentBlock::tool_result("call_1", "Neo", false)],
        ),
        Message::new(
            Role::Assistant,
            vec![thought(r#"{"thought":true,"thoughtSignature":"tail"}"#)],
        ),
    ];
    complete(&server, req).await.unwrap();

    let request = &server.requests()[0];
    assert!(!request.text().contains("raw"), "{}", request.text());
    assert!(!request.text().contains("ignature"), "{}", request.text());
    assert_eq!(
        request.json()["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "hi"}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "hello"},
                {"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "README.md"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "Neo"}]},
        ])
    );
}

// Go: TestComplete_MaxTokens (both subtests)
#[tokio::test]
async fn max_tokens() {
    for (name, request, want) in [
        ("defaults when unset", 0, DEFAULT_MAX_TOKENS),
        ("honors an explicit value", 4096, 4096),
    ] {
        let server = TestServer::start(|_| ok("ok")).await;
        let mut req = model_request();
        req.max_tokens = request;
        complete(&server, req).await.unwrap();
        assert_eq!(
            server.requests()[0].json()["max_tokens"],
            json!(want),
            "{name}"
        );
    }
    assert_eq!(DEFAULT_MAX_TOKENS, 16384);
}

fn cache_marks(sent: &Value) -> Vec<(usize, usize)> {
    let mut marked = Vec::new();
    for (mi, message) in sent["messages"].as_array().unwrap().iter().enumerate() {
        for (bi, block) in message["content"].as_array().unwrap().iter().enumerate() {
            if block.get("cache_control").is_some() {
                assert_eq!(block["cache_control"], json!({"type": "ephemeral"}));
                marked.push((mi, bi));
            }
        }
    }
    marked
}

// Go: TestComplete_CachesTheConversationPrefix (both subtests)
#[tokio::test]
async fn caches_the_conversation_prefix() {
    let transcript = vec![
        Message::user_text("first"),
        Message::new(
            Role::Assistant,
            vec![ContentBlock::tool_use("t1", "bash", Input::new())],
        ),
        Message::new(
            Role::User,
            vec![
                ContentBlock::tool_result("t1", "out", false),
                ContentBlock::text("keep going"),
            ],
        ),
    ];
    let block = |text: &str, cache| LlmSystemBlock {
        text: text.into(),
        cache,
    };
    for (name, system_blocks, want) in [
        (
            "caching enabled",
            vec![block("base", true), block("tail", false)],
            vec![(2, 1)],
        ),
        (
            "caching disabled",
            vec![block("base", false), block("tail", false)],
            vec![],
        ),
    ] {
        let server = TestServer::start(|_| ok("ok")).await;
        let mut req = model_request();
        req.system_blocks = system_blocks;
        req.messages = transcript.clone();
        complete(&server, req).await.unwrap();
        // Exactly one breakpoint, on the final block of the final message.
        assert_eq!(cache_marks(&server.requests()[0].json()), want, "{name}");
    }
}

// conformance: Anthropic.test_request_shape, test_cache_breakpoint_moves_to_the_last_block,
// test_error_tool_result_is_flagged
#[tokio::test]
async fn request_shape_matches_the_go_wire_format() {
    let server = TestServer::start(|_| ok("ok")).await;
    let system_blocks = vec![
        LlmSystemBlock {
            text: "You are neo.".into(),
            cache: true,
        },
        LlmSystemBlock {
            text: "\n\n# Environment\n\n".into(),
            cache: false,
        },
    ];
    let tools = vec![ToolSpec {
        name: "bash".into(),
        description: "Run a command.".into(),
        input_schema: input(json!({"type": "object", "required": ["command"],
            "properties": {"command": {"type": "string"}}})),
    }];
    let req = Request {
        model: "claude-opus-5".into(),
        system_blocks: system_blocks.clone(),
        tools: tools.clone(),
        messages: vec![Message::user_text("hi")],
        ..Default::default()
    };
    complete(&server, req).await.unwrap();
    assert_eq!(
        server.requests()[0].json(),
        json!({
            "model": "claude-opus-5",
            "system": [
                {"type": "text", "text": "You are neo.", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "\n\n# Environment\n\n"}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}],
            "tools": [{"name": "bash", "description": "Run a command.", "input_schema": {
                "type": "object", "required": ["command"], "properties": {"command": {"type": "string"}}}}],
            "max_tokens": 16384,
            "stream": true,
        })
    );
    // Keys are written in a fixed order, objects inside tool schemas sorted.
    assert!(server.requests()[0].text().starts_with(r#"{"model":"claude-opus-5","system":[{"type":"text","text":"You are neo.","cache_control":{"type":"ephemeral"}},"#));
    assert!(server.requests()[0].text().contains(
        r#""input_schema":{"properties":{"command":{"type":"string"}},"required":["command"],"type":"object"}"#
    ));

    // Second turn: two tool calls, an empty result and a failed one. The
    // breakpoint moves to the last block; empty content is omitted.
    let req = Request {
        model: "claude-opus-5".into(),
        system_blocks,
        tools,
        messages: vec![
            Message::user_text("hi"),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::tool_use("c1", "bash", input(json!({"command": "true"}))),
                    ContentBlock::tool_use("c2", "bash", input(json!({"command": "exit 3"}))),
                ],
            ),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::tool_result("c1", "", false),
                    ContentBlock::tool_result("c2", "error: exit 3\n", true),
                ],
            ),
        ],
        ..Default::default()
    };
    complete(&server, req).await.unwrap();
    let sent = server.requests()[1].json();
    assert_eq!(cache_marks(&sent), vec![(2, 1)]);
    assert_eq!(
        sent["messages"][1],
        json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "c1", "name": "bash", "input": {"command": "true"}},
            {"type": "tool_use", "id": "c2", "name": "bash", "input": {"command": "exit 3"}}]})
    );
    assert_eq!(
        sent["messages"][2]["content"],
        json!([
            {"type": "tool_result", "tool_use_id": "c1"},
            {"type": "tool_result", "tool_use_id": "c2", "content": "error: exit 3\n",
             "is_error": true, "cache_control": {"type": "ephemeral"}}])
    );
}

// Go: TestWireMessages_DropsRawAndUnsupportedBlocks
#[test]
fn wire_messages_drops_raw_and_unsupported_blocks() {
    let mut text_block = ContentBlock::text("hi");
    text_block.raw = raw(r#"{"x":1}"#);
    let messages = vec![
        Message::new(
            Role::Assistant,
            vec![ContentBlock {
                kind: "reasoning".into(),
                raw: raw(r#"{"x":1}"#),
                ..Default::default()
            }],
        ),
        Message::new(Role::User, vec![text_block]),
    ];
    let out = wire_messages(&messages, false);
    assert_eq!(out.len(), 1, "the reasoning-only message is dropped");
    assert_eq!(
        serde_json::to_string(&out).unwrap(),
        r#"[{"role":"user","content":[{"type":"text","text":"hi"}]}]"#
    );
    // Nothing to mark when every message was dropped.
    assert!(wire_messages(&messages[..1], true).is_empty());
}

// Go: TestWireMessages_KeepsEmptyToolUseInput. The Messages API requires
// input on every tool_use; an empty map used to vanish from the wire and the
// replayed transcript was rejected.
#[test]
fn wire_messages_keeps_empty_tool_use_input() {
    for arguments in [None, Some(Input::new())] {
        let mut block = ContentBlock::tool_use("t1", "ls", Input::new());
        block.input = arguments;
        let messages = [Message::new(Role::Assistant, vec![block])];
        let out = wire_messages(&messages, false);
        assert_eq!(
            serde_json::to_string(&out[0].content[0]).unwrap(),
            r#"{"type":"tool_use","id":"t1","name":"ls","input":{}}"#
        );
    }
    let messages = [Message::new(
        Role::Assistant,
        vec![ContentBlock::tool_use(
            "t1",
            "read",
            input(json!({"path": "a", "limit": 2})),
        )],
    )];
    let out = wire_messages(&messages, true);
    assert_eq!(
        serde_json::to_string(&out[0].content[0]).unwrap(),
        r#"{"type":"tool_use","id":"t1","name":"read","input":{"limit":2,"path":"a"},"cache_control":{"type":"ephemeral"}}"#
    );
    // Only tool_use blocks carry input.
    let mut odd = ContentBlock::text("x");
    odd.input = Some(input(json!({"a": 1})));
    let messages = [Message::new(Role::User, vec![odd])];
    assert_eq!(
        serde_json::to_string(&wire_messages(&messages, false)[0].content[0]).unwrap(),
        r#"{"type":"text","text":"x"}"#
    );
}

#[test]
fn image_blocks_keep_their_source() {
    let image = ContentBlock {
        kind: "image".into(),
        source: Some(ImageSource {
            kind: "base64".into(),
            media_type: "image/png".into(),
            data: "QUJD".into(),
        }),
        ..Default::default()
    };
    let messages = [Message::new(Role::User, vec![image])];
    assert_eq!(
        serde_json::to_string(&wire_messages(&messages, false)).unwrap(),
        r#"[{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"QUJD"}}]}]"#
    );
}

// Go: TestComplete_CancellationReportsItself. Cancelling mid-generation must
// surface as a context error, not as an empty success or a decode failure.
#[tokio::test]
async fn cancellation_reports_itself() {
    let server = TestServer::start(|_| Reply::headers_then_hang()).await;
    let ctx = Ctx::background().with_cancel();
    let canceller = ctx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        canceller.cancel();
    });
    let start = Instant::now();
    let err = test_client(&server)
        .complete(&ctx, model_request())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "context canceled");
    assert!(matches!(err, Error::Context(_)));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(server.hits(), 1);
}

// conformance: Backoff.test_run_timeout_interrupts_a_slow_response / _the_backoff
#[tokio::test]
async fn deadline_reports_itself_exactly() {
    let server = TestServer::start(|_| Reply::Stall).await;
    let ctx = Ctx::background().with_timeout(Duration::from_millis(60));
    let err = test_client(&server)
        .complete(&ctx, model_request())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "context deadline exceeded");

    let server =
        TestServer::start(|_| Reply::text(429, OVERLOADED).header("Retry-After", "20")).await;
    let ctx = Ctx::background().with_timeout(Duration::from_millis(500));
    let start = Instant::now();
    let err = test_client(&server)
        .complete(&ctx, model_request())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "context deadline exceeded");
    assert_eq!(server.hits(), 1);
    assert!(start.elapsed() < Duration::from_secs(5));
}

fn partial_frames() -> Vec<String> {
    let frames = sse_frames(
        &[ContentBlock::text("this reply is cut off")],
        "end_turn",
        None,
    );
    frames[..frames.len() / 2].to_vec()
}

// conformance: AnthropicStream.test_mid_stream_disconnect_is_retried,
// test_stream_that_ends_cleanly_without_message_stop_is_retried,
// test_error_event_is_retried, Retries.test_dropped_connection_is_retried
#[tokio::test]
async fn broken_streams_are_retried() {
    let start = event(json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}}));
    let error = event(
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    );
    let broken = [
        Reply::Chunks {
            status: 200,
            chunks: partial_frames(),
            terminate: false,
        },
        Reply::Chunks {
            status: 200,
            chunks: partial_frames(),
            terminate: true,
        },
        Reply::sse(vec![start, error]),
        Reply::Disconnect,
    ];
    for first in broken {
        let name = format!("{first:?}");
        let server = TestServer::script(vec![first, ok("complete reply")]).await;
        let resp = complete(&server, model_request()).await.unwrap();
        assert_eq!(
            resp.content,
            vec![ContentBlock::text("complete reply")],
            "{name}"
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "{name}");
        assert_eq!(requests[0].body, requests[1].body);
    }
}

#[tokio::test]
async fn a_stream_that_never_completes_fails_with_the_stream_error() {
    let server = TestServer::start(|_| Reply::Chunks {
        status: 200,
        chunks: partial_frames(),
        terminate: true,
    })
    .await;
    let mut client = test_client(&server);
    client.max_retries = 1;
    let err = client
        .complete(&Ctx::background(), model_request())
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "anthropic: stream ended before the response was complete"
    );
    assert_eq!(server.hits(), 2);

    let error = event(
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    );
    let server = TestServer::start(move |_| Reply::sse(vec![error.clone()])).await;
    let mut client = test_client(&server);
    client.max_retries = 0;
    let err = client
        .complete(&Ctx::background(), model_request())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "anthropic: Overloaded");
}

// conformance: AnthropicStream.test_malformed_event_is_fatal_and_not_retried,
// EveryProvider.test_malformed_tool_arguments
#[tokio::test]
async fn undecodable_streams_are_fatal_and_not_retried() {
    let start = event(json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}}));
    let server = TestServer::script(vec![
        Reply::sse(vec![
            start,
            "event: content_block_delta\ndata: {not json\n\n".into(),
        ]),
        ok("never"),
    ])
    .await;
    let err = complete(&server, model_request())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("decode stream event: "), "{err}");
    assert!(err.ends_with(" (data: {not json)"), "{err}");
    assert_eq!(server.hits(), 1);

    let frames = vec![
        event(json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "c1", "name": "bash", "input": {}}})),
        event(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"command\": "}})),
        event(json!({"type": "content_block_stop", "index": 0})),
    ];
    let server = TestServer::script(vec![Reply::sse(frames), ok("never")]).await;
    let err = complete(&server, model_request())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("decode tool input for bash: "), "{err}");
    assert_eq!(server.hits(), 1);
}

// A connection that drops in the middle of a line: Go's scanner hands the
// partial line to the decoder before reporting the read error, so this is a
// permanent decode error rather than a retry. Kept for compatibility.
#[tokio::test]
async fn a_line_cut_mid_event_is_a_decode_error_like_go() {
    let server = TestServer::script(vec![
        Reply::Chunks {
            status: 200,
            chunks: vec![
                "data: {\"type\":\"message_start\",\"message\":{}}\n\ndata: {\"type\":\"content_bl"
                    .into(),
            ],
            terminate: false,
        },
        ok("never"),
    ])
    .await;
    let err = complete(&server, model_request())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("decode stream event: "), "{err}");
    assert!(err.ends_with(" (data: {\"type\":\"content_bl)"), "{err}");
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
async fn tool_calls_round_trip_through_a_chunked_stream() {
    let blocks = [
        ContentBlock::text("Writing the file."),
        ContentBlock::tool_use(
            "call_1",
            "write_file",
            input(json!({"path": "out.txt", "content": "data\n"})),
        ),
        ContentBlock::tool_use("call_2", "bash", Input::new()),
    ];
    let frames = sse_frames(
        &blocks,
        "tool_use",
        Some(json!({"input_tokens": 10, "output_tokens": 5})),
    );
    let server = TestServer::start(move |_| Reply::Slow {
        chunks: frames.clone(),
        gap: Duration::from_millis(1),
        then_hang: false,
    })
    .await;
    let resp = complete(&server, model_request()).await.unwrap();
    assert_eq!(resp.stop_reason, "tool_use");
    assert_eq!(resp.content[0], blocks[0]);
    assert_eq!(resp.content[1], blocks[1]);
    assert_eq!(resp.content[2].name, "bash");
    assert!(resp.content[2].input_or_empty().is_empty());
    assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (10, 5));
}

#[test]
fn parse_stream_is_reachable_from_client_tests() {
    assert!(parse_stream(&text("x")).is_ok());
}

// The log points Go has, with payloads summarised and no credential in them.
#[test]
fn debug_log_records_the_request_without_the_key() {
    let _guard = env_lock();
    let path = std::env::temp_dir().join(format!("neo-providers-log-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    std::env::set_var("NEO_LOG", &path);
    neo_base::logx::init_from_env().unwrap();
    std::env::remove_var("NEO_LOG");

    // The guard is held by this plain test function; the async part runs on
    // its own runtime so no lock is held across an await.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let server = TestServer::script(vec![
            Reply::text(503, OVERLOADED).header("Retry-After", "0"),
            ok("ok"),
            Reply::text(400, r#"{"error":{"message":"bad"}}"#),
        ])
        .await;
        let mut client = test_client(&server);
        client.api_key = "sk-ant-secret-key-123".into();
        let mut req = model_request();
        req.model = "log-test-model".into();
        req.messages = vec![Message::user_text("marker-in-the-payload")];
        client
            .complete(&Ctx::background(), req.clone())
            .await
            .unwrap();
        client.complete(&Ctx::background(), req).await.unwrap_err();
    });
    neo_base::logx::close();

    let log = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    // Other tests may log concurrently; look only at this client's records.
    let records: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|record| record["provider"] == "anthropic")
        .collect();
    let with = |msg: &str| -> Vec<&Value> { records.iter().filter(|r| r["msg"] == msg).collect() };
    let request: Vec<&Value> = with("provider request")
        .into_iter()
        .filter(|r| r["model"] == "log-test-model")
        .collect();
    assert_eq!(request.len(), 2);
    assert_eq!(request[0]["level"], "DEBUG");
    assert_eq!(
        (&request[0]["messages"], &request[0]["tools"]),
        (&json!(1), &json!(0))
    );
    assert!(
        request[0]["payload"]["bytes"].as_u64().unwrap() > 0,
        "payloads are summarised"
    );
    assert!(with("provider attempt")
        .iter()
        .any(|r| r["attempt"] == 2 && r["max_attempts"] == 4));
    let retry = with("provider retry scheduled");
    assert!(retry.iter().any(|r| r["reason"] == "http_retryable"
        && r["status"] == 503
        && r["delay"] == "0s"
        && r["retry_after_present"] == true));
    assert!(with("provider response").iter().any(|r| r["status"] == 200
        && r["items"] == 1
        && r["stop_reason"] == "end_turn"
        && r["usage"]["input_tokens"] == 0));
    assert!(with("provider client error")
        .iter()
        .any(|r| r["status"] == 400));
    assert!(
        !log.contains("sk-ant-secret-key-123"),
        "the API key must never be logged"
    );
    assert!(
        !log.contains("marker-in-the-payload"),
        "payloads are not logged unless verbose"
    );
}
