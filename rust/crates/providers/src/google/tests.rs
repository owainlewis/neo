use super::*;
use crate::testserver::{env_lock, test_http_client, Reply, TestServer};
use neo_llm::{ImageSource, SystemBlock};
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

fn image(kind: &str, media_type: &str, data: &str) -> ContentBlock {
    ContentBlock {
        kind: "image".into(),
        source: Some(ImageSource {
            kind: kind.into(),
            media_type: media_type.into(),
            data: data.into(),
        }),
        ..Default::default()
    }
}

fn test_client(server: &TestServer) -> Client {
    Client {
        api_key: "test-key".into(),
        endpoint: server.url(),
        http: test_http_client(),
        max_retries: 0,
        base_delay: Duration::from_millis(1),
    }
}

fn gemini(messages: Vec<Message>) -> LlmRequest {
    LlmRequest {
        model: "gemini-test".into(),
        messages,
        ..Default::default()
    }
}

async fn complete(server: &TestServer, req: LlmRequest) -> Result<LlmResponse, Error> {
    test_client(server).complete(&Ctx::background(), req).await
}

/// A server that answers with these bodies in order.
async fn replies(bodies: &[&str]) -> TestServer {
    TestServer::script(bodies.iter().map(|body| Reply::text(200, *body)).collect()).await
}

fn contents(messages: &[Message]) -> Value {
    serde_json::to_value(to_contents(messages)).unwrap()
}

const TEXT_OK: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#;
const DONE: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}]}"#;

// Go: TestNew_UsesAPIKeyFromEnvironment
#[test]
fn uses_api_key_from_environment() {
    let _guard = env_lock();
    std::env::set_var("GOOGLE_API_KEY", "test-env-key");
    let client = Client::from_env();
    std::env::remove_var("GOOGLE_API_KEY");
    let client = client.unwrap();
    assert_eq!(client.api_key, "test-env-key");
    assert_eq!(client.name(), "google");
    assert_eq!(
        client.endpoint,
        "https://generativelanguage.googleapis.com/v1beta/models"
    );
    assert_eq!(
        (client.max_retries, client.base_delay),
        (4, Duration::from_millis(500))
    );
}

// Go: TestNew_MissingAPIKey
#[test]
fn missing_api_key() {
    let _guard = env_lock();
    std::env::set_var("GOOGLE_API_KEY", "");
    let err = Client::from_env().unwrap_err().to_string();
    std::env::remove_var("GOOGLE_API_KEY");
    assert_eq!(
        err,
        "GOOGLE_API_KEY is not set. Create an API key at https://aistudio.google.com/app/apikey, then export it with `export GOOGLE_API_KEY=\"your-api-key\"`. Run `neo doctor` to check your setup"
    );
}

// Go: TestComplete_BuildsRequestWithSystemPromptMessagesAndTools
#[tokio::test]
async fn builds_request_with_system_prompt_messages_and_tools() {
    let server = replies(&[TEXT_OK]).await;
    let req = LlmRequest {
        model: "gemini-test".into(),
        system: "you are neo".into(),
        max_tokens: 123,
        messages: vec![Message::new(
            Role::User,
            vec![
                ContentBlock::text("hello"),
                image("base64", "image/png", "aW1hZ2U="),
            ],
        )],
        tools: vec![ToolSpec {
            name: "bash".into(),
            description: "run shell".into(),
            input_schema: input(
                json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
            ),
        }],
        ..Default::default()
    };
    complete(&server, req).await.unwrap();

    let request = &server.requests()[0];
    assert_eq!(request.method, "POST");
    // The key travels in a header, never in the URL.
    assert_eq!(request.path, "/gemini-test:generateContent");
    assert_eq!(request.header("x-goog-api-key"), "test-key");
    assert_eq!(request.header("content-type"), "application/json");
    assert!(!request.headers.contains_key("authorization"));
    assert_eq!(
        request.text(),
        concat!(
            r#"{"systemInstruction":{"parts":[{"text":"you are neo"}]},"#,
            r#""contents":[{"role":"user","parts":[{"text":"hello"},{"inlineData":{"mimeType":"image/png","data":"aW1hZ2U="}}]}],"#,
            r#""tools":[{"functionDeclarations":[{"name":"bash","description":"run shell","parameters":{"properties":{"cmd":{"type":"string"}},"type":"object"}}]}],"#,
            r#""generationConfig":{"maxOutputTokens":123}}"#
        )
    );
}

