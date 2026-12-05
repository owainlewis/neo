//! OpenAI-compatible Chat Completions adapter. Port of
//! `internal/llm/chatcompletions`.

use std::time::Duration;

use neo_base::{BoxFuture, Ctx};
use neo_llm::{
    null_as_default, BlockKind, ContentBlock, Error, HttpError, Message as LlmMessage, Provider,
    Request as LlmRequest, Response as LlmResponse, Role, ToolSpec, Usage as LlmUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::jsonx::{lossy, marshal_tool_arguments, parse_tool_input, system_text};
use crate::retry::{self, AttemptError, AttemptResult};

/// Talks to an OpenAI-compatible Chat Completions endpoint.
#[derive(Debug, Clone)]
pub struct Client {
    /// The adapter name reported to the agent and used in error messages.
    pub provider_name: String,
    pub api_key: String,
    pub endpoint: String,
    /// Used when a request carries no model.
    pub default_model: String,
    pub http: reqwest::Client,
    /// Retries after the first attempt.
    pub max_retries: u32,
    /// First backoff step; zero means 500ms.
    pub base_delay: Duration,
}

impl Client {
    async fn complete_request(&self, ctx: &Ctx, req: LlmRequest) -> Result<LlmResponse, Error> {
        let model = if req.model.is_empty() {
            self.default_model.as_str()
        } else {
            req.model.as_str()
        };
        let body = serde_json::to_vec(&build_request(&req, model))
            .map_err(|e| Error::Message(e.to_string()))?;

        let options = retry::Options::new(&self.provider_name, self.max_retries, self.base_delay);
        let result = retry::run(ctx, options, || self.do_request(&body)).await?;
        let (raw, status) = (result.body, result.status);
        if status >= 400 {
            return Err(Error::Http(HttpError::new(
                self.provider_name.as_str(),
                status,
                &raw,
            )));
        }
        let text = lossy(&raw);
        let out = Response::decode(&text)
            .map_err(|err| Error::Message(format!("decode: {err} (body: {text})")))?;
        to_llm_response(out)
    }

    async fn do_request(&self, body: &[u8]) -> Result<AttemptResult, AttemptError> {
        let authorization = format!("Bearer {}", self.api_key);
        retry::post_buffered(
            &self.http,
            &self.endpoint,
            &[("Authorization", &authorization)],
            body,
            Some("read response body"),
        )
        .await
    }
}

impl Provider for Client {
    fn name(&self) -> String {
        self.provider_name.clone()
    }

    fn complete<'a>(
        &'a self,
        ctx: &'a Ctx,
        req: LlmRequest,
    ) -> BoxFuture<'a, Result<LlmResponse, Error>> {
        Box::pin(self.complete_request(ctx, req))
    }
}

// --- request ----------------------------------------------------------------

/// The Chat Completions request body.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Request {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tool_choice: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub max_tokens: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A request message. `content` is always written by [`build_request`], even
/// when it is the empty string (an assistant turn that only calls tools, a
/// tool that printed nothing), which is what Go's encoder does for a string
/// held in an `any` field.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tool_call_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<ImageUrl>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ImageUrl {
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCall {
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub id: String,
    #[serde(rename = "type", deserialize_with = "null_as_default")]
    pub kind: String,
    #[serde(deserialize_with = "null_as_default")]
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FunctionCall {
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub name: String,
    /// JSON-encoded arguments.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tool {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FunctionSpec {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub parameters: Map<String, Value>,
}

/// Convert neo's provider-neutral request to Chat Completions.
pub fn build_request(req: &LlmRequest, model: &str) -> Request {
    let mut messages = Vec::with_capacity(req.messages.len() + 1);
    let system = system_text(req);
    if !system.is_empty() {
        messages.push(Message {
            role: "system".to_string(),
            content: Some(MessageContent::Text(system)),
            tool_calls: Vec::new(),
            tool_call_id: String::new(),
        });
    }
    for message in &req.messages {
        to_messages(message, &mut messages);
    }
    let tools = to_tools(&req.tools);
    let tool_choice = if tools.is_empty() { "" } else { "auto" };
    Request {
        model: model.to_string(),
        messages,
        tools,
        tool_choice: tool_choice.to_string(),
        max_tokens: req.max_tokens,
    }
}

fn to_messages(message: &LlmMessage, out: &mut Vec<Message>) {
    match message.role {
        Role::Assistant => {
            let mut content = String::new();
            let mut calls = Vec::new();
            for block in &message.content {
                match block.kind() {
                    BlockKind::Text => content.push_str(&block.text),
                    BlockKind::ToolUse => calls.push(ToolCall {
                        id: block.id.clone(),
                        kind: "function".to_string(),
                        function: FunctionCall {
                            name: block.name.clone(),
                            arguments: marshal_tool_arguments(block.input.as_ref()),
                        },
                    }),
                    BlockKind::ToolResult
                    | BlockKind::Image
                    | BlockKind::Raw
                    | BlockKind::Other => {}
                }
            }
            if content.is_empty() && calls.is_empty() {
                return;
            }
            out.push(Message {
                role: "assistant".to_string(),
                content: Some(MessageContent::Text(content)),
                tool_calls: calls,
                tool_call_id: String::new(),
            });
        }
        Role::User | Role::Tool => {
            let mut text = String::new();
            let mut parts: Vec<ContentPart> = Vec::new();
            for block in &message.content {
                match block.kind() {
                    BlockKind::Text => text.push_str(&block.text),
                    BlockKind::Image => {
                        if let Some(source) = block.source.as_ref().filter(|s| !s.data.is_empty()) {
                            let media_type = if source.media_type.is_empty() {
                                "application/octet-stream"
                            } else {
                                source.media_type.as_str()
                            };
                            parts.push(ContentPart {
                                kind: "image_url".to_string(),
                                text: String::new(),
                                image_url: Some(ImageUrl {
                                    url: format!("data:{media_type};base64,{}", source.data),
                                }),
                            });
                        }
                    }
                    BlockKind::ToolResult => {
                        flush_user(&mut text, &mut parts, out);
                        out.push(Message {
                            role: "tool".to_string(),
                            content: Some(MessageContent::Text(block.content.clone())),
                            tool_calls: Vec::new(),
                            tool_call_id: block.tool_use_id.clone(),
                        });
                    }
                    BlockKind::ToolUse | BlockKind::Raw | BlockKind::Other => {}
                }
            }
            flush_user(&mut text, &mut parts, out);
        }
    }
}

/// Emit the user text and images gathered so far as one message: a plain
/// string when there are no images, otherwise parts with the text last.
fn flush_user(text: &mut String, parts: &mut Vec<ContentPart>, out: &mut Vec<Message>) {
    if text.is_empty() && parts.is_empty() {
        return;
    }
    let content = if parts.is_empty() {
        MessageContent::Text(std::mem::take(text))
    } else {
        let mut parts = std::mem::take(parts);
        if !text.is_empty() {
            parts.push(ContentPart {
                kind: "text".to_string(),
                text: std::mem::take(text),
                image_url: None,
            });
        }
        MessageContent::Parts(parts)
    };
    out.push(Message {
        role: "user".to_string(),
        content: Some(content),
        tool_calls: Vec::new(),
        tool_call_id: String::new(),
    });
}

fn to_tools(tools: &[ToolSpec]) -> Vec<Tool> {
    tools
        .iter()
        .map(|tool| Tool {
            kind: "function".to_string(),
            function: FunctionSpec {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.input_schema.clone(),
            },
        })
        .collect()
}

// --- response ---------------------------------------------------------------

/// The Chat Completions response body.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Response {
    #[serde(deserialize_with = "null_as_default")]
    pub choices: Vec<Choice>,
    pub usage: Option<Usage>,
    pub error: Option<ResponseError>,
}