// conformance: Google.test_request_shape
#[tokio::test]
async fn request_shape_matches_the_go_wire_format() {
    let server = replies(&[TEXT_OK, TEXT_OK]).await;
    let block = |text: &str, cache| SystemBlock {
        text: text.into(),
        cache,
    };
    let req = LlmRequest {
        system_blocks: vec![block("base", true), block("", false), block("env", false)],
        tools: vec![
            ToolSpec {
                name: "bash".into(),
                description: String::new(),
                input_schema: Input::new(),
            },
            ToolSpec {
                name: "glob".into(),
                description: "match".into(),
                input_schema: input(json!({"type": "object"})),
            },
        ],
        messages: vec![
            Message::user_text("hi"),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::text("Running."),
                    ContentBlock::tool_use("c1", "bash", input(json!({"command": "echo hi"}))),
                    ContentBlock::tool_use("c2", "bash", input(json!({"command": "exit 1"}))),
                ],
            ),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::tool_result("c1", "hi\n", false),
                    ContentBlock::tool_result("c2", "error: exit 1\n", true),
                ],
            ),
        ],
        ..Default::default()
    };
    complete(&server, req).await.unwrap();
    let request = &server.requests()[0];
    assert_eq!(
        request.path, "/gemini-3.5-flash:generateContent",
        "default model"
    );
    assert_eq!(
        request.json(),
        json!({
            "systemInstruction": {"parts": [{"text": "base\n\nenv"}]},
            "contents": [
                {"role": "user", "parts": [{"text": "hi"}]},
                {"role": "model", "parts": [
                    {"text": "Running."},
                    {"functionCall": {"id": "c1", "name": "bash", "args": {"command": "echo hi"}}},
                    {"functionCall": {"id": "c2", "name": "bash", "args": {"command": "exit 1"}}}]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "c1", "name": "bash", "response": {"output": "hi\n"}}},
                    {"functionResponse": {"id": "c2", "name": "bash", "response": {"error": "error: exit 1\n"}}}]},
            ],
            "tools": [{"functionDeclarations": [
                {"name": "bash"},
                {"name": "glob", "description": "match", "parameters": {"type": "object"}}]}],
        })
    );

    // Nothing optional: only `contents`, and it is an array even when empty.
    complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(server.requests()[1].text(), r#"{"contents":[]}"#);
}

// conformance: Google.test_model_name_is_path_escaped
#[tokio::test]
async fn model_name_is_path_escaped() {
    let server = replies(&[TEXT_OK]).await;
    let mut client = test_client(&server);
    client.endpoint = format!("{}/v1beta/models/", server.url());
    let mut req = gemini(vec![]);
    req.model = "tuned/my model".into();
    client.complete(&Ctx::background(), req).await.unwrap();
    assert_eq!(
        server.requests()[0].path,
        "/v1beta/models/tuned%2Fmy%20model:generateContent"
    );
    assert_eq!(path_escape("gemini-3.5-flash"), "gemini-3.5-flash");
    assert_eq!(path_escape("a?b#c%d\"é"), "a%3Fb%23c%25d%22%C3%A9");
    assert_eq!(path_escape("-_.~$&+=:@"), "-_.~$&+=:@");
    assert_eq!(path_escape("!*'(),;"), "%21%2A%27%28%29%2C%3B");
}

// Go: TestComplete_ParsesTextResponse
#[tokio::test]
async fn parses_text_response() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2,"thoughtsTokenCount":3,"cachedContentTokenCount":4}}"#,
    ])
    .await;
    let resp = complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(resp.stop_reason, "end_turn");
    assert_eq!(resp.content, vec![ContentBlock::text("hi")]);
    // promptTokenCount is 7 with 4 of it cached; `Usage` partitions them, so
    // input_tokens carries only the uncached 3 and the total is still 7.
    assert_eq!(
        resp.usage,
        Usage {
            input_tokens: 3,
            output_tokens: 5,
            cache_creation_tokens: 0,
            cache_read_tokens: 4
        }
    );
    assert_eq!(resp.usage.prompt_tokens(), 7);
}

// Go: TestComplete_ParsesToolCallResponse
#[tokio::test]
async fn parses_tool_call_response() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_1","name":"bash","args":{"cmd":"ls","n":2.0}}}]},"finishReason":"STOP"}]}"#,
    ])
    .await;
    let resp = complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(resp.stop_reason, "tool_use");
    assert_eq!(resp.content.len(), 1);
    let block = &resp.content[0];
    assert_eq!(
        (block.kind.as_str(), block.id.as_str(), block.name.as_str()),
        ("tool_use", "call_1", "bash")
    );
    // The decoded arguments re-serialise as Go would (2.0 becomes 2); the
    // preserved part keeps the original bytes.
    assert_eq!(
        serde_json::to_string(&block.input).unwrap(),
        r#"{"cmd":"ls","n":2}"#
    );
    assert_eq!(
        block.raw.as_ref().unwrap().get(),
        r#"{"functionCall":{"id":"call_1","name":"bash","args":{"cmd":"ls","n":2.0}}}"#
    );
}

// Go: TestComplete_SerializesToolResultContinuation
#[tokio::test]
async fn serializes_tool_result_continuation() {
    let server =
        replies(&[r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]}}]}"#])
            .await;
    let req = gemini(vec![
        Message::new(
            Role::Assistant,
            vec![ContentBlock::tool_use(
                "call_1",
                "bash",
                input(json!({"cmd": "ls"})),
            )],
        ),
        Message::new(
            Role::User,
            vec![ContentBlock::tool_result("call_1", "file.txt", false)],
        ),
    ]);
    let resp = complete(&server, req).await.unwrap();
    assert_eq!(
        resp.stop_reason, "end_turn",
        "a missing finishReason is a normal stop"
    );
    assert_eq!(
        server.requests()[0].json()["contents"],
        json!([
            {"role": "model", "parts": [{"functionCall": {"id": "call_1", "name": "bash", "args": {"cmd": "ls"}}}]},
            {"role": "user", "parts": [{"functionResponse": {"id": "call_1", "name": "bash", "response": {"output": "file.txt"}}}]},
        ])
    );
}

// Go: TestComplete_PreservesThoughtSignatureAcrossToolContinuation
#[tokio::test]
async fn preserves_thought_signature_across_tool_continuation() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"bash","args":{"cmd":"pwd"}},"thoughtSignature":"opaque-signature"}]},"finishReason":"STOP"}]}"#,
        DONE,
    ])
    .await;
    let first = complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(first.content.len(), 1);
    assert_eq!(
        (first.content[0].kind.as_str(), first.content[0].id.as_str()),
        ("tool_use", "bash")
    );
    assert!(
        first.content[0].raw.is_some(),
        "the tool call keeps its Gemini part"
    );

    let id = first.content[0].id.clone();
    let messages = vec![
        Message::new(Role::Assistant, first.content),
        Message::new(
            Role::User,
            vec![ContentBlock::tool_result(id, "/repo", false)],
        ),
    ];
    complete(&server, gemini(messages)).await.unwrap();
    // The signature-bearing call is replayed unchanged, without a wire id,
    // and its result keeps the call's wire identity (no id either).
    assert_eq!(
        server.requests()[1].text(),
        concat!(
            r#"{"contents":[{"role":"model","parts":[{"functionCall":{"name":"bash","args":{"cmd":"pwd"}},"thoughtSignature":"opaque-signature"}]},"#,
            r#"{"role":"user","parts":[{"functionResponse":{"name":"bash","response":{"output":"/repo"}}}]}]}"#
        )
    );
}

// Go: TestComplete_PreservesEmptySignaturePartWithoutShowingItAsText
#[tokio::test]
async fn preserves_empty_signature_part_without_showing_it_as_text() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"visible"},{"text":"","thoughtSignature":"tail-signature"}]},"finishReason":"STOP"}]}"#,
    ])
    .await;
    let resp = complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(resp.content.len(), 2);
    assert_eq!(resp.content[0], ContentBlock::text("visible"));
    assert_eq!(resp.content[1].kind, "raw");
    assert_eq!(
        contents(&[Message::new(Role::Assistant, resp.content)]),
        json!([{"role": "model", "parts": [
            {"text": "visible"},
            {"text": "", "thoughtSignature": "tail-signature"}]}])
    );
}