impl Response {
    /// Decode a response body. JSON `null` reads as an empty response.
    pub fn decode(text: &str) -> Result<Response, serde_json::Error> {
        Ok(serde_json::from_str::<Option<Response>>(text)?.unwrap_or_default())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ResponseError {
    #[serde(deserialize_with = "null_as_default")]
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Choice {
    #[serde(deserialize_with = "null_as_default")]
    pub message: ResponseMessage,
    #[serde(deserialize_with = "null_as_default")]
    pub finish_reason: String,
}

/// The assistant message of a choice. `content` may be a string, `null`, or
/// (on some servers) a list of parts; only a string is read as text.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ResponseMessage {
    #[serde(deserialize_with = "null_as_default")]
    pub role: String,
    pub content: Value,
    #[serde(deserialize_with = "null_as_default")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(deserialize_with = "null_as_default")]
    pub tool_call_id: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Usage {
    #[serde(deserialize_with = "null_as_default")]
    pub prompt_tokens: i64,
    #[serde(deserialize_with = "null_as_default")]
    pub completion_tokens: i64,
}

/// Convert Chat Completions output into neo's neutral response.
pub fn to_llm_response(out: Response) -> Result<LlmResponse, Error> {
    if let Some(error) = &out.error {
        return Err(Error::Message(format!(
            "chat completions: {}",
            error.message
        )));
    }
    let Some(choice) = out.choices.into_iter().next() else {
        return Err(Error::msg("chat completions: no choices returned"));
    };
    let stop_reason =
        if !choice.message.tool_calls.is_empty() || choice.finish_reason == "tool_calls" {
            "tool_use"
        } else if choice.finish_reason == "length" {
            "max_tokens"
        } else {
            "end_turn"
        };

    let mut content = Vec::new();
    if let Value::String(text) = choice.message.content {
        if !text.is_empty() {
            content.push(ContentBlock::text(text));
        }
    }
    for call in choice.message.tool_calls {
        let input = if call.function.arguments.is_empty() {
            None
        } else {
            parse_tool_input(&call.function.arguments).map_err(|err| {
                Error::Message(format!(
                    "chat completions: decode tool arguments for {}: {err}",
                    call.function.name
                ))
            })?
        };
        content.push(ContentBlock::tool_use(
            call.id,
            call.function.name,
            input.unwrap_or_default(),
        ));
    }
    let count = |n: i64| u64::try_from(n).unwrap_or(0);
    let usage = out.usage.map_or_else(LlmUsage::default, |u| LlmUsage {
        input_tokens: count(u.prompt_tokens),
        output_tokens: count(u.completion_tokens),
        ..LlmUsage::default()
    });
    Ok(LlmResponse {
        content,
        stop_reason: stop_reason.to_string(),
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::{test_http_client, Reply, TestServer};
    use neo_llm::{ImageSource, Input, SystemBlock};
    use serde_json::json;

    fn input(value: Value) -> Input {
        match value {
            Value::Object(map) => map,
            other => panic!("not an object: {other}"),
        }
    }

    fn decode(value: Value) -> Result<LlmResponse, Error> {
        to_llm_response(Response::decode(&value.to_string()).unwrap())
    }

    fn test_client(server: &TestServer, name: &str) -> Client {
        Client {
            provider_name: name.into(),
            api_key: "secret".into(),
            endpoint: server.url(),
            default_model: "default".into(),
            http: test_http_client(),
            max_retries: 0,
            base_delay: Duration::from_millis(1),
        }
    }

    fn hi() -> LlmRequest {
        LlmRequest {
            messages: vec![LlmMessage::user_text("hi")],
            ..Default::default()
        }
    }

    const OK_BODY: &str = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#;

    // Go: TestBuildRequest_SystemMessagesToolsAndToolResults
    // (+ conformance OpenRouter.test_request_shape)
    #[test]
    fn build_request_system_messages_tools_and_tool_results() {
        let block = |text: &str| SystemBlock {
            text: text.into(),
            cache: false,
        };
        let req = LlmRequest {
            model: "custom-model".into(),
            system_blocks: vec![block("system one"), block("system two")],
            messages: vec![
                LlmMessage::user_text("hello"),
                LlmMessage::new(
                    Role::Assistant,
                    vec![
                        ContentBlock::text("checking"),
                        ContentBlock::tool_use(
                            "call_1",
                            "read",
                            input(json!({"path": "README.md"})),
                        ),
                    ],
                ),
                LlmMessage::new(
                    Role::User,
                    vec![ContentBlock::tool_result("call_1", "contents", false)],
                ),
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "read a file".into(),
                input_schema: input(json!({"type": "object"})),
            }],
            ..Default::default()
        };
        let got = build_request(&req, &req.model);
        assert_eq!(
            serde_json::to_string(&got).unwrap(),
            concat!(
                r#"{"model":"custom-model","messages":["#,
                r#"{"role":"system","content":"system one\n\nsystem two"},"#,
                r#"{"role":"user","content":"hello"},"#,
                r#"{"role":"assistant","content":"checking","tool_calls":[{"id":"call_1","type":"function","function":{"name":"read","arguments":"{\"path\":\"README.md\"}"}}]},"#,
                r#"{"role":"tool","content":"contents","tool_call_id":"call_1"}],"#,
                r#""tools":[{"type":"function","function":{"name":"read","description":"read a file","parameters":{"type":"object"}}}],"#,
                r#""tool_choice":"auto"}"#
            )
        );
    }

    #[test]
    fn empty_content_is_still_sent_and_empty_messages_are_dropped() {
        let req = LlmRequest {
            max_tokens: 9,
            messages: vec![
                LlmMessage::new(
                    Role::Assistant,
                    vec![ContentBlock::tool_use("c1", "bash", Input::new())],
                ),
                LlmMessage::new(Role::User, vec![ContentBlock::tool_result("c1", "", true)]),
                LlmMessage::new(Role::Assistant, vec![ContentBlock::text("")]),
                LlmMessage::new(Role::User, vec![ContentBlock::text("")]),
            ],
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(build_request(&req, "m")).unwrap(),
            json!({"model": "m", "max_tokens": 9, "messages": [
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": ""},
            ]})
        );
        // No system prompt, no tools: neither a system message nor tool_choice.
        assert_eq!(
            serde_json::to_string(&build_request(&LlmRequest::default(), "m")).unwrap(),
            r#"{"model":"m","messages":[]}"#
        );
    }

    // Go: TestBuildRequest_ImageContentUsesChatCompletionPartsInOrder
    #[test]
    fn image_content_uses_chat_completion_parts_in_order() {
        let image = |media_type: &str, data: &str| ContentBlock {
            kind: "image".into(),
            source: Some(ImageSource {
                kind: "base64".into(),
                media_type: media_type.into(),
                data: data.into(),
            }),
            ..Default::default()
        };
        let req = LlmRequest {
            messages: vec![LlmMessage::new(
                Role::User,
                vec![
                    image("image/png", "aW1hZ2U="),
                    ContentBlock::text("what is shown?"),
                    image("", "QUJD"),
                    image("image/png", ""),
                    ContentBlock::tool_result("c1", "out", false),
                    ContentBlock::text("after"),
                ],
            )],
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(build_request(&req, "model")).unwrap()["messages"],
            json!([
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,aW1hZ2U="}},
                    {"type": "image_url", "image_url": {"url": "data:application/octet-stream;base64,QUJD"}},
                    {"type": "text", "text": "what is shown?"}]},
                {"role": "tool", "tool_call_id": "c1", "content": "out"},
                {"role": "user", "content": "after"},
            ])
        );
    }

    // Go: TestToLLMResponse_TextUsageAndToolCalls
    #[test]
    fn text_usage_and_tool_calls() {
        let resp = decode(json!({
            "choices": [{"finish_reason": "tool_calls", "message": {"content": "use tool", "tool_calls": [
                {"id": "call_2", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"go test\"}"}}]}}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7},
        }))
        .unwrap();
        assert_eq!(resp.stop_reason, "tool_use");
        assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (11, 7));
        assert_eq!(
            resp.content,
            vec![
                ContentBlock::text("use tool"),
                ContentBlock::tool_use("call_2", "bash", input(json!({"command": "go test"}))),
            ]
        );
    }