// Go: TestComplete_DoesNotExposeThoughtParts
#[tokio::test]
async fn does_not_expose_thought_parts() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"internal summary","thought":true,"thoughtSignature":"thought-signature"},{"text":"answer"}]},"finishReason":"STOP"}]}"#,
    ])
    .await;
    let resp = complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(resp.content.len(), 2);
    assert_eq!(resp.content[0].kind, "raw");
    assert_eq!(resp.content[0].text, "");
    assert_eq!(resp.content[1], ContentBlock::text("answer"));
}

// conformance: Google.test_thought_signatures_are_replayed
#[tokio::test]
async fn thought_signatures_and_unknown_fields_are_replayed_verbatim() {
    let parts = r#"[{"text":"private","thought":true,"thoughtSignature":"sig-0"},{"text": "Visible.", "thoughtSignature": "sig-1"},{"functionCall":{"name":"bash","args":{"command":"true","n":1.0}},"thoughtSignature":"sig-2","extra":7}]"#;
    let first = format!(
        r#"{{"candidates":[{{"finishReason":"STOP","content":{{"role":"model","parts":{parts}}}}}]}}"#
    );
    let server = replies(&[&first, TEXT_OK]).await;
    let turn = complete(&server, gemini(vec![Message::user_text("hi")]))
        .await
        .unwrap();
    let kinds: Vec<&str> = turn.content.iter().map(|b| b.kind.as_str()).collect();
    assert_eq!(kinds, ["raw", "text", "tool_use"]);
    assert_eq!(turn.content[1].text, "Visible.");
    assert_eq!(turn.stop_reason, "tool_use");

    let id = turn.content[2].id.clone();
    let messages = vec![
        Message::user_text("hi"),
        Message::new(Role::Assistant, turn.content),
        Message::new(Role::User, vec![ContentBlock::tool_result(id, "", false)]),
    ];
    complete(&server, gemini(messages)).await.unwrap();
    // Byte for byte, including spacing, number spelling and unknown fields.
    let expected = format!(
        r#"{{"contents":[{{"role":"user","parts":[{{"text":"hi"}}]}},{{"role":"model","parts":{parts}}},{{"role":"user","parts":[{{"functionResponse":{{"name":"bash","response":{{"output":""}}}}}}]}}]}}"#
    );
    assert_eq!(server.requests()[1].text(), expected);
}

// Go: TestComplete_AssignsUniqueInternalIDsToParallelCallsWithoutWireIDs
#[tokio::test]
async fn assigns_unique_internal_ids_to_parallel_calls_without_wire_ids() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"read","args":{"path":"a"}}},{"functionCall":{"name":"read","args":{"path":"b"}}},{"functionCall":{"name":"glob"}},{"functionCall":{"name":"read","args":null}}]},"finishReason":"STOP"}]}"#,
    ])
    .await;
    let resp = complete(&server, gemini(vec![])).await.unwrap();
    let ids: Vec<&str> = resp.content.iter().map(|b| b.id.as_str()).collect();
    assert_eq!(ids, ["read", "read_2", "glob", "read_3"]);
    assert!(resp.content.iter().all(|b| b.input.is_some()));
}