    #[test]
    fn stop_reasons_and_content_shapes() {
        let stop = |finish: &str, message: Value| {
            decode(json!({"choices": [{"finish_reason": finish, "message": message}]})).unwrap()
        };
        assert_eq!(
            stop("stop", json!({"content": "x"})).stop_reason,
            "end_turn"
        );
        assert_eq!(
            stop("length", json!({"content": "x"})).stop_reason,
            "max_tokens"
        );
        assert_eq!(
            stop("tool_calls", json!({"content": null})).stop_reason,
            "tool_use"
        );
        // Calls decide, whatever the finish reason says.
        let resp = stop(
            "stop",
            json!({"content": null, "tool_calls": [{"id": "c", "function": {"name": "ls", "arguments": ""}}]}),
        );
        assert_eq!(resp.stop_reason, "tool_use");
        assert_eq!(
            resp.content,
            vec![ContentBlock::tool_use("c", "ls", Input::new())]
        );
        // Only string content is text; null, parts and empty strings are not.
        assert!(stop("stop", json!({"content": null})).content.is_empty());
        assert!(stop("stop", json!({"content": ""})).content.is_empty());
        assert!(
            stop("stop", json!({"content": [{"type": "text", "text": "x"}]}))
                .content
                .is_empty()
        );
        assert_eq!(stop("stop", json!({})).usage, LlmUsage::default());
    }