// Go: TestComplete_PreservesAllParallelCallsAcrossContinuation
// (+ conformance Google.test_function_calls_without_ids)
#[tokio::test]
async fn preserves_all_parallel_calls_across_continuation() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"read","args":{"path":"a"}},"thoughtSignature":"parallel-signature"},{"functionCall":{"name":"read","args":{"path":"b"}}}]},"finishReason":"STOP"}]}"#,
        DONE,
    ])
    .await;
    let first = complete(&server, gemini(vec![])).await.unwrap();
    let ids: Vec<String> = first.content.iter().map(|b| b.id.clone()).collect();
    assert_eq!(ids, ["read", "read_2"]);
    assert!(first.content.iter().all(|b| b.raw.is_some()));

    let messages = vec![
        Message::new(Role::Assistant, first.content),
        Message::new(
            Role::User,
            vec![
                ContentBlock::tool_result(&ids[0], "A", false),
                ContentBlock::tool_result(&ids[1], "B", false),
            ],
        ),
    ];
    complete(&server, gemini(messages)).await.unwrap();
    // No synthetic wire ids on calls or results; signatures and order stay put.
    assert_eq!(
        server.requests()[1].json()["contents"],
        json!([
            {"role": "model", "parts": [
                {"functionCall": {"name": "read", "args": {"path": "a"}}, "thoughtSignature": "parallel-signature"},
                {"functionCall": {"name": "read", "args": {"path": "b"}}}]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "read", "response": {"output": "A"}}},
                {"functionResponse": {"name": "read", "response": {"output": "B"}}}]},
        ])
    );
}

// Go: TestComplete_UsesErrorFieldForFailedToolResult
#[test]
fn uses_error_field_for_failed_tool_result() {
    let messages = [
        Message::new(
            Role::Assistant,
            vec![ContentBlock::tool_use("call_1", "bash", Input::new())],
        ),
        Message::new(
            Role::User,
            vec![ContentBlock::tool_result("call_1", "denied", true)],
        ),
    ];
    assert_eq!(
        contents(&messages)[1]["parts"][0],
        json!({"functionResponse": {"id": "call_1", "name": "bash", "response": {"error": "denied"}}})
    );
    // A call built from the neutral block always carries args, even when empty.
    assert_eq!(
        contents(&messages)[0]["parts"][0],
        json!({"functionCall": {"id": "call_1", "name": "bash", "args": {}}})
    );
}

#[test]
fn tool_results_fall_back_to_their_own_name_then_the_call_id() {
    let mut named = ContentBlock::tool_result("orphan", "x", false);
    named.name = "grep".into();
    let messages = [Message::new(
        Role::Tool,
        vec![named, ContentBlock::tool_result("orphan_2", "y", false)],
    )];
    assert_eq!(
        contents(&messages),
        json!([{"role": "user", "parts": [
            {"functionResponse": {"id": "orphan", "name": "grep", "response": {"output": "x"}}},
            {"functionResponse": {"id": "orphan_2", "name": "orphan_2", "response": {"output": "y"}}}]}])
    );
}

// Go: TestComplete_ReturnsNonStopFinishReasonAsError
// (+ conformance Google.test_blocked_and_abnormal_finishes)
#[tokio::test]
async fn returns_non_stop_finish_reason_as_error() {
    for (body, want) in [
        (
            r#"{"candidates":[{"content":{"role":"model","parts":[]},"finishReason":"SAFETY"}]}"#,
            "google: generation stopped with SAFETY",
        ),
        (
            r#"{"candidates":[{"content":{"parts":[]},"finishReason":"RECITATION"}]}"#,
            "google: generation stopped with RECITATION",
        ),
        (
            r#"{"candidates":[{"content":{"parts":[]},"finishReason":"MALFORMED_FUNCTION_CALL","finishMessage":"bad call"}]}"#,
            "google: generation stopped with MALFORMED_FUNCTION_CALL: bad call",
        ),
        (r#"{"candidates":[]}"#, "google: no candidates returned"),
        (r#"{}"#, "google: no candidates returned"),
        (r#"{"promptFeedback":{}}"#, "google: no candidates returned"),
        (r#"{"error":{"message":"quota"}}"#, "google: quota"),
    ] {
        let server = replies(&[body]).await;
        let err = complete(&server, gemini(vec![])).await.unwrap_err();
        assert_eq!(err.to_string(), want, "{body}");
    }
}

// Go: TestComplete_ReturnsPromptBlockReason
#[tokio::test]
async fn returns_prompt_block_reason() {
    let server = replies(&[r#"{"promptFeedback":{"blockReason":"PROHIBITED_CONTENT"}}"#]).await;
    let err = complete(&server, gemini(vec![])).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "google: prompt blocked with PROHIBITED_CONTENT"
    );
}

#[tokio::test]
async fn max_tokens_and_missing_content() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"partial answer"}]},"finishReason":"MAX_TOKENS","index":0}]}"#,
        r#"{"candidates":[{"finishReason":"STOP"}]}"#,
        r#"{"candidates":[{"content":{"parts":[null,{"functionCall":{"name":"ls"}}]},"finishReason":"MAX_TOKENS"}]}"#,
    ])
    .await;
    let resp = complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(resp.stop_reason, "max_tokens");
    assert_eq!(resp.content, vec![ContentBlock::text("partial answer")]);
    let resp = complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(
        (resp.stop_reason.as_str(), resp.content.len()),
        ("end_turn", 0)
    );
    // A function call decides the stop reason even at the token limit.
    let resp = complete(&server, gemini(vec![])).await.unwrap();
    assert_eq!(
        (resp.stop_reason.as_str(), resp.content.len()),
        ("tool_use", 1)
    );
}