    // Go: TestParallelToolCallsAndResultsPreserveOrder
    #[test]
    fn parallel_tool_calls_and_results_preserve_order() {
        let resp = decode(json!({"choices": [{"finish_reason": "tool_calls", "message": {"tool_calls": [
            {"id": "call_a", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}},
            {"id": "call_b", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"b\"}"}},
        ]}}]}))
        .unwrap();
        let ids: Vec<&str> = resp.content.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["call_a", "call_b"]);
        let req = LlmRequest {
            messages: vec![
                LlmMessage::new(Role::Assistant, resp.content),
                LlmMessage::new(
                    Role::User,
                    vec![
                        ContentBlock::tool_result("call_a", "A", false),
                        ContentBlock::tool_result("call_b", "B", false),
                    ],
                ),
            ],
            ..Default::default()
        };
        let wire = build_request(&req, "m");
        assert_eq!(wire.messages.len(), 3);
        assert_eq!(wire.messages[0].tool_calls.len(), 2);
        assert_eq!(
            (
                wire.messages[1].tool_call_id.as_str(),
                wire.messages[2].tool_call_id.as_str()
            ),
            ("call_a", "call_b")
        );
    }

    // Go: TestClientComplete_SurfaceProviderErrors (+ conformance error strings)
    #[tokio::test]
    async fn surfaces_provider_errors() {
        for (status, body, want) in [
            (
                400,
                r#"{"error":{"message":"tools are not supported by this model"}}"#,
                "openrouter 400: tools are not supported by this model",
            ),
            (
                400,
                r#"{"error":{"type":"invalid_request_error","message":"bad request"}}"#,
                "openrouter 400 invalid_request_error: bad request",
            ),
            (
                401,
                r#"{"error":{"message":"invalid key"}}"#,
                "openrouter 401: invalid key (check OPENROUTER_API_KEY)",
            ),
            (
                408,
                r#"{"error":{"message":"timeout"}}"#,
                "openrouter 408: timeout",
            ),
            (
                404,
                "<html>\n  not   found\n</html>",
                "openrouter 404: <html> not found </html>",
            ),
        ] {
            let server = TestServer::start(move |_| Reply::text(status, body)).await;
            let err = test_client(&server, "openrouter")
                .complete(&Ctx::background(), hi())
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), want);
            assert_eq!(server.hits(), 1);
        }
    }

    // Go: TestClientComplete_PostsChatCompletionRequest
    #[tokio::test]
    async fn posts_chat_completion_request() {
        let server = TestServer::start(|_| Reply::text(200, OK_BODY)).await;
        let client = test_client(&server, "test-provider");
        assert_eq!(client.name(), "test-provider");
        let mut req = hi();
        req.system = "sys".into();
        let resp = client.complete(&Ctx::background(), req).await.unwrap();
        assert_eq!(resp.content, vec![ContentBlock::text("ok")]);
        assert_eq!(resp.stop_reason, "end_turn");
        assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (3, 1));

        let request = &server.requests()[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.header("authorization"), "Bearer secret");
        assert_eq!(request.header("content-type"), "application/json");
        assert_eq!(
            request.text(),
            r#"{"model":"default","messages":[{"role":"system","content":"sys"},{"role":"user","content":"hi"}]}"#
        );
    }

    // Go: TestToLLMResponseRejectsMalformedToolArguments
    // (+ conformance test_malformed_tool_arguments)
    #[tokio::test]
    async fn rejects_malformed_tool_arguments() {
        let body = json!({"choices": [{"finish_reason": "tool_calls", "message": {"tool_calls": [
            {"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": "}}]}}]});
        let err = decode(body.clone()).unwrap_err().to_string();
        assert!(
            err.starts_with("chat completions: decode tool arguments for bash: "),
            "{err}"
        );

        let server =
            TestServer::script(vec![Reply::json(200, body), Reply::text(200, OK_BODY)]).await;
        let mut client = test_client(&server, "openrouter");
        client.max_retries = 3;
        let err = client
            .complete(&Ctx::background(), hi())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("chat completions: decode tool arguments for bash: "),
            "{err}"
        );
        assert_eq!(server.hits(), 1);
    }

    // conformance: OpenRouter.test_error_and_empty_bodies, test_undecodable_success_body
    #[tokio::test]
    async fn error_empty_and_undecodable_bodies() {
        let server = TestServer::script(vec![
            Reply::text(200, r#"{"error":{"message":"upstream unavailable"}}"#),
            Reply::text(200, r#"{"choices":[]}"#),
            Reply::text(200, "<html>gateway</html>"),
        ])
        .await;
        let client = test_client(&server, "openrouter");
        let mut errors = Vec::new();
        for _ in 0..3 {
            errors.push(
                client
                    .complete(&Ctx::background(), hi())
                    .await
                    .unwrap_err()
                    .to_string(),
            );
        }
        assert_eq!(errors[0], "chat completions: upstream unavailable");
        assert_eq!(errors[1], "chat completions: no choices returned");
        assert!(errors[2].starts_with("decode: "), "{}", errors[2]);
        assert!(
            errors[2].ends_with(" (body: <html>gateway</html>)"),
            "{}",
            errors[2]
        );
        assert_eq!(server.hits(), 3);
    }

    // conformance: Retries.* for openrouter
    #[tokio::test]
    async fn retries_with_identical_bytes_and_gives_up_after_the_budget() {
        let overloaded = r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let fast = move |status: u16| Reply::text(status, overloaded).header("Retry-After", "0");
        let server = TestServer::script(vec![
            fast(429),
            fast(500),
            Reply::Disconnect,
            Reply::Chunks {
                status: 200,
                chunks: vec!["{\"choices\":".into()],
                terminate: false,
            },
            Reply::text(200, OK_BODY),
        ])
        .await;
        let mut client = test_client(&server, "openrouter");
        client.max_retries = 4;
        let resp = client.complete(&Ctx::background(), hi()).await.unwrap();
        assert_eq!(resp.content, vec![ContentBlock::text("ok")]);
        let requests = server.requests();
        assert_eq!(requests.len(), 5);
        assert!(requests.iter().all(|r| r.body == requests[0].body));

        let server = TestServer::start(move |_| fast(503)).await;
        let mut client = test_client(&server, "openrouter");
        client.max_retries = 4;
        let err = client.complete(&Ctx::background(), hi()).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "openrouter 503 overloaded_error: Overloaded"
        );
        assert_eq!(server.hits(), 5);
    }

    #[tokio::test]
    async fn deadline_reports_itself_exactly() {
        let server = TestServer::start(|_| Reply::Stall).await;
        let ctx = Ctx::background().with_timeout(Duration::from_millis(50));
        let err = test_client(&server, "openrouter")
            .complete(&ctx, hi())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "context deadline exceeded");
    }
}