// Go: TestComplete_RetriesRequestTimeout (+ conformance Retries.* for google)
#[tokio::test]
async fn retries_request_timeout() {
    let server =
        TestServer::script(vec![Reply::text(408, "timeout"), Reply::text(200, TEXT_OK)]).await;
    let mut client = test_client(&server);
    client.max_retries = 1;
    let resp = client
        .complete(&Ctx::background(), gemini(vec![Message::user_text("hi")]))
        .await
        .unwrap();
    assert_eq!(resp.content, vec![ContentBlock::text("ok")]);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(requests[0].path, requests[1].path);
}

#[tokio::test]
async fn retry_policy_and_error_strings() {
    let overloaded = r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#;
    let server =
        TestServer::start(move |_| Reply::text(503, overloaded).header("Retry-After", "0")).await;
    let mut client = test_client(&server);
    client.max_retries = 4;
    client.base_delay = Duration::from_secs(5);
    let start = Instant::now();
    let err = client
        .complete(&Ctx::background(), gemini(vec![]))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "google 503 overloaded_error: Overloaded");
    assert_eq!(server.hits(), 5);
    assert!(start.elapsed() < Duration::from_secs(3));

    for (status, body, want) in [
        (
            400,
            r#"{"error":{"status":"INVALID_ARGUMENT","code":400,"message":"m"}}"#,
            "google 400 INVALID_ARGUMENT: m",
        ),
        (
            400,
            r#"{"error":{"type":"invalid_request_error","message":"bad request"}}"#,
            "google 400 invalid_request_error: bad request",
        ),
        (
            401,
            r#"{"error":{"message":"invalid key"}}"#,
            "google 401: invalid key (check GOOGLE_API_KEY)",
        ),
        (
            403,
            r#"{"error":{"message":"invalid key"}}"#,
            "google 403: invalid key (check GOOGLE_API_KEY)",
        ),
        (
            404,
            "<html>\n  not   found\n</html>",
            "google 404: <html> not found </html>",
        ),
    ] {
        let server = TestServer::start(move |_| Reply::text(status, body)).await;
        let mut client = test_client(&server);
        client.max_retries = 4;
        let err = client
            .complete(&Ctx::background(), gemini(vec![]))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), want);
        assert_eq!(server.hits(), 1);
    }

    let server = TestServer::script(vec![Reply::Disconnect, Reply::text(200, TEXT_OK)]).await;
    let mut client = test_client(&server);
    client.max_retries = 4;
    client
        .complete(&Ctx::background(), gemini(vec![]))
        .await
        .unwrap();
    assert_eq!(server.hits(), 2);
}

// conformance: EveryProvider.test_undecodable_success_body
#[tokio::test]
async fn undecodable_success_body() {
    let server = TestServer::script(vec![
        Reply::text(200, "<html>gateway</html>"),
        Reply::text(200, TEXT_OK),
    ])
    .await;
    let mut client = test_client(&server);
    client.max_retries = 4;
    let err = client
        .complete(&Ctx::background(), gemini(vec![]))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("decode: "), "{err}");
    assert!(err.ends_with(" (body: <html>gateway</html>)"), "{err}");
    assert_eq!(server.hits(), 1);
}

// Go: TestComplete_RejectsUnsupportedImageBeforeSending
#[tokio::test]
async fn rejects_unsupported_image_before_sending() {
    let server = replies(&[TEXT_OK]).await;
    let request = |block: ContentBlock| LlmRequest {
        messages: vec![Message::new(Role::User, vec![block])],
        ..Default::default()
    };
    let err = complete(&server, request(image("base64", "image/gif", "R0lGODlh")))
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "google: unsupported image media type \"image/gif\""
    );
    let err = complete(&server, request(image("url", "image/png", "R0lGODlh")))
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "google: unsupported image source type \"url\""
    );
    assert_eq!(
        server.hits(),
        0,
        "an unsupported image never reaches the API"
    );

    // Supported types, an untyped source and an image with no data all pass.
    for block in [
        image("base64", "image/webp", "QUJD"),
        image("", "image/heic", "QUJD"),
        image("url", "image/gif", ""),
    ] {
        assert!(validate_request(&request(block)).is_ok());
    }
}

// Go: TestToParts_DropsForeignRawBlocks
#[test]
fn drops_foreign_raw_blocks() {
    let mut signed_elsewhere = ContentBlock::text("answer");
    signed_elsewhere.raw = raw_block(r#"{"type":"reasoning","encrypted_content":"secret"}"#).raw;
    // Replay data whose text no longer matches the block is not trusted.
    let mut edited = ContentBlock::text("edited");
    edited.raw = raw_block(r#"{"text":"original","thoughtSignature":"sig"}"#).raw;
    let mut renamed = ContentBlock::tool_use("c9", "write", Input::new());
    renamed.raw = raw_block(r#"{"functionCall":{"name":"read","args":{"p":1}}}"#).raw;
    let messages = [
        Message::new(
            Role::Assistant,
            vec![
                raw_block(r#"{"type":"reasoning","encrypted_content":"secret"}"#),
                raw_block(r#"["not","a","part"]"#),
                signed_elsewhere,
                edited,
                renamed,
            ],
        ),
        Message::new(
            Role::Assistant,
            vec![raw_block(
                r#"{"type":"thinking","thinking":"anthropic-private"}"#,
            )],
        ),
    ];
    assert_eq!(
        contents(&messages),
        json!([{"role": "model", "parts": [
            {"text": "answer"},
            {"text": "edited"},
            {"functionCall": {"id": "c9", "name": "write", "args": {}}}]}])
    );
}

// Go: TestComplete_ReplaysZeroArgumentCallWithEmptyArgs. Gemini omits args on
// a zero-argument call. The raw part is replayed verbatim on continuation, so
// it must be normalised to {} there too: args is required and null is rejected.
#[tokio::test]
async fn replays_zero_argument_call_with_empty_args() {
    let server = replies(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_1","name":"ls"},"thoughtSignature":"s","zeta":[1.0, 2]}]}}]}"#,
        DONE,
    ])
    .await;
    let prompt = Message::user_text("list");
    let first = complete(&server, gemini(vec![prompt.clone()]))
        .await
        .unwrap();
    let call = first.content[0].clone();
    assert_eq!(call.kind, "tool_use");
    assert_eq!(
        call.input,
        Some(Input::new()),
        "a zero-argument call is normalised"
    );

    let messages = vec![
        prompt,
        Message::new(Role::Assistant, first.content),
        Message::new(
            Role::User,
            vec![ContentBlock::tool_result(call.id, "a.txt", false)],
        ),
    ];
    complete(&server, gemini(messages)).await.unwrap();
    // args is added; every other field keeps its original bytes.
    assert!(
        server.requests()[1].text().contains(
            r#"{"role":"model","parts":[{"functionCall":{"args":{},"id":"call_1","name":"ls"},"thoughtSignature":"s","zeta":[1.0, 2]}]}"#
        ),
        "{}",
        server.requests()[1].text()
    );
    assert_eq!(
        server.requests()[1].json()["contents"][2]["parts"][0],
        json!({"functionResponse": {"id": "call_1", "name": "ls", "response": {"output": "a.txt"}}})
    );
}

#[tokio::test]
async fn deadline_reports_itself_exactly() {
    let server = TestServer::start(|_| Reply::Stall).await;
    let ctx = Ctx::background().with_timeout(Duration::from_millis(50));
    let err = test_client(&server)
        .complete(&ctx, gemini(vec![]))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "context deadline exceeded");
}
